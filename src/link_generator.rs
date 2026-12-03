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
    /// Domains never to crawl, with all their subdomains.
    blacklist: Vec<String>,
    /// Query parameters to remove; a final `*` matches any ending.
    tracking: Vec<String>,
    /// Age at which a stored robots.txt is requested again.
    robots_max_age: Duration,
    /// Most URLs in `pending`.
    queue_limit: usize,
    /// Most robots.txt addresses in `pending` of one domain.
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

    /// URLs to fill the Scheduler's queue, at most one page of each domain,
    /// lowest turn first. A site whose robots.txt is missing or expired gets only its
    /// robots.txt; its pages stay saved.
    pub fn next_batch(&mut self, database: &mut Database) -> rusqlite::Result<Vec<Url>> {
        let room = self.queue_limit.saturating_sub(self.pending.len());
        if room == 0 {
            return Ok(Vec::new());
        }
        let now = SystemTime::now();
        let fresh_after = now.checked_sub(self.robots_max_age).unwrap_or(std::time::UNIX_EPOCH);

        let mut batch = Vec::new();

        // New sites may fill only half of the queue, or no page would get in.
        let mut robots_queued: HashMap<String, usize> = HashMap::new();
        for url in self.pending.iter().filter(|url| is_robots(url)) {
            let domain = domain_name(url.host_str().unwrap_or_default()).to_owned();
            *robots_queued.entry(domain).or_default() += 1;
        }
        let queued: usize = robots_queued.values().sum();
        let robots_room = (self.queue_limit / 2).saturating_sub(queued).min(room);
        if robots_room > 0 {
            database.hosts_needing_robots(now, fresh_after, |host, page| {
                if !self.owns(host) {
                    return Ok(true);
                }
                let queued = robots_queued.entry(domain_name(host).to_owned()).or_default();
                let url = Url::parse(page).and_then(|page| page.join("/robots.txt"));
                if let Ok(url) = url
                    && *queued < self.max_pending_per_domain
                    && !self.pending.contains(&url)
                    && !self.blacklisted(&url)
                {
                    *queued += 1;
                    batch.push(url);
                }
                Ok(batch.len() < robots_room)
            })?;
        }

        // One page of each site, the site that has used the least time first.
        let mut pages = Vec::new();
        let mut refused = Vec::new();
        let mut empty = Vec::new();
        let mut floor: Option<f64> = None;
        let room = room - batch.len();
        if room > 0 {
            database.domains_by_turn(self.worker, |domain, vruntime| {
                match self.next_page(database, domain, now, fresh_after, &mut refused)? {
                    Some(url) => {
                        pages.push(url);
                        floor = Some(floor.unwrap_or(vruntime).max(vruntime));
                    }
                    None => empty.push(domain),
                }
                Ok(pages.len() < room)
            })?;
        }

        database.drop_pages(&refused)?;
        for domain in empty {
            database.park(domain)?;
        }
        database.add_pending(&pages)?;
        if let Some(floor) = floor {
            database.raise_floor(self.worker, floor)?;
        }
        batch.extend(pages);
        self.pending.extend(batch.iter().cloned());
        Ok(batch)
    }

    /// The page of a domain to download next. The pages its robots.txt does
    /// not permit are added to `refused`.
    fn next_page(
        &self,
        database: &Database,
        domain: i64,
        now: SystemTime,
        fresh_after: SystemTime,
        refused: &mut Vec<Url>,
    ) -> rusqlite::Result<Option<Url>> {
        for host in database.hosts_with_pages(domain, now, fresh_after)? {
            let robots = database.get(&host)?;
            let mut page = None;
            database.waiting_pages(&host, now, |url| {
                if self.pending.contains(&url) {
                    return true;
                }
                if self.blacklisted(&url) || !permits(robots.as_ref(), &url) {
                    refused.push(url);
                    return true;
                }
                page = Some(url);
                false
            })?;
            if page.is_some() {
                return Ok(page);
            }
        }
        Ok(None)
    }

    /// The work on `url` has ended, in success or failure.
    pub fn done(&mut self, database: &mut Database, url: &Url) -> rusqlite::Result<()> {
        // A URL that was not sent by `next_batch` was never counted.
        if self.pending.remove(url) && !is_robots(url) {
            database.remove_pending(url)?;
        }
        Ok(())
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
        assert_eq!(sent, ["http://a.com/x"]);
        database.add_page(&url("http://a.com/x"), "p").unwrap();
        generator.done(&mut database, &url("http://a.com/x")).unwrap();
        assert_eq!(batch(&mut generator, &mut database), ["http://a.com/z"]);
        assert_eq!(database.result("http://a.com/private/y").as_deref(), Some("dropped"));
        assert!(batch(&mut generator, &mut database).is_empty());
    }

    fn pages(host: &str, n: usize) -> Vec<Url> {
        (0..n).rev().map(|i| url(&format!("http://{host}/{i}"))).collect()
    }

    /// Ends the visit of a page that took `seconds`.
    fn visit(generator: &mut LinkGenerator, database: &mut Database, page: &Url, seconds: u64) {
        database.add_page(page, "p").unwrap();
        database.charge(page, Duration::ZERO, Duration::from_secs(seconds)).unwrap();
        generator.done(database, page).unwrap();
    }

    fn site(database: &mut Database, host: &str, n: usize) {
        generator().record(database, &pages(host, n)).unwrap();
        database.insert(host, &Robots::AllowAll, SystemTime::now()).unwrap();
    }

    /// Visits one page at a time and returns the hosts. `seconds` is the time
    /// of a request to "slow.com"; the others take one second.
    fn visits(database: &mut Database, n: usize, seconds: u64) -> Vec<String> {
        let mut generator = generator_for(10, 10);
        generator.queue_limit = 1;
        (0..n)
            .map(|_| {
                let page = generator.next_batch(database).unwrap().remove(0);
                let host = page.host_str().unwrap().to_owned();
                let seconds = if host == "slow.com" { seconds } else { 1 };
                visit(&mut generator, database, &page, seconds);
                host
            })
            .collect()
    }

    fn times(hosts: &[String], host: &str) -> usize {
        hosts.iter().filter(|other| *other == host).count()
    }

    #[test]
    fn one_page_per_domain_oldest_first() {
        let (_file, mut database) = database("per-domain");
        let mut generator = generator();
        let links = pages("a.com", 3);
        site(&mut database, "a.com", 3);
        site(&mut database, "x.b.com", 2);
        site(&mut database, "y.b.com", 2);
        let sent = generator.next_batch(&mut database).unwrap();
        assert_eq!(sent, [links[0].clone(), url("http://x.b.com/1")]);
        assert_eq!(database.pending("b.com"), 1);
        assert!(generator.next_batch(&mut database).unwrap().is_empty());
        visit(&mut generator, &mut database, &links[0], 1);
        assert_eq!(generator.next_batch(&mut database).unwrap(), links[1..2]);
    }

    #[test]
    fn sites_take_turns_however_many_pages_they_have() {
        let (_file, mut database) = database("turns");
        for (host, n) in [("a.com", 50), ("b.com", 5), ("c.com", 5)] {
            site(&mut database, host, n);
        }
        let hosts = visits(&mut database, 15, 1);
        assert_eq!(["a.com", "b.com", "c.com"].map(|host| times(&hosts, host)), [5, 5, 5]);
    }

    #[test]
    fn slow_site_gets_fewer_visits() {
        let (_file, mut database) = database("slow");
        site(&mut database, "slow.com", 60);
        site(&mut database, "fast.com", 60);
        let hosts = visits(&mut database, 44, 10);
        assert_eq!(times(&hosts, "slow.com"), 4);
    }

    #[test]
    fn new_site_gets_a_limited_head_start() {
        let (_file, mut database) = database("head-start");
        site(&mut database, "old.com", 200);
        visits(&mut database, 100, 1);
        site(&mut database, "new.com", 100);
        let hosts = visits(&mut database, 40, 1);
        let first = hosts.iter().take_while(|host| *host == "new.com").count();
        // 10 seconds of bonus.
        assert!((9..=11).contains(&first), "{first}");
        assert!(times(&hosts, "old.com") >= 14);
    }

    #[test]
    fn idle_site_returns_without_saved_up_time() {
        let (_file, mut database) = database("idle");
        site(&mut database, "idle.com", 1);
        site(&mut database, "old.com", 300);
        visits(&mut database, 150, 1);
        generator().record(&mut database, &[url("http://idle.com/new")]).unwrap();
        site(&mut database, "idle.com", 100);
        let hosts = visits(&mut database, 30, 1);
        assert!(times(&hosts, "old.com") >= 9);
        assert!(times(&hosts, "idle.com") >= 10);
    }

    #[test]
    fn waiting_time_counts_with_its_weight() {
        let (_file, mut database) = database("wait");
        database.share.wait = 1e6;
        site(&mut database, "slow.com", 10);
        site(&mut database, "b.com", 10);
        let mut hosts = Vec::new();
        for _ in 0..6 {
            hosts.extend(visits(&mut database, 1, 10));
            std::thread::sleep(Duration::from_millis(5));
        }
        // Round-robin: the cost no longer matters.
        assert_eq!(times(&hosts, "slow.com"), 3);
    }

    #[test]
    fn turns_survive_a_restart() {
        let (_file, mut database) = database("restart");
        site(&mut database, "slow.com", 20);
        site(&mut database, "b.com", 20);
        visits(&mut database, 2, 10);
        database.reset_pending().unwrap();
        database.reset_workers(1).unwrap();
        database.reset_turns().unwrap();
        assert_eq!(visits(&mut database, 5, 10), ["b.com"; 5]);
    }

    #[test]
    fn site_with_only_forbidden_pages_is_parked() {
        let (_file, mut database) = database("parked");
        generator().record(&mut database, &pages("a.com", 3)).unwrap();
        let robots = found(&[], &["/0", "/1", "/2"]);
        database.insert("a.com", &robots, SystemTime::now()).unwrap();
        let in_line = |database: &Database| {
            let mut n = 0;
            database.domains_by_turn(0, |_, _| { n += 1; Ok(true) }).unwrap();
            n
        };
        assert_eq!(in_line(&database), 1);
        assert!(batch(&mut generator(), &mut database).is_empty());
        assert_eq!(in_line(&database), 0);
        generator().record(&mut database, &[url("http://a.com/new")]).unwrap();
        assert_eq!(batch(&mut generator(), &mut database), ["http://a.com/new"]);
    }

    #[test]
    fn site_waiting_for_a_retry_is_not_parked() {
        let (_file, mut database) = database("retry-parked");
        database.insert("a.com", &Robots::AllowAll, SystemTime::now()).unwrap();
        let page = url("http://a.com/x");
        let soon = Duration::from_millis(100);
        database.add_failure(&page, "network_error", soon, 5).unwrap();
        assert!(batch(&mut generator(), &mut database).is_empty());
        std::thread::sleep(soon * 2);
        assert_eq!(batch(&mut generator(), &mut database), ["http://a.com/x"]);
    }

    #[test]
    fn robots_of_one_domain_are_limited_and_leave_room_for_its_pages() {
        let (_file, mut database) = database("many-hosts");
        let mut generator = generator();
        site(&mut database, "www.a.com", 1);
        for i in 0..25 {
            generator.record(&mut database, &pages(&format!("s{i}.a.com"), 1)).unwrap();
        }
        let sent = generator.next_batch(&mut database).unwrap();
        assert_eq!(sent.iter().filter(|url| is_robots(url)).count(), 10);
        assert_eq!(sent.iter().filter(|url| !is_robots(url)).count(), 1);
        assert!(generator.next_batch(&mut database).unwrap().is_empty());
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
        assert_eq!(batch.len(), 12);
        assert_eq!(batch.iter().filter(|url| is_robots(url)).count(), 10);
        assert_eq!(batch.iter().filter(|url| !is_robots(url)).count(), 2);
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
    fn failed_robots_is_sent_only_when_due() {
        let (_file, mut database) = database("robots-due");
        let mut generator = generator();
        generator.record(&mut database, &pages("a.com", 1)).unwrap();
        let robots = url("http://a.com/robots.txt");
        let wait = Duration::from_millis(100);
        for _ in 0..2 {
            assert_eq!(generator.next_batch(&mut database).unwrap(), [robots.clone()]);
            database.add_robots_failure("a.com", SystemTime::now(), wait, 3).unwrap();
            generator.done(&mut database, &robots).unwrap();
            // It takes no place while it waits, even after a restart.
            assert!(generator.pending.is_empty());
            assert!(generator.next_batch(&mut database).unwrap().is_empty());
            assert!(batch(&mut self::generator(), &mut database).is_empty());
            std::thread::sleep(wait * 2);
        }
        // The third failure is the last, until it expires.
        assert_eq!(generator.next_batch(&mut database).unwrap(), [robots.clone()]);
        database.add_robots_failure("a.com", SystemTime::now(), wait, 3).unwrap();
        generator.done(&mut database, &robots).unwrap();
        std::thread::sleep(wait * 2);
        assert!(generator.next_batch(&mut database).unwrap().is_empty());
        database.add_robots_failure("a.com", SystemTime::now() - DAY - DAY, wait, 3).unwrap();
        assert_eq!(generator.next_batch(&mut database).unwrap(), [robots]);
    }

    #[test]
    fn waiting_hosts_leave_their_places_to_new_ones() {
        let (_file, mut database) = database("robots-places");
        let mut generator = generator_for(20, 10);
        for i in 0..40 {
            let host = format!("dead{i}.com");
            generator.record(&mut database, &pages(&host, 1)).unwrap();
            database.add_robots_failure(&host, SystemTime::now(), DAY, 3).unwrap();
        }
        generator.record(&mut database, &pages("new.com", 1)).unwrap();
        assert_eq!(batch(&mut generator, &mut database), ["http://new.com/robots.txt"]);
    }

    #[test]
    fn answer_clears_the_failures() {
        let (_file, mut database) = database("robots-clear");
        let now = SystemTime::now();
        database.add_links(&[url("http://a.com/x")]).unwrap();
        database.add_robots_failure("a.com", now, Duration::ZERO, 2).unwrap();
        database.insert("a.com", &Robots::AllowAll, now).unwrap();
        assert_eq!(batch(&mut generator(), &mut database), ["http://a.com/x"]);
        database.reset_pending().unwrap();
        // First failure again, so another try is due.
        database.add_robots_failure("a.com", now, Duration::ZERO, 2).unwrap();
        assert_eq!(batch(&mut generator(), &mut database), ["http://a.com/robots.txt"]);
    }

    #[test]
    fn expired_or_unavailable_robots_is_requested_again() {
        let (_file, mut database) = database("expired");
        let links = ["http://old.com/x", "http://down.com/x", "http://no.com/x", "http://ban.com/x"];
        generator().record(&mut database, &links.map(url)).unwrap();
        let now = SystemTime::now();
        database.insert("old.com", &Robots::AllowAll, now - DAY - DAY).unwrap();
        database.add_robots_failure("down.com", now, Duration::ZERO, 3).unwrap();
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
