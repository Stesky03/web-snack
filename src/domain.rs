//! The database: one SQLite file, opened separately by every worker.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    net::IpAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, Result, Transaction, TransactionBehavior, params};
use url::Url;

use crate::robots::Robots;

const TABLES: &str = include_str!("tables.sql");

pub struct Database {
    connection: Connection,
}

impl Database {
    /// Sets up the file. Call once, before any worker starts.
    /// Does nothing to the tables if they already exist.
    pub fn create(path: &str) -> Result<()> {
        let mut database = Self::open(path)?;
        database.connection.pragma_update(None, "journal_mode", "WAL")?;
        let transaction = database.write()?;
        if !transaction.table_exists(None, "domains")? {
            transaction.execute_batch(TABLES)?;
        }
        transaction.commit()
    }

    /// Opens a file set up by `create`. Each worker calls it once.
    pub fn open(path: &str) -> Result<Self> {
        let connection = Connection::open(path)?;
        // Workers wait for each other's writes instead of failing.
        connection.busy_timeout(Duration::from_secs(30))?;
        Ok(Self { connection })
    }

    /// The stored robots.txt of `host`; `None` if it was never fetched.
    pub fn get(&self, host: &str) -> Result<Option<Robots>> {
        let row = self
            .connection
            .query_row(
                "SELECT robots, raw, delay_ms FROM subdomains
                 WHERE host = ?1 AND robots IS NOT NULL",
                [host],
                |row| {
                    let kind: String = row.get(0)?;
                    let raw: Option<String> = row.get(1)?;
                    let delay_ms: Option<i64> = row.get(2)?;
                    Ok((kind, raw, delay_ms))
                },
            )
            .optional()?;
        let Some((kind, raw, delay_ms)) = row else {
            return Ok(None);
        };
        Ok(Some(match kind.as_str() {
            "found" => Robots::Found {
                raw: raw.unwrap_or_default(),
                delay: delay_ms.map(|ms| Duration::from_millis(ms as u64)),
                allow: self.rules(host, true)?,
                disallow: self.rules(host, false)?,
            },
            "allow_all" => Robots::AllowAll,
            "disallow_all" => Robots::DisallowAll,
            "banned" => Robots::Banned,
            _ => Robots::Unavailable,
        }))
    }

    /// Stores the robots.txt of `host`, replacing the previous one.
    pub fn insert(&mut self, host: &str, robots: &Robots, fetched_at: SystemTime) -> Result<()> {
        let (kind, raw, delay) = match robots {
            Robots::Found { raw, delay, .. } => ("found", Some(raw), *delay),
            Robots::AllowAll => ("allow_all", None, None),
            Robots::DisallowAll => ("disallow_all", None, None),
            Robots::Unavailable => ("unavailable", None, None),
            Robots::Banned => ("banned", None, None),
        };
        let since_epoch = fetched_at.duration_since(UNIX_EPOCH).unwrap_or_default();

        let transaction = self.write()?;
        add_host(&transaction, host)?;
        transaction.execute(
            "UPDATE subdomains SET robots = ?2, raw = ?3, delay_ms = ?4,
             robots_fetched_at = ?5, banned = ?6 WHERE host = ?1",
            params![
                host,
                kind,
                raw,
                delay.map(millis),
                millis(since_epoch),
                *robots == Robots::Banned
            ],
        )?;
        transaction.execute("DELETE FROM rules WHERE host = ?1", [host])?;
        if let Robots::Found { allow, disallow, .. } = robots {
            let mut add = transaction
                .prepare("INSERT OR IGNORE INTO rules (host, allow, pattern) VALUES (?1, ?2, ?3)")?;
            for pattern in allow {
                add.execute(params![host, true, pattern])?;
            }
            for pattern in disallow {
                add.execute(params![host, false, pattern])?;
            }
        }
        transaction.commit()
    }

    /// Records found links of any domain; known ones are left unchanged.
    /// Links without a host are dropped.
    pub fn add_links(&mut self, links: &[Url]) -> Result<()> {
        let transaction = self.write()?;
        for url in links {
            let Some(host) = url.host_str() else { continue };
            add_host(&transaction, host)?;
            transaction.execute(
                "INSERT OR IGNORE INTO pages (url, host) VALUES (?1, ?2)",
                [url.as_str(), host],
            )?;
        }
        transaction.commit()
    }

    /// Records a downloaded page. Its file must already be saved.
    pub fn add_page(&mut self, url: &Url, path: &str) -> Result<()> {
        self.add_links(std::slice::from_ref(url))?;
        self.connection.execute(
            "UPDATE pages SET \"result\" = 'ok', path = ?2, failures = 0, next_try_at = NULL
             WHERE url = ?1",
            [url.as_str(), path],
        )?;
        Ok(())
    }

    /// Records a failed page. After failure `n` the next try waits `first`
    /// doubled `n - 1` times; from failure `max` on there is no next try.
    pub fn add_failure(&mut self, url: &Url, result: &str, first: Duration, max: u32) -> Result<()> {
        self.add_links(std::slice::from_ref(url))?;
        let transaction = self.write()?;
        let failures: u32 = transaction.query_row(
            "SELECT failures + 1 FROM pages WHERE url = ?1",
            [url.as_str()],
            |row| row.get(0),
        )?;
        let next_try = (failures < max).then(|| {
            let wait = first.saturating_mul(2u32.saturating_pow(failures - 1));
            let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
            millis(now.saturating_add(wait))
        });
        transaction.execute(
            "UPDATE pages SET \"result\" = ?2, failures = ?3, next_try_at = ?4 WHERE url = ?1",
            params![url.as_str(), result, failures, next_try],
        )?;
        transaction.commit()
    }

    /// The longest robots.txt delay among the subdomains of a domain.
    pub fn longest_delay(&self, name: &str) -> Result<Option<Duration>> {
        let delay_ms: Option<i64> = self.connection.query_row(
            "SELECT MAX(delay_ms) FROM subdomains WHERE domain_hash = ?1",
            [hash(name) as i64],
            |row| row.get(0),
        )?;
        Ok(delay_ms.map(|ms| Duration::from_millis(ms as u64)))
    }

    fn rules(&self, host: &str, allow: bool) -> Result<Vec<String>> {
        self.connection
            .prepare("SELECT pattern FROM rules WHERE host = ?1 AND allow = ?2 ORDER BY rowid")?
            .query_map(params![host, allow], |row| row.get(0))?
            .collect()
    }

    /// A transaction that takes the write lock at once, so it can wait for it.
    fn write(&mut self) -> Result<Transaction<'_>> {
        self.connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
    }
}

/// Registrable domain of `host`: "a.b.co.uk" gives "b.co.uk".
/// An IP address is its own domain.
pub fn domain_name(host: &str) -> &str {
    if host.parse::<IpAddr>().is_ok() {
        return host;
    }
    psl::domain_str(host).unwrap_or(host)
}

/// Hash of a domain name, which worker `hash % N` owns, or of a URL.
pub fn hash(name: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    name.hash(&mut hasher);
    hasher.finish()
}

/// Makes sure the rows of `host` and its domain exist.
fn add_host(transaction: &Transaction, host: &str) -> Result<()> {
    let name = domain_name(host);
    // SQLite integers are signed: same 64 bits, read back with `as u64`.
    let hash = hash(name) as i64;
    transaction.execute(
        "INSERT OR IGNORE INTO domains (hash, name) VALUES (?1, ?2)",
        params![hash, name],
    )?;
    transaction.execute(
        "INSERT OR IGNORE INTO subdomains (host, domain_hash) VALUES (?1, ?2)",
        params![host, hash],
    )?;
    Ok(())
}

fn millis(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

#[cfg(test)]
pub mod tests {
    use std::{fs, thread};

    use super::*;

    /// A new database file, deleted at the end of the test.
    pub struct TestFile(pub String);

    impl TestFile {
        pub fn new(name: &str) -> Self {
            let name = format!("web-snack-{}-{name}.db", std::process::id());
            let path = std::env::temp_dir().join(name).to_str().unwrap().to_owned();
            Database::create(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestFile {
        fn drop(&mut self) {
            for end in ["", "-wal", "-shm"] {
                let _ = fs::remove_file(format!("{}{end}", self.0));
            }
        }
    }

    impl Database {
        /// Failed pages: address, number of failures, time of the next try.
        pub fn failures(&self) -> Vec<(String, u32, Option<i64>)> {
            let sql = "SELECT url, failures, next_try_at FROM pages WHERE failures > 0";
            let mut query = self.connection.prepare(sql).unwrap();
            let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)));
            rows.unwrap().map(|row| row.unwrap()).collect()
        }
    }

    impl Database {
        /// Path of each downloaded page, with its address.
        pub fn saved(&self) -> Vec<(String, String)> {
            let sql = "SELECT url, path FROM pages WHERE \"result\" = 'ok' ORDER BY url";
            let mut query = self.connection.prepare(sql).unwrap();
            let rows = query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
            rows.unwrap().map(|row| row.unwrap()).collect()
        }
    }

    fn count(database: &Database, table: &str) -> i64 {
        let sql = format!("SELECT count(*) FROM {table}");
        database.connection.query_row(&sql, [], |row| row.get(0)).unwrap()
    }

    fn found() -> Robots {
        Robots::Found {
            raw: "text".into(),
            delay: Some(Duration::from_millis(1500)),
            allow: vec!["/a".into(), "/b".into()],
            disallow: vec!["/c".into()],
        }
    }

    #[test]
    fn repeated_rules_are_stored_once() {
        let file = TestFile::new("repeated");
        let mut database = Database::open(&file.0).unwrap();
        let robots = Robots::Found {
            raw: String::new(),
            delay: None,
            allow: vec![],
            disallow: vec!["/c".into(), "/c".into()],
        };
        database.insert("a.com", &robots, SystemTime::now()).unwrap();
        assert_eq!(count(&database, "rules"), 1);
    }

    #[test]
    fn robots_round_trip_after_reopening() {
        let file = TestFile::new("robots");
        for robots in [
            found(),
            Robots::AllowAll,
            Robots::DisallowAll,
            Robots::Unavailable,
            Robots::Banned,
        ] {
            let mut database = Database::open(&file.0).unwrap();
            database.insert("www.a.com", &robots, SystemTime::now()).unwrap();
            drop(database);
            let database = Database::open(&file.0).unwrap();
            assert_eq!(database.get("www.a.com").unwrap(), Some(robots));
        }
    }

    #[test]
    fn insert_replaces_rules_and_saves_time_and_ban() {
        let file = TestFile::new("replace");
        let mut database = Database::open(&file.0).unwrap();
        let time = UNIX_EPOCH + Duration::from_millis(1234);
        database.insert("a.com", &found(), time).unwrap();
        database.insert("a.com", &found(), time).unwrap();
        assert_eq!(count(&database, "rules"), 3);
        database.insert("a.com", &Robots::Banned, time).unwrap();
        assert_eq!(count(&database, "rules"), 0);
        let row: (i64, bool) = database
            .connection
            .query_row("SELECT robots_fetched_at, banned FROM subdomains", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(row, (1234, true));
    }

    #[test]
    fn links_create_their_rows_once() {
        let file = TestFile::new("links");
        let mut database = Database::open(&file.0).unwrap();
        let links: Vec<Url> = ["http://x.a.co.uk/1", "http://y.a.co.uk/2", "mailto:me@a.com"]
            .iter()
            .map(|link| Url::parse(link).unwrap())
            .collect();
        database.add_links(&links).unwrap();
        database.add_links(&links).unwrap();
        assert_eq!(count(&database, "pages"), 2);
        assert_eq!(count(&database, "subdomains"), 2);
        assert_eq!(count(&database, "domains"), 1);
        // The host is known, but its robots.txt was never fetched.
        assert_eq!(database.get("x.a.co.uk").unwrap(), None);
    }

    #[test]
    fn huge_delay_is_kept() {
        let file = TestFile::new("delay");
        let mut database = Database::open(&file.0).unwrap();
        let robots = Robots::Found {
            raw: String::new(),
            delay: Some(Duration::MAX),
            allow: vec![],
            disallow: vec![],
        };
        database.insert("a.com", &robots, SystemTime::now()).unwrap();
        let Some(Robots::Found { delay, .. }) = database.get("a.com").unwrap() else {
            panic!()
        };
        assert_eq!(delay, Some(Duration::from_millis(i64::MAX as u64)));
    }

    #[test]
    fn creating_twice_keeps_the_data() {
        let file = TestFile::new("twice");
        let mut database = Database::open(&file.0).unwrap();
        database.insert("a.com", &Robots::AllowAll, SystemTime::now()).unwrap();
        Database::create(&file.0).unwrap();
        assert_eq!(database.get("a.com").unwrap(), Some(Robots::AllowAll));
    }

    #[test]
    fn retry_time_doubles_then_stops() {
        let file = TestFile::new("retry");
        let mut database = Database::open(&file.0).unwrap();
        let url = Url::parse("http://a.com/").unwrap();
        let first = Duration::from_secs(600);
        for (n, wait) in [(1, Some(600)), (2, Some(1200)), (3, None)] {
            database.add_failure(&url, "network_error", first, 3).unwrap();
            let (_, failures, next_try) = database.failures().remove(0);
            assert_eq!(failures, n);
            let now = millis(SystemTime::now().duration_since(UNIX_EPOCH).unwrap());
            let left = next_try.map(|at| (at - now + 500) / 1000);
            assert_eq!(left, wait);
        }
    }

    #[test]
    fn success_clears_failures() {
        let file = TestFile::new("success");
        let mut database = Database::open(&file.0).unwrap();
        let url = Url::parse("http://a.com/").unwrap();
        database.add_failure(&url, "network_error", Duration::ZERO, 3).unwrap();
        database.add_page(&url, "a.com/1").unwrap();
        assert!(database.failures().is_empty());
        assert_eq!(database.saved(), [("http://a.com/".into(), "a.com/1".into())]);
    }

    #[test]
    fn longest_delay_of_a_domain() {
        let file = TestFile::new("longest");
        let mut database = Database::open(&file.0).unwrap();
        assert_eq!(database.longest_delay("a.com").unwrap(), None);
        for (host, seconds) in [("x.a.com", 2), ("y.a.com", 5), ("b.com", 9)] {
            let robots = Robots::Found {
                raw: String::new(),
                delay: Some(Duration::from_secs(seconds)),
                allow: vec![],
                disallow: vec![],
            };
            database.insert(host, &robots, SystemTime::now()).unwrap();
        }
        let longest = database.longest_delay("a.com").unwrap();
        assert_eq!(longest, Some(Duration::from_secs(5)));
    }

    #[test]
    fn sixteen_workers_write_at_once() {
        let file = TestFile::new("workers");
        let workers: Vec<_> = (0..16)
            .map(|worker| {
                let path = file.0.clone();
                thread::spawn(move || {
                    let mut database = Database::open(&path).unwrap();
                    for i in 0..20 {
                        let url = Url::parse(&format!("http://w{worker}.com/{i}")).unwrap();
                        database.add_links(&[url]).unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(count(&Database::open(&file.0).unwrap(), "pages"), 320);
    }

    #[test]
    fn domain_names() {
        assert_eq!(domain_name("blog.a.co.uk"), "a.co.uk");
        assert_eq!(domain_name("a.com"), "a.com");
        assert_eq!(domain_name("127.0.0.1"), "127.0.0.1");
        assert_eq!(domain_name("localhost"), "localhost");
    }
}
