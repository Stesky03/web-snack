//! The database: one SQLite file, opened separately by every worker.

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    net::IpAddr,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, Result, Transaction, TransactionBehavior, params};
use url::Url;

use crate::{parameters::Share, robots::Robots};

const TABLES: &str = include_str!("tables.sql");
/// Separate, because it is made anew for every crawl.
const WORKERS: &str = include_str!("workers.sql");

/// Only for speed, and specific to SQLite, so not in `tables.sql`.
const INDEXES: &str = "
CREATE INDEX IF NOT EXISTS pages_new ON pages (host) WHERE \"result\" IS NULL;
CREATE INDEX IF NOT EXISTS pages_retry ON pages (host, next_try_at)
    WHERE next_try_at IS NOT NULL;
CREATE INDEX IF NOT EXISTS subdomains_by_domain ON subdomains (domain_hash);
CREATE INDEX IF NOT EXISTS domains_by_turn ON domains (worker, turn)
    WHERE turn IS NOT NULL AND pending = 0;
";

/// Whether a domain has a page to download, now or later.
const HAS_PAGES: &str = "EXISTS (SELECT 1 FROM subdomains s
    WHERE s.domain_hash = domains.hash AND s.robots IN ('found', 'allow_all')
      AND (EXISTS (SELECT 1 FROM pages p WHERE p.host = s.host AND p.\"result\" IS NULL)
        OR EXISTS (SELECT 1 FROM pages p WHERE p.host = s.host
                   AND p.next_try_at IS NOT NULL)))";

pub struct Database {
    connection: Connection,
    /// How the sites share the queue.
    pub share: Share,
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
        // A database made before bans had a reason gains the column.
        if !transaction.column_exists(None, "subdomains", "ban_reason")? {
            transaction
                .execute_batch("ALTER TABLE subdomains ADD COLUMN ban_reason VARCHAR(1024)")?;
        }
        // A database made before failed robots.txt had a next try gains the
        // columns; those that failed may be tried at once.
        if !transaction.column_exists(None, "subdomains", "robots_next_try_at")? {
            transaction.execute_batch(
                "ALTER TABLE subdomains ADD COLUMN robots_tries INTEGER DEFAULT 0 NOT NULL;
                 ALTER TABLE subdomains ADD COLUMN robots_next_try_at BIGINT;
                 UPDATE subdomains SET robots_next_try_at = robots_fetched_at
                 WHERE robots = 'unavailable';",
            )?;
        }
        // A database made before the sites took turns gains the columns.
        if !transaction.column_exists(None, "domains", "vruntime")? {
            transaction.execute_batch(
                "ALTER TABLE domains ADD COLUMN worker INTEGER DEFAULT 0 NOT NULL;
                 ALTER TABLE domains ADD COLUMN vruntime DOUBLE PRECISION DEFAULT 0 NOT NULL;
                 ALTER TABLE domains ADD COLUMN turn DOUBLE PRECISION;
                 ALTER TABLE domains ADD COLUMN last_visit BIGINT DEFAULT 0 NOT NULL;",
            )?;
            let now = timestamp(SystemTime::now());
            transaction.execute("UPDATE domains SET last_visit = ?1", [now])?;
        }
        transaction.execute_batch(INDEXES)?;
        transaction.commit()
    }

    /// Opens a file set up by `create`. Each worker calls it once.
    pub fn open(path: &str) -> Result<Self> {
        let connection = Connection::open(path)?;
        // Workers wait for each other's writes instead of failing.
        connection.busy_timeout(Duration::from_secs(30))?;
        // Faster writes: a power cut may lose the last ones, never corrupt.
        connection.pragma_update(None, "synchronous", "NORMAL")?;
        Ok(Self { connection, share: Share::default() })
    }

    /// The stored robots.txt of `host`; `None` if it was never fetched.
    pub fn get(&self, host: &str) -> Result<Option<Robots>> {
        let row = self
            .connection
            .query_row(
                "SELECT robots, raw, delay_ms, ban_reason FROM subdomains
                 WHERE host = ?1 AND robots IS NOT NULL",
                [host],
                |row| {
                    let kind: String = row.get(0)?;
                    let raw: Option<String> = row.get(1)?;
                    let delay_ms: Option<i64> = row.get(2)?;
                    let reason: Option<String> = row.get(3)?;
                    Ok((kind, raw, delay_ms, reason))
                },
            )
            .optional()?;
        let Some((kind, raw, delay_ms, reason)) = row else {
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
            "banned" => Robots::Banned(reason.unwrap_or("unknown".into())),
            _ => Robots::Unavailable,
        }))
    }

    /// Stores the robots.txt of `host`, replacing the previous one.
    pub fn insert(&mut self, host: &str, robots: &Robots, fetched_at: SystemTime) -> Result<()> {
        self.store_robots(host, robots, fetched_at, None)
    }

    /// Records that the robots.txt of `host` is unavailable. The next try is
    /// after `wait`; from failure `max` in a row on, only when it expires.
    pub fn add_robots_failure(
        &mut self,
        host: &str,
        fetched_at: SystemTime,
        wait: Duration,
        max: u32,
    ) -> Result<()> {
        self.store_robots(host, &Robots::Unavailable, fetched_at, Some((wait, max)))
    }

    fn store_robots(
        &mut self,
        host: &str,
        robots: &Robots,
        fetched_at: SystemTime,
        retry: Option<(Duration, u32)>,
    ) -> Result<()> {
        let (kind, raw, delay) = match robots {
            Robots::Found { raw, delay, .. } => ("found", Some(raw), *delay),
            Robots::AllowAll => ("allow_all", None, None),
            Robots::DisallowAll => ("disallow_all", None, None),
            Robots::Unavailable => ("unavailable", None, None),
            Robots::Banned(_) => ("banned", None, None),
        };
        let reason = match robots {
            Robots::Banned(reason) => Some(reason),
            _ => None,
        };
        let share = self.share.clone();
        let transaction = self.write()?;
        add_host(&transaction, host)?;
        transaction.execute(
            "UPDATE subdomains SET robots = ?2, raw = ?3, delay_ms = ?4,
             robots_fetched_at = ?5, banned = ?6, ban_reason = ?7 WHERE host = ?1",
            params![
                host,
                kind,
                raw,
                delay.map(millis),
                timestamp(fetched_at),
                reason.is_some(),
                reason
            ],
        )?;
        let (tries, next_try) = match retry {
            Some((wait, max)) => {
                let sql = "SELECT robots_tries + 1 FROM subdomains WHERE host = ?1";
                let tries: u32 = transaction.query_row(sql, [host], |row| row.get(0))?;
                let next_try = timestamp(fetched_at).saturating_add(millis(wait));
                (tries, (tries < max).then_some(next_try))
            }
            None => (0, None),
        };
        transaction.execute(
            "UPDATE subdomains SET robots_tries = ?2, robots_next_try_at = ?3 WHERE host = ?1",
            params![host, tries, next_try],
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
        give_turn(&transaction, &share, host)?;
        transaction.commit()
    }

    /// Call once when a crawl starts, before any worker. The floor is kept
    /// from the last crawl, and the domains are shared out again.
    pub fn reset_workers(&mut self, workers: usize) -> Result<()> {
        let transaction = self.write()?;
        let known = transaction.table_exists(None, "workers")?
            && transaction.column_exists(None, "workers", "floor")?;
        let floor: f64 = match known {
            true => transaction
                .query_row("SELECT COALESCE(MIN(floor), 0.0) FROM workers", [], |row| row.get(0))?,
            false => 0.0,
        };
        transaction.execute_batch("DROP TABLE IF EXISTS workers")?;
        transaction.execute_batch(WORKERS)?;
        for id in 0..workers {
            transaction.execute(
                "INSERT INTO workers (id, floor) VALUES (?1, ?2)",
                params![id as i64, floor],
            )?;
        }
        let domains: Vec<i64> = transaction
            .prepare("SELECT hash FROM domains")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_>>()?;
        for domain in domains {
            transaction
                .prepare_cached("UPDATE domains SET worker = ?2 WHERE hash = ?1 AND worker <> ?2")?
                .execute([domain, (domain as u64 % workers as u64) as i64])?;
        }
        transaction.commit()
    }

    /// A worker has run out of work. Call before it looks for more.
    pub fn worker_finished(&mut self, id: usize) -> Result<()> {
        self.connection.execute(
            "UPDATE workers SET finished = finished + 1 WHERE id = ?1",
            [id as i64],
        )?;
        Ok(())
    }

    /// Times that any worker ran out of work. Read before looking for work.
    pub fn times_finished(&self) -> Result<i64> {
        self.connection
            .query_row("SELECT COALESCE(SUM(finished), 0) FROM workers", [], |row| row.get(0))
    }

    /// A worker found nothing to do, having read `seen` before looking;
    /// `None` when it has found work.
    pub fn worker_saw(&mut self, id: usize, seen: Option<i64>) -> Result<()> {
        self.connection.execute(
            "UPDATE workers SET seen = ?2 WHERE id = ?1 AND seen IS NOT ?2",
            params![id as i64, seen],
        )?;
        Ok(())
    }

    /// Counts bytes added to the files folder.
    pub fn add_files_bytes(&mut self, worker: usize, bytes: u64) -> Result<()> {
        self.connection.execute(
            "UPDATE workers SET files_bytes = files_bytes + ?2 WHERE id = ?1",
            [worker as i64, bytes as i64],
        )?;
        Ok(())
    }

    /// Size of the files folder, as counted by all workers.
    pub fn files_bytes(&self) -> Result<u64> {
        let sql = "SELECT COALESCE(SUM(files_bytes), 0) FROM workers";
        let bytes: i64 = self.connection.query_row(sql, [], |row| row.get(0))?;
        Ok(bytes as u64)
    }

    /// Whether no worker has anything left to do.
    pub fn crawl_is_over(&self) -> Result<bool> {
        self.connection.query_row(
            "SELECT NOT EXISTS (SELECT 1 FROM workers WHERE seen IS NULL
                 OR seen <> (SELECT SUM(finished) FROM workers))",
            [],
            |row| row.get(0),
        )
    }

    /// Records found links of any domain; known ones are left unchanged.
    /// Links without a host are dropped.
    pub fn add_links(&mut self, links: &[Url]) -> Result<()> {
        if links.is_empty() {
            return Ok(());
        }
        let share = self.share.clone();
        let transaction = self.write()?;
        for url in links {
            let Some(host) = url.host_str() else { continue };
            add_host(&transaction, host)?;
            let added = transaction.execute(
                "INSERT OR IGNORE INTO pages (url, host) VALUES (?1, ?2)",
                [url.as_str(), host],
            )?;
            if added > 0 {
                give_turn(&transaction, &share, host)?;
            }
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

    /// Visits each subdomain with waiting pages and a robots.txt that is
    /// missing, due for another try or fetched before `fresh_after`, unless
    /// banned. One that waits for its next try is left out.
    /// `visit` gets the host and the address of one waiting page; it returns
    /// false to stop.
    pub fn hosts_needing_robots(
        &self,
        now: SystemTime,
        fresh_after: SystemTime,
        mut visit: impl FnMut(&str, &str) -> Result<bool>,
    ) -> Result<()> {
        let mut query = self.connection.prepare_cached(
            "SELECT s.host, COALESCE(
                 (SELECT url FROM pages p WHERE p.host = s.host
                  AND p.\"result\" IS NULL LIMIT 1),
                 (SELECT url FROM pages p WHERE p.host = s.host
                  AND p.next_try_at <= ?1 LIMIT 1)) AS page
             FROM subdomains s
             WHERE s.banned = FALSE AND page IS NOT NULL
               AND (s.robots IS NULL OR s.robots_next_try_at <= ?1
                    OR (s.robots_next_try_at IS NULL AND s.robots_fetched_at <= ?2))
             ORDER BY s.rowid",
        )?;
        let mut rows = query.query(params![timestamp(now), timestamp(fresh_after)])?;
        while let Some(row) = rows.next()? {
            let (host, page): (String, String) = (row.get(0)?, row.get(1)?);
            if !visit(&host, &page)? {
                break;
            }
        }
        Ok(())
    }

    /// Visits the domains of a worker that may have a page to download and
    /// have none pending, lowest turn first. `visit` gets the hash and the
    /// vruntime; it returns false to stop.
    pub fn domains_by_turn(
        &self,
        worker: usize,
        mut visit: impl FnMut(i64, f64) -> Result<bool>,
    ) -> Result<()> {
        let mut query = self.connection.prepare_cached(
            "SELECT hash, vruntime FROM domains
             WHERE worker = ?1 AND turn IS NOT NULL AND pending = 0 ORDER BY turn",
        )?;
        let mut rows = query.query([worker as i64])?;
        while let Some(row) = rows.next()? {
            if !visit(row.get(0)?, row.get(1)?)? {
                break;
            }
        }
        Ok(())
    }

    /// Subdomains of a domain with waiting pages and a usable robots.txt
    /// fetched after `fresh_after`: due retries first, then the oldest page.
    pub fn hosts_with_pages(
        &self,
        domain: i64,
        now: SystemTime,
        fresh_after: SystemTime,
    ) -> Result<Vec<String>> {
        let mut query = self.connection.prepare_cached(
            "SELECT s.host, CASE
                 WHEN EXISTS (SELECT 1 FROM pages p WHERE p.host = s.host
                              AND p.next_try_at <= ?1) THEN 0
                 ELSE (SELECT MIN(p.rowid) FROM pages p WHERE p.host = s.host
                       AND p.\"result\" IS NULL) END AS oldest
             FROM subdomains s
             WHERE s.domain_hash = ?3 AND s.robots IN ('found', 'allow_all')
               AND s.robots_fetched_at > ?2 AND oldest IS NOT NULL
             ORDER BY oldest",
        )?;
        query
            .query_map(params![timestamp(now), timestamp(fresh_after), domain], |row| row.get(0))?
            .collect()
    }

    /// Takes the turn from a domain that has no page to download, now or
    /// later. New links or a new robots.txt give it back.
    pub fn park(&mut self, domain: i64) -> Result<()> {
        // Looking first avoids the write lock; the update looks again, because
        // another worker may have added a link.
        let idle: bool = self
            .connection
            .prepare_cached(&format!("SELECT NOT {HAS_PAGES} FROM domains WHERE hash = ?1"))?
            .query_row([domain], |row| row.get(0))?;
        if idle {
            self.connection.execute(
                &format!("UPDATE domains SET turn = NULL WHERE hash = ?1 AND NOT {HAS_PAGES}"),
                [domain],
            )?;
        }
        Ok(())
    }

    /// Adds the cost of a page request to its domain.
    pub fn charge(&mut self, url: &Url, delay: Duration, elapsed: Duration) -> Result<()> {
        // A site may ask for any delay; beyond a day the sums lose precision.
        let delay = delay.min(Duration::from_secs(86_400)).as_secs_f64() * 1000.0;
        let cost =
            self.share.delay * delay + self.share.response * elapsed.as_secs_f64() * 1000.0;
        self.connection.execute(
            "UPDATE domains SET vruntime = vruntime + ?2, last_visit = ?3,
             turn = CASE WHEN turn IS NULL THEN NULL ELSE vruntime + ?2 + ?4 * ?3 END
             WHERE hash = ?1",
            params![url_domain(url), cost, timestamp(SystemTime::now()), self.share.wait],
        )?;
        Ok(())
    }

    /// The worker has picked a domain with this vruntime.
    pub fn raise_floor(&mut self, worker: usize, vruntime: f64) -> Result<()> {
        self.connection.execute(
            "UPDATE workers SET floor = ?2 WHERE id = ?1 AND floor < ?2",
            params![worker as i64, vruntime],
        )?;
        Ok(())
    }

    /// Call once when a crawl starts, after `reset_workers`: the weights may
    /// have changed.
    pub fn reset_turns(&mut self) -> Result<()> {
        let share = self.share.clone();
        let transaction = self.write()?;
        transaction.execute(
            &format!(
                "UPDATE domains SET turn =
                 CASE WHEN {HAS_PAGES} THEN vruntime + ?1 * last_visit END"
            ),
            [share.wait],
        )?;
        transaction.commit()
    }

    /// Visits the waiting pages of a subdomain: due retries first, then new
    /// ones, oldest first. `visit` returns false to stop.
    pub fn waiting_pages(
        &self,
        host: &str,
        now: SystemTime,
        mut visit: impl FnMut(Url) -> bool,
    ) -> Result<()> {
        for sql in [
            "SELECT url FROM pages WHERE host = ?1 AND next_try_at <= ?2 ORDER BY next_try_at",
            "SELECT url FROM pages WHERE host = ?1 AND \"result\" IS NULL AND ?2 IS NOT NULL
             ORDER BY rowid",
        ] {
            let mut query = self.connection.prepare_cached(sql)?;
            let mut rows = query.query(params![host, timestamp(now)])?;
            while let Some(row) = rows.next()? {
                let url: String = row.get(0)?;
                if Url::parse(&url).is_ok_and(|url| !visit(url)) {
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Marks pages as never to be downloaded.
    pub fn drop_pages(&mut self, urls: &[Url]) -> Result<()> {
        if urls.is_empty() {
            return Ok(());
        }
        let transaction = self.write()?;
        for url in urls {
            transaction.execute(
                "UPDATE pages SET \"result\" = 'dropped', next_try_at = NULL WHERE url = ?1",
                [url.as_str()],
            )?;
        }
        transaction.commit()
    }

    /// Counts pages taken by the Link-Generator, on their domains.
    pub fn add_pending(&mut self, urls: &[Url]) -> Result<()> {
        if urls.is_empty() {
            return Ok(());
        }
        let transaction = self.write()?;
        for url in urls {
            transaction.execute(
                "UPDATE domains SET pending = pending + 1 WHERE hash = ?1",
                [url_domain(url)],
            )?;
        }
        transaction.commit()
    }

    /// Uncounts a page that is done.
    pub fn remove_pending(&mut self, url: &Url) -> Result<()> {
        self.connection.execute(
            "UPDATE domains SET pending = pending - 1 WHERE hash = ?1 AND pending > 0",
            [url_domain(url)],
        )?;
        Ok(())
    }

    /// Call once when a crawl starts: nothing is pending yet.
    pub fn reset_pending(&mut self) -> Result<()> {
        self.connection
            .execute("UPDATE domains SET pending = 0 WHERE pending <> 0", [])?;
        Ok(())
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

/// Domain hash of a URL, as stored.
fn url_domain(url: &Url) -> i64 {
    hash(domain_name(url.host_str().unwrap_or_default())) as i64
}

/// Makes sure the rows of `host` and its domain exist.
fn add_host(transaction: &Transaction, host: &str) -> Result<()> {
    let name = domain_name(host);
    // SQLite integers are signed: same 64 bits, read back with `as u64`.
    let hash = hash(name) as i64;
    let known = transaction
        .prepare_cached("SELECT 1 FROM domains WHERE hash = ?1")?
        .exists([hash])?;
    if !known {
        let workers: i64 =
            transaction.query_row("SELECT COUNT(*) FROM workers", [], |row| row.get(0))?;
        let worker = hash as u64 % workers.max(1) as u64;
        transaction.execute(
            "INSERT INTO domains (hash, name, worker, last_visit) VALUES (?1, ?2, ?3, ?4)",
            params![hash, name, worker as i64, timestamp(SystemTime::now())],
        )?;
    }
    transaction.execute(
        "INSERT OR IGNORE INTO subdomains (host, domain_hash) VALUES (?1, ?2)",
        params![host, hash],
    )?;
    Ok(())
}

/// Puts the domain of `host` back in line if its robots.txt is usable. It
/// starts a little before the others, however long it was away.
fn give_turn(transaction: &Transaction, share: &Share, host: &str) -> Result<()> {
    let start = "MAX(vruntime, COALESCE(
        (SELECT floor FROM workers WHERE id = domains.worker), 0.0) - ?2)";
    transaction
        .prepare_cached(&format!(
            "UPDATE domains SET vruntime = {start}, turn = {start} + ?3 * last_visit
             WHERE hash = ?1 AND turn IS NULL
               AND EXISTS (SELECT 1 FROM subdomains s WHERE s.host = ?4
                           AND s.robots IN ('found', 'allow_all'))"
        ))?
        .execute(params![
            hash(domain_name(host)) as i64,
            share.new_bonus_ms,
            share.wait,
            host
        ])?;
    Ok(())
}

/// Milliseconds since 1970.
fn timestamp(time: SystemTime) -> i64 {
    millis(time.duration_since(UNIX_EPOCH).unwrap_or_default())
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
            Database::open(&path).unwrap().reset_workers(1).unwrap();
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
        pub fn result(&self, url: &str) -> Option<String> {
            let sql = "SELECT \"result\" FROM pages WHERE url = ?1";
            self.connection.query_row(sql, [url], |row| row.get(0)).unwrap()
        }

        pub fn pending(&self, domain: &str) -> u32 {
            let sql = "SELECT pending FROM domains WHERE name = ?1";
            self.connection.query_row(sql, [domain], |row| row.get(0)).unwrap()
        }

        /// Every known address.
        pub fn urls(&self) -> Vec<String> {
            let mut query = self.connection.prepare("SELECT url FROM pages").unwrap();
            let rows = query.query_map([], |row| row.get(0));
            rows.unwrap().map(|row| row.unwrap()).collect()
        }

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
            Robots::Banned("test".into()),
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
        database.insert("a.com", &Robots::Banned("test".into()), time).unwrap();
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
    fn pending_counts_and_reset() {
        let file = TestFile::new("pending");
        let mut database = Database::open(&file.0).unwrap();
        let url = Url::parse("http://a.com/").unwrap();
        database.add_links(&[url.clone()]).unwrap();
        database.add_pending(&[url.clone(), url.clone()]).unwrap();
        assert_eq!(database.pending("a.com"), 2);
        database.remove_pending(&url).unwrap();
        assert_eq!(database.pending("a.com"), 1);
        database.reset_pending().unwrap();
        database.remove_pending(&url).unwrap();
        assert_eq!(database.pending("a.com"), 0);
    }

    #[test]
    fn crawl_is_over_when_everybody_looked_after_the_last_work() {
        let file = TestFile::new("over");
        let mut database = Database::open(&file.0).unwrap();
        database.reset_workers(2).unwrap();
        let look = |database: &mut Database, id| {
            let seen = database.times_finished().unwrap();
            database.worker_saw(id, Some(seen)).unwrap();
        };
        assert!(!database.crawl_is_over().unwrap());
        // Worker 0 looks while worker 1 still works.
        database.worker_finished(0).unwrap();
        look(&mut database, 0);
        assert!(!database.crawl_is_over().unwrap());
        // Worker 1 may have left work for worker 0, which must look again.
        database.worker_finished(1).unwrap();
        look(&mut database, 1);
        assert!(!database.crawl_is_over().unwrap());
        look(&mut database, 0);
        assert!(database.crawl_is_over().unwrap());
        // Work was found after all.
        database.worker_saw(0, None).unwrap();
        assert!(!database.crawl_is_over().unwrap());
    }

    #[test]
    fn old_database_gains_the_ban_reason() {
        let file = TestFile::new("old");
        let mut database = Database::open(&file.0).unwrap();
        let banned = Robots::Banned("too large".into());
        database.insert("a.com", &banned, SystemTime::now()).unwrap();
        let drop = "ALTER TABLE subdomains DROP COLUMN ban_reason";
        database.connection.execute_batch(drop).unwrap();

        Database::create(&file.0).unwrap();
        Database::create(&file.0).unwrap();
        let mut database = Database::open(&file.0).unwrap();
        let unknown = Robots::Banned("unknown".into());
        assert_eq!(database.get("a.com").unwrap(), Some(unknown));
        database.insert("a.com", &banned, SystemTime::now()).unwrap();
        assert_eq!(database.get("a.com").unwrap(), Some(banned));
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
