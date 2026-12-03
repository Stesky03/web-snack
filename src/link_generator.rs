//! Link-Generator: cleans the links that are saved and chooses the ones sent
//! to the Scheduler. See `LINK_GENERATOR.md`.

use std::{
    collections::{HashMap, HashSet},
    time::{Duration, SystemTime},
};

use url::Url;

use crate::{
    domain::{Database, domain_name, hash},
    parameters::Parameters,
    robots::Robots,
};

pub struct LinkGenerator {
    /// This worker's number and how many there are.
    pub worker: usize,
    workers: usize,
    /// URLs queued or in flight.
    pending: HashSet<Url>,
    /// robots.txt addresses not to send again in this run.
    given_up: HashSet<Url>,
    /// Domains never to crawl, with all their subdomains.
    blacklist: Vec<String>,
    /// Query parameters to remove; a final `*` matches any ending.
    tracking: Vec<String>,
    /// Age at which a stored robots.txt is requested again.
    robots_max_age: Duration,
    /// Most URLs in `pending`.
    queue_limit: usize,
    /// Most URLs in `pending` of one domain.
    max_pending_per_domain: usize,
}

impl LinkGenerator {
    /// `parameters` are those of this worker, see `Parameters::for_worker`.
    pub fn new(
        blacklist: Vec<String>,
        tracking: Vec<String>,
        parameters: &Parameters,
        worker: usize,
        workers: usize,
    ) -> Self {
        Self {
            worker,
            workers,
            pending: HashSet::new(),
            given_up: HashSet::new(),
            blacklist,
            tracking,
            robots_max_age: Duration::from_millis(parameters.robots_max_age_ms),
            queue_limit: parameters.queue_limit(),
            max_pending_per_domain: parameters.max_pending_per_domain,
        }
    }

    /// Cleans found links and saves them, for any worker.
    pub fn record(&self, database: &mut Database, links: &[Url]) -> rusqlite::Result<()> {
        let links: Vec<Url> = links
            .iter()
            .filter_map(|link| clean(link, &self.tracking))
            // robots.txt is requested on its own terms, never as a page.
            .filter(|link| !is_robots(link) && !self.blacklisted(link))
            .collect();
        database.add_links(&links)
    }

    /// URLs to fill the Scheduler's queue, at most `max_pending_per_domain` for
    /// each domain. A site whose robots.txt is missing or expired gets only its
    /// robots.txt; its pages stay saved.
    pub fn next_batch(&mut self, database: &mut Database) -> rusqlite::Result<Vec<Url>> {
        let room = self.queue_limit.saturating_sub(self.pending.len());
        if room == 0 {
            return Ok(Vec::new());
        }
        let now = SystemTime::now();
        let fresh_after = now.checked_sub(self.robots_max_age).unwrap_or(std::time::UNIX_EPOCH);

        let mut batch = Vec::new();
        let mut refused = Vec::new();
        // Taken in this batch, so not yet counted as pending in the database.
        let mut taken: HashMap<String, usize> = HashMap::new();

        // New sites may fill only half of the queue, or no page would get in.
        let robots_queued = self.pending.iter().filter(|url| is_robots(url)).count();
        let robots_room = (self.queue_limit / 2).saturating_sub(robots_queued).min(room);
        if robots_room > 0 {
            database.hosts_needing_robots(now, fresh_after, |host, pending, page| {
                if !self.owns(host) {
                    return Ok(true);
                }
                let taken = taken.entry(domain_name(host).to_owned()).or_default();
                let url = Url::parse(page).and_then(|page| page.join("/robots.txt"));
                if let Ok(url) = url
                    && pending + *taken < self.max_pending_per_domain
                    && !self.pending.contains(&url)
                    && !self.given_up.contains(&url)
                    && !self.blacklisted(&url)
                {
                    *taken += 1;
                    batch.push(url);
                }
                Ok(batch.len() < robots_room)
            })?;
        }

        if batch.len() < room {
            database.hosts_with_pages(now, fresh_after, |host, pending| {
                if !self.owns(host) {
                    return Ok(true);
                }
                let taken = taken.entry(domain_name(host).to_owned()).or_default();
                if pending + *taken >= self.max_pending_per_domain {
                    return Ok(true);
                }
                let robots = database.get(host)?;
                database.waiting_pages(host, now, |url| {
                    if self.pending.contains(&url) {
                        return true;
                    }
                    if self.blacklisted(&url) || !permits(robots.as_ref(), &url) {
                        refused.push(url);
                        return true;
                    }
                    batch.push(url);
                    *taken += 1;
                    pending + *taken < self.max_pending_per_domain && batch.len() < room
                })?;
                Ok(batch.len() < room)
            })?;
        }

        database.drop_pages(&refused)?;
        database.add_pending(&batch)?;
        self.pending.extend(batch.iter().cloned());
        Ok(batch)
    }

    /// The work on `url` has ended, in success or failure.
    pub fn done(&mut self, database: &mut Database, url: &Url) -> rusqlite::Result<()> {
        // A URL that was not sent by `next_batch` was never counted.
        if self.pending.remove(url) {
            database.remove_pending(url)?;
        }
        Ok(())
    }

    /// Like `done`, for a URL of a dead host: its robots.txt is not sent again
    /// in this run.
    pub fn give_up(&mut self, database: &mut Database, url: &Url) -> rusqlite::Result<()> {
        self.given_up.extend(url.join("/robots.txt").ok());
        self.done(database, url)
    }

    /// Whether the domain of `host` belongs to this worker.
    fn owns(&self, host: &str) -> bool {
        hash(domain_name(host)) % self.workers as u64 == self.worker as u64
    }

    fn blacklisted(&self, url: &Url) -> bool {
        url.host_str()
            .is_some_and(|host| is_blacklisted(host, &self.blacklist))
    }
}

pub fn is_robots(url: &Url) -> bool {
    url.path() == "/robots.txt"
}

/// A link in its saved form: `http` or `https`, without fragment and tracking
/// parameters. `None` for other links.
pub fn clean(link: &Url, tracking: &[String]) -> Option<Url> {
    if !matches!(link.scheme(), "http" | "https") || link.host_str().is_none() {
        return None;
    }
    let mut url = link.clone();
    url.set_fragment(None);
    if let Some(query) = link.query() {
        // The kept parameters stay exactly as written.
        let kept: Vec<&str> = query
            .split('&')
            .filter(|pair| {
                let name = pair.split('=').next().unwrap_or_default();
                !tracking.iter().any(|entry| match entry.strip_suffix('*') {
                    Some(start) => name.starts_with(start),
                    None => name == entry,
                })
            })
            .collect();
        let kept = kept.join("&");
        url.set_query((!kept.is_empty()).then_some(&kept));
    }
    Some(url)
}

/// The `Allow` entries of a robots.txt that are links: plain paths.
pub fn allow_links(robots_url: &Url, robots: &Robots) -> Vec<Url> {
    let Robots::Found { allow, .. } = robots else {
        return Vec::new();
    };
    allow
        .iter()
        // "//host" would point to another site.
        .filter(|path| path.starts_with('/') && !path.starts_with("//"))
        .filter(|path| !path.contains(['*', '$']))
        .filter_map(|path| robots_url.join(path).ok())
        .collect()
}

/// Whether the stored robots.txt of its host lets `url` be fetched.
fn permits(robots: Option<&Robots>, url: &Url) -> bool {
    match robots {
        Some(Robots::AllowAll) => true,
        Some(Robots::Found { allow, disallow, .. }) => {
            let path = match url.query() {
                Some(query) => format!("{}?{query}", url.path()),
                None => url.path().to_owned(),
            };
            is_allowed(&path, allow, disallow)
        }
        _ => false,
    }
}

/// Whether `host` is a blacklisted domain or a subdomain of one.
pub fn is_blacklisted(host: &str, blacklist: &[String]) -> bool {
    let host = host.trim_end_matches('.');
    blacklist.iter().any(|domain| {
        host.strip_suffix(domain.as_str())
            .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
    })
}

/// Whether `path` (URL path plus `?query`) may be fetched.
///
/// The longest matching rule wins, `Allow` wins a tie, and a path that
/// matches no rule is allowed.
pub fn is_allowed(path: &str, allow: &[String], disallow: &[String]) -> bool {
    let longest = |rules: &[String]| {
        rules
            .iter()
            .filter(|rule| !rule.is_empty() && matches(rule, path))
            .map(|rule| rule.len())
            .max()
    };
    // `None` (no match) sorts below every `Some`.
    longest(allow) >= longest(disallow)
}

/// Whether `rule` matches `path` from its start. `*` matches any run of
/// characters; a final `$` requires the match to reach the end of `path`.
fn matches(rule: &str, path: &str) -> bool {
    let (rule, anchored) = match rule.strip_suffix('$') {
        Some(stripped) => (stripped, true),
        None => (rule, false),
    };

    // The literal pieces between the `*`s. The first must be a prefix.
    let mut pieces = rule.split('*').peekable();
    let Some(mut rest) = path.strip_prefix(pieces.next().unwrap_or_default()) else {
        return false;
    };
    if pieces.peek().is_none() {
        return !anchored || rest.is_empty();
    }

    // Each later piece is taken at its first occurrence, except an anchored
    // last piece, which must end the path.
    while let Some(piece) = pieces.next() {
        if anchored && pieces.peek().is_none() {
            return rest.ends_with(piece);
        }
        let Some(start) = rest.find(piece) else {
            return false;
        };
        rest = &rest[start + piece.len()..];
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::tests::TestFile;

    const DAY: Duration = Duration::from_secs(86_400);

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn generator() -> LinkGenerator {
        generator_for(80, 10)
    }

    /// `downloads` is a tenth of the queue.
    fn generator_for(queue: usize, per_domain: usize) -> LinkGenerator {
        let mut parameters = crate::parameters::tests::small();
        parameters.downloads = queue / 10;
        parameters.max_pending_per_domain = per_domain;
        LinkGenerator::new(rules(&["wikipedia.org"]), rules(&["utm_*", "fbclid"]), &parameters, 0, 1)
    }

    fn found(allow: &[&str], disallow: &[&str]) -> Robots {
        Robots::Found {
            raw: String::new(),
            delay: None,
            allow: rules(allow),
            disallow: rules(disallow),
        }
    }

    fn database(name: &str) -> (TestFile, Database) {
        let file = TestFile::new(name);
        let database = Database::open(&file.0).unwrap();
        (file, database)
    }

    fn batch(generator: &mut LinkGenerator, database: &mut Database) -> Vec<String> {
        let urls = generator.next_batch(database).unwrap();
        urls.into_iter().map(String::from).collect()
    }

    #[test]
    fn cleaning() {
        let tracking = rules(&["utm_*", "fbclid"]);
        let cleaned = |text| clean(&url(text), &tracking).map(String::from);
        let is = |text: &str| Some(text.to_owned());
        assert_eq!(cleaned("HTTP://A.com:80/x#top"), is("http://a.com/x"));
        assert_eq!(cleaned("http://a.com/?utm_source=1&fbclid=2"), is("http://a.com/"));
        assert_eq!(
            cleaned("http://a.com/?b=%20+&utm_x=1&a&fbclid2=3"),
            is("http://a.com/?b=%20+&a&fbclid2=3")
        );
        for other in ["mailto:me@a.com", "javascript:void(0)", "ftp://a.com/", "data:,x"] {
            assert_eq!(cleaned(other), None);
        }
    }

    #[test]
    fn tracking_file_loads() {
        let list = crate::parameters::load_list("tracking.json").unwrap();
        assert!(list.contains(&"utm_*".to_owned()));
    }

    #[test]
    fn plain_allow_entries_are_links() {
        let robots = found(&["/a", "/b/*.html", "/c$", "d", "//evil.com/x"], &[]);
        let links = allow_links(&url("https://a.com/robots.txt"), &robots);
        assert_eq!(links, [url("https://a.com/a")]);
    }

    #[test]
    fn saved_links_are_clean_and_filtered() {
        let (_file, mut database) = database("record");
        let links = [
            "http://a.com/x#1",
            "http://a.com/x#2",
            "http://a.com/robots.txt",
            "http://it.wikipedia.org/",
            "mailto:me@a.com",
        ];
        generator().record(&mut database, &links.map(url)).unwrap();
        assert_eq!(database.urls(), ["http://a.com/x"]);
    }

    #[test]
    fn new_site_gets_robots_before_pages() {
        let (_file, mut database) = database("new-site");
        let mut generator = generator();
        let links = ["http://a.com/x", "http://a.com/private/y", "http://a.com/z"];
        generator.record(&mut database, &links.map(url)).unwrap();

        assert_eq!(batch(&mut generator, &mut database), ["http://a.com/robots.txt"]);
        // Pending: not sent twice.
        assert!(batch(&mut generator, &mut database).is_empty());

        let robots = found(&[], &["/private"]);
        database.insert("a.com", &robots, SystemTime::now()).unwrap();
        let robots_url = url("http://a.com/robots.txt");
        generator.done(&mut database, &robots_url).unwrap();
        let sent = batch(&mut generator, &mut database);
        assert_eq!(sent, ["http://a.com/x", "http://a.com/z"]);
        assert_eq!(database.result("http://a.com/private/y").as_deref(), Some("dropped"));
        assert!(batch(&mut generator, &mut database).is_empty());
    }

    fn pages(host: &str, n: usize) -> Vec<Url> {
        (0..n).rev().map(|i| url(&format!("http://{host}/{i}"))).collect()
    }

    #[test]
    fn at_most_ten_per_domain_oldest_first() {
        let (_file, mut database) = database("per-domain");
        let mut generator = generator();
        let links = pages("a.com", 25);
        generator.record(&mut database, &links).unwrap();
        database.insert("a.com", &Robots::AllowAll, SystemTime::now()).unwrap();

        assert_eq!(generator.next_batch(&mut database).unwrap(), links[..10]);
        assert_eq!(database.pending("a.com"), 10);
        assert!(generator.next_batch(&mut database).unwrap().is_empty());

        for done in &links[..3] {
            database.add_page(done, "p").unwrap();
            generator.done(&mut database, done).unwrap();
        }
        assert_eq!(database.pending("a.com"), 7);
        assert_eq!(generator.next_batch(&mut database).unwrap(), links[10..13]);
    }

    #[test]
    fn subdomains_share_the_limit_of_their_domain() {
        let (_file, mut database) = database("shared-limit");
        let mut generator = generator();
        for host in ["x.a.com", "y.a.com", "b.com"] {
            generator.record(&mut database, &pages(host, 8)).unwrap();
            database.insert(host, &Robots::AllowAll, SystemTime::now()).unwrap();
        }
        generator.next_batch(&mut database).unwrap();
        assert_eq!(database.pending("a.com"), 10);
        assert_eq!(database.pending("b.com"), 8);
    }

    #[test]
    fn queue_limit_leaves_half_to_pages() {
        let (_file, mut database) = database("half");
        let mut generator = generator_for(20, 10);
        for i in 0..50 {
            generator.record(&mut database, &pages(&format!("new{i}.com"), 1)).unwrap();
        }
        for host in ["a.com", "b.com"] {
            generator.record(&mut database, &pages(host, 30)).unwrap();
            database.insert(host, &Robots::AllowAll, SystemTime::now()).unwrap();
        }
        let batch = generator.next_batch(&mut database).unwrap();
        assert_eq!(batch.len(), 20);
        assert_eq!(batch.iter().filter(|url| is_robots(url)).count(), 10);
        assert!(generator.next_batch(&mut database).unwrap().is_empty());
    }

    #[test]
    fn every_domain_has_one_worker() {
        let (_file, mut database) = database("owners");
        let hosts: Vec<_> = (0..30).map(|i| format!("www.site{i}.com")).collect();
        for host in &hosts {
            generator().record(&mut database, &pages(host, 1)).unwrap();
        }
        let parameters = crate::parameters::tests::small();
        let mut sent = Vec::new();
        for worker in 0..3 {
            let mut generator = LinkGenerator::new(vec![], vec![], &parameters, worker, 3);
            let batch = generator.next_batch(&mut database).unwrap();
            assert!(!batch.is_empty() && batch.len() < 30);
            sent.extend(batch.iter().map(|url| url.host_str().unwrap().to_owned()));
        }
        sent.sort();
        let mut expected = hosts;
        expected.sort();
        assert_eq!(sent, expected);
    }

    #[test]
    fn given_up_robots_is_not_sent_again() {
        let (_file, mut database) = database("given-up");
        let mut generator = generator();
        generator.record(&mut database, &pages("a.com", 1)).unwrap();
        let robots = generator.next_batch(&mut database).unwrap().remove(0);
        generator.give_up(&mut database, &robots).unwrap();
        assert_eq!(database.pending("a.com"), 0);
        assert!(generator.next_batch(&mut database).unwrap().is_empty());
    }

    #[test]
    fn expired_or_unavailable_robots_is_requested_again() {
        let (_file, mut database) = database("expired");
        let links = ["http://old.com/x", "http://down.com/x", "http://no.com/x", "http://ban.com/x"];
        generator().record(&mut database, &links.map(url)).unwrap();
        let now = SystemTime::now();
        database.insert("old.com", &Robots::AllowAll, now - DAY - DAY).unwrap();
        database.insert("down.com", &Robots::Unavailable, now).unwrap();
        database.insert("no.com", &Robots::DisallowAll, now).unwrap();
        database.insert("ban.com", &Robots::Banned("test".into()), now - DAY - DAY).unwrap();
        let mut sent = batch(&mut generator(), &mut database);
        sent.sort();
        assert_eq!(sent, ["http://down.com/robots.txt", "http://old.com/robots.txt"]);
    }

    #[test]
    fn only_due_retries_are_sent() {
        let (_file, mut database) = database("due");
        let [due, later, never, ok] =
            ["http://a.com/due", "http://a.com/later", "http://a.com/never", "http://a.com/ok"]
                .map(url);
        database.insert("a.com", &Robots::AllowAll, SystemTime::now()).unwrap();
        database.add_failure(&due, "network_error", Duration::ZERO, 5).unwrap();
        database.add_failure(&later, "network_error", DAY, 5).unwrap();
        database.add_failure(&never, "request_failure", Duration::ZERO, 0).unwrap();
        database.add_page(&ok, "p").unwrap();
        assert_eq!(batch(&mut generator(), &mut database), ["http://a.com/due"]);
    }

    fn rules(list: &[&str]) -> Vec<String> {
        list.iter().map(|rule| rule.to_string()).collect()
    }

    #[test]
    fn blacklist_file() {
        let list = crate::parameters::load_list("blacklist.json").unwrap();
        assert!(is_blacklisted("wikipedia.org", &list));
        assert!(is_blacklisted("it.m.wikipedia.org", &list));
        assert!(!is_blacklisted("notwikipedia.org", &list));
        assert!(!is_blacklisted("wikipedia.org.example.com", &list));
    }

    #[test]
    fn prefix() {
        assert!(matches("/search", "/search"));
        assert!(matches("/search", "/searching?q=x"));
        assert!(!matches("/search", "/a/search"));
        assert!(!matches("/Search", "/search"));
    }

    #[test]
    fn star() {
        assert!(matches("/*?sort=", "/list?sort=up"));
        assert!(!matches("/*?sort=", "/list?page=2"));
        assert!(matches("/a*b*c", "/a-b-c-d"));
        assert!(!matches("/a*b*c", "/a-c-b"));
        assert!(matches("/a*", "/a"));
    }

    #[test]
    fn dollar() {
        assert!(matches("/$", "/"));
        assert!(!matches("/$", "/a"));
        assert!(matches("/*.pdf$", "/a.pdf/b.pdf"));
        assert!(!matches("/*.pdf$", "/b.pdf?x=1"));
        assert!(!matches("/a*a$", "/a"));
        assert!(matches("/a*$", "/abc"));
    }

    #[test]
    fn precedence() {
        let allow = rules(&["/search/about", "/tie"]);
        let disallow = rules(&["/search", "/tie"]);
        assert!(is_allowed("/articles/1", &allow, &disallow));
        assert!(!is_allowed("/search?q=x", &allow, &disallow));
        assert!(is_allowed("/search/about", &allow, &disallow));
        assert!(is_allowed("/tie", &allow, &disallow));
    }

    #[test]
    fn block_all_and_empty_rules() {
        assert!(!is_allowed("/a", &[], &rules(&["/"])));
        assert!(is_allowed("/a", &[], &rules(&[""])));
        assert!(is_allowed("/a", &[], &[]));
    }
}
