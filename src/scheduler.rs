//! Score-based Scheduler of one worker. Many downloads at once, but only one
//! for each domain.

use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashMap, HashSet},
    error::Error,
    time::{Duration, Instant, SystemTime},
};

use reqwest::Client;
use tokio::task::JoinSet;
use url::Url;

use crate::{
    domain::{Database, domain_name},
    files::Files,
    last_request::{LastRequest, LastRequests},
    link_generator::{LinkGenerator, allow_links, is_robots},
    parameters::{Parameters, Weights},
    parser,
    request::{self, Kind, Outcome, Reason},
    robots::{self, Robots},
};

/// How often a worker looks for links found by the others.
const POLL: Duration = Duration::from_millis(500);

/// The score terms of a URL, see `SCORE.md`. Only `enqueued` is filled and
/// used so far, so the order is first in, first out.
#[derive(Debug, Default)]
pub struct Score {
    pub delay: f64,
    pub path_length: f64,
    /// Seconds from the start of the run to the moment the URL was added.
    pub enqueued: f64,
    pub serve_time: f64,
    pub errors: f64,
    pub content_size: f64,
}

impl Score {
    /// Waiting time grows equally for every URL, so this never needs updating.
    fn key(&self, weights: &Weights) -> f64 {
        -weights.aging * self.enqueued
    }
}

/// A URL in the heap: highest key first, then the one added first.
#[derive(Debug)]
pub struct ScoredUrl {
    pub key: f64,
    /// Counts the URLs added before this one.
    pub order: u64,
    pub url: Url,
}

impl Ord for ScoredUrl {
    fn cmp(&self, other: &Self) -> Ordering {
        let by_key = self.key.total_cmp(&other.key);
        by_key.then(other.order.cmp(&self.order))
    }
}

impl PartialOrd for ScoredUrl {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for ScoredUrl {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for ScoredUrl {}

pub struct Scheduler {
    parameters: Parameters,
    database: Database,
    files: Files,
    links: LinkGenerator,
    client: Client,
    heap: BinaryHeap<ScoredUrl>,
    /// Downloads in progress.
    requests: JoinSet<(ScoredUrl, Kind, Outcome, Duration)>,
    /// Domains with a download in progress.
    busy: HashSet<String>,
    last_requests: LastRequests,
    /// Hosts whose robots.txt was unavailable, keyed by full host name.
    unavailable: LastRequests,
    /// Unavailable answers in a row, keyed by full host name.
    robots_tries: HashMap<String, u32>,
    start: Instant,
    added: u64,
}

impl Scheduler {
    pub fn new(
        parameters: Parameters,
        mut database: Database,
        files: Files,
        links: LinkGenerator,
    ) -> reqwest::Result<Self> {
        database.share = parameters.share.clone();
        Ok(Self {
            client: request::client(&parameters)?,
            parameters,
            database,
            files,
            links,
            heap: BinaryHeap::new(),
            requests: JoinSet::new(),
            busy: HashSet::new(),
            last_requests: LastRequests::new(),
            unavailable: LastRequests::new(),
            robots_tries: HashMap::new(),
            start: Instant::now(),
            added: 0,
        })
    }

    pub fn add(&mut self, url: Url) {
        let score = Score {
            enqueued: self.start.elapsed().as_secs_f64(),
            ..Score::default()
        };
        self.heap.push(ScoredUrl {
            key: score.key(&self.parameters.weights),
            order: self.added,
            url,
        });
        self.added += 1;
    }

    /// Works until no worker has anything left to do, or the files folder is
    /// full. Retries that are not due yet wait for the next run.
    pub async fn run(&mut self) -> Result<(), Box<dyn Error>> {
        let worker = self.links.worker;
        let mut working = true;
        loop {
            if self.database.files_bytes()? >= self.parameters.max_files_bytes {
                return self.finish_requests().await;
            }
            let idle = self.requests.is_empty() && self.heap.is_empty();
            if idle && working {
                working = false;
                self.database.worker_finished(worker)?;
            }
            let seen = self.database.times_finished()?;
            self.refill()?;
            if self.requests.is_empty() && self.heap.is_empty() {
                self.database.worker_saw(worker, Some(seen))?;
                if self.database.crawl_is_over()? {
                    return Ok(());
                }
                // The others may still find links for this worker.
                tokio::time::sleep(POLL).await;
                continue;
            }
            if !working {
                working = true;
                self.database.worker_saw(worker, None)?;
            }

            // A URL that needs no request makes room for another one.
            let mut made_room = false;
            while self.requests.len() < self.parameters.downloads
                && let Some(next) = self.pop_ready()
            {
                made_room |= !self.start_request(next)?;
            }
            if made_room {
                continue;
            }

            // Wait for the first of: a download that ends, a site that is
            // ready, the time to look for links found by other workers.
            let free = self.requests.len() < self.parameters.downloads;
            let wait = self.shortest_wait().unwrap_or(POLL).min(POLL);
            tokio::select! {
                Some(ended) = self.requests.join_next() => {
                    let (next, kind, outcome, elapsed) = ended?;
                    self.finish(next, kind, outcome, elapsed).await?;
                }
                _ = tokio::time::sleep(wait), if free => {}
            }
        }
    }

    /// Stores the downloads in progress and starts no others.
    async fn finish_requests(&mut self) -> Result<(), Box<dyn Error>> {
        println!("worker {}: the files folder is full, stopping", self.links.worker);
        while let Some(ended) = self.requests.join_next().await {
            let (next, kind, outcome, elapsed) = ended?;
            self.finish(next, kind, outcome, elapsed).await?;
        }
        Ok(())
    }

    /// Asks the Link-Generator to fill the queue.
    fn refill(&mut self) -> rusqlite::Result<()> {
        for url in self.links.next_batch(&mut self.database)? {
            self.add(url);
        }
        Ok(())
    }

    /// The best URL that may be requested now. The others stay in the heap.
    fn pop_ready(&mut self) -> Option<ScoredUrl> {
        let mut waiting = Vec::new();
        let mut ready = None;
        while let Some(next) = self.heap.pop() {
            if self.wait(&next.url).is_some_and(|wait| wait.is_zero()) {
                ready = Some(next);
                break;
            }
            waiting.push(next);
        }
        self.heap.extend(waiting);
        ready
    }

    fn shortest_wait(&self) -> Option<Duration> {
        self.heap.iter().filter_map(|next| self.wait(&next.url)).min()
    }

    /// How long until `url` may be requested; `None` while its domain is busy.
    fn wait(&self, url: &Url) -> Option<Duration> {
        let host = url.host_str().unwrap_or_default();
        let domain = domain_name(host);
        if self.busy.contains(domain) {
            return None;
        }
        let remaining = |last: &LastRequest| last.delay.saturating_sub(last.at.elapsed());
        let domain = self.last_requests.get(domain).map(remaining);
        let host = self.unavailable.get(host).map(remaining);
        Some(domain.max(host).unwrap_or_default())
    }

    /// Starts the download of `next`, or of its robots.txt if that is missing.
    /// False if nothing is to be downloaded.
    fn start_request(&mut self, next: ScoredUrl) -> Result<bool, Box<dyn Error>> {
        let host = next.url.host_str().unwrap_or_default();
        let robots = self.database.get(host)?;
        let forbidden = matches!(robots, Some(Robots::DisallowAll | Robots::Banned(_)));
        if self.gave_up(host) {
            self.links.give_up(&mut self.database, &next.url)?;
            return Ok(false);
        }
        if forbidden && !is_robots(&next.url) {
            self.links.done(&mut self.database, &next.url)?;
            return Ok(false);
        }
        let missing = matches!(robots, None | Some(Robots::Unavailable));
        let (kind, url) = if missing || is_robots(&next.url) {
            (Kind::Robots, next.url.join("/robots.txt")?)
        } else {
            (Kind::Page, next.url.clone())
        };

        self.busy.insert(domain_name(host).to_owned());
        let client = self.client.clone();
        let limit = self.parameters.max_body_bytes;
        self.requests.spawn(async move {
            let start = Instant::now();
            let outcome = request::fetch(&client, url, kind, limit).await;
            (next, kind, outcome, start.elapsed())
        });
        Ok(true)
    }

    /// Stores the outcome of a download.
    async fn finish(
        &mut self,
        next: ScoredUrl,
        kind: Kind,
        outcome: Outcome,
        elapsed: Duration,
    ) -> Result<(), Box<dyn Error>> {
        print(&outcome);
        let host = next.url.host_str().unwrap_or_default().to_owned();
        self.busy.remove(domain_name(&host));
        // The delay counts from the end of the request, or longer if
        // robots.txt has just asked for it.
        self.update_last_request(&host)?;

        match kind {
            Kind::Robots => {
                let robots = self.store_robots(&next.url, &host, outcome)?;
                self.update_last_request(&host)?;
                if robots == Robots::Unavailable && self.gave_up(&host) {
                    self.links.give_up(&mut self.database, &next.url)?;
                } else if robots == Robots::Unavailable || !is_robots(&next.url) {
                    self.heap.push(next);
                } else {
                    self.links.done(&mut self.database, &next.url)?;
                }
            }
            Kind::Page => {
                self.store_page(&next.url, outcome).await?;
                let last = self.last_requests.get(domain_name(&host));
                let delay = last.map(|last| last.delay).unwrap_or_default();
                self.database.charge(&next.url, delay, elapsed)?;
                self.links.done(&mut self.database, &next.url)?;
            }
        }
        Ok(())
    }

    fn store_robots(
        &mut self,
        page: &Url,
        host: &str,
        outcome: Outcome,
    ) -> Result<Robots, Box<dyn Error>> {
        if let Some(link) = robots::redirect_target(&outcome) {
            self.links.record(&mut self.database, &[link])?;
        }
        let robots = robots::from_outcome(outcome, &self.parameters.user_agent);
        self.database.insert(host, &robots, SystemTime::now())?;
        let allowed = allow_links(&page.join("/robots.txt")?, &robots);
        self.links.record(&mut self.database, &allowed)?;

        if robots == Robots::Unavailable {
            let delay = Duration::from_millis(self.parameters.unavailable_delay_ms);
            let at = Instant::now();
            *self.robots_tries.entry(host.to_owned()).or_default() += 1;
            self.unavailable.insert(host.to_owned(), LastRequest { at, delay });
        } else {
            self.robots_tries.remove(host);
        }
        if robots != Robots::Unavailable || self.gave_up(host) {
            self.unavailable.remove(host);
        }
        Ok(robots)
    }

    /// Whether robots.txt was unavailable too many times in this run.
    fn gave_up(&self, host: &str) -> bool {
        let tries = self.robots_tries.get(host).copied().unwrap_or_default();
        tries >= self.parameters.max_robots_tries
    }

    async fn store_page(&mut self, url: &Url, outcome: Outcome) -> Result<(), Box<dyn Error>> {
        match outcome {
            // The Analyzer is not written yet.
            Outcome::Ok(content, _) => {
                // The file first: a row must never point at nothing.
                let (path, grown) = self.files.save(url, &content)?;
                self.database.add_files_bytes(self.links.worker, grown)?;
                let page = url.clone();
                let parsing = tokio::task::spawn_blocking(move || parser::parse(&content, &page));
                self.links.record(&mut self.database, &parsing.await?)?;
                // Last: a page marked as done has its links saved.
                self.database.add_page(url, &path.to_string_lossy())?;
            }
            Outcome::RequestFailure(metadata, reason) => {
                if matches!(metadata.status, 301 | 302 | 303 | 307 | 308) {
                    self.links.record(&mut self.database, &[metadata.final_url])?;
                }
                let may_go_away = matches!(metadata.status, 429 | 500..=599);
                let retry = reason == Reason::Status && may_go_away;
                self.save_failure(url, "request_failure", retry)?;
            }
            Outcome::NetworkError(_) => self.save_failure(url, "network_error", true)?,
        }
        Ok(())
    }

    fn save_failure(&mut self, url: &Url, result: &str, retry: bool) -> rusqlite::Result<()> {
        let first = Duration::from_millis(self.parameters.retry_delay_ms);
        let max = if retry { self.parameters.max_failures } else { 0 };
        self.database.add_failure(url, result, first, max)
    }

    /// Starts the delay of the domain: the longest one its subdomains ask for.
    fn update_last_request(&mut self, host: &str) -> Result<(), Box<dyn Error>> {
        let domain = domain_name(host);
        let default = Duration::from_millis(self.parameters.default_delay_ms);
        let asked = self.database.longest_delay(domain)?.unwrap_or_default();
        let last = LastRequest {
            at: Instant::now(),
            delay: asked.max(default),
        };
        self.last_requests.insert(domain.to_owned(), last);
        Ok(())
    }
}

fn print(outcome: &Outcome) {
    match outcome {
        Outcome::Ok(_, metadata) => println!("{}: ok, {} bytes", metadata.url, metadata.bytes),
        Outcome::RequestFailure(metadata, reason) => {
            println!("{}: {} {reason:?}", metadata.url, metadata.status);
        }
        Outcome::NetworkError(error) => println!("{}: network error {:?}", error.url, error.kind),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::mpsc,
        thread,
    };

    use super::*;
    use crate::{
        domain::tests::TestFile, files::tests::TestFolder, parameters::tests::small,
    };

    /// A server on this machine. Answers each request with `reply(path)` and
    /// reports the path and the time of the request.
    fn server(reply: fn(&str) -> &'static str) -> (String, mpsc::Receiver<(String, Instant)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut buffer = [0; 2048];
                let n = stream.read(&mut buffer).unwrap();
                let text = String::from_utf8_lossy(&buffer[..n]).into_owned();
                let path = text.split(' ').nth(1).unwrap_or_default().to_owned();
                let _ = stream.write_all(reply(&path).as_bytes());
                if sender.send((path, Instant::now())).is_err() {
                    break;
                }
            }
        });
        (base, receiver)
    }

    async fn crawl(
        name: &str,
        paths: &[&str],
        reply: fn(&str) -> &'static str,
    ) -> ((TestFile, TestFolder), Vec<(String, Instant)>) {
        let file = TestFile::new(name);
        let folder = TestFolder::new(name);
        let (base, requests) = server(reply);
        let database = Database::open(&file.0).unwrap();
        let mut scheduler = Scheduler::new(small(), database, Files::new(&folder.0), generator()).unwrap();
        for path in paths {
            scheduler.add(Url::parse(&format!("{base}{path}")).unwrap());
        }
        scheduler.run().await.unwrap();
        ((file, folder), requests.try_iter().collect())
    }

    fn seed(scheduler: &mut Scheduler, seeds: &[Url]) -> rusqlite::Result<()> {
        scheduler.links.record(&mut scheduler.database, seeds)
    }

    /// No test may reach a real site: the one that is linked is blacklisted.
    fn generator() -> LinkGenerator {
        LinkGenerator::new(vec!["c.com".into()], vec!["utm_*".into()], &small(), 0, 1)
    }

    fn paths(requests: &[(String, Instant)]) -> Vec<&str> {
        requests.iter().map(|(path, _)| path.as_str()).collect()
    }

    const PAGE: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\nhi";
    const NOT_FOUND: &str = "HTTP/1.1 404 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
    const BROKEN: &str = "HTTP/1.1 503 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

    #[tokio::test]
    async fn robots_first_then_pages_in_order_with_the_delay() {
        let (_file, requests) = crawl("order", &["/c", "/a", "/b"], |path| match path {
            "/robots.txt" => NOT_FOUND,
            _ => PAGE,
        })
        .await;
        assert_eq!(paths(&requests), ["/robots.txt", "/c", "/a", "/b"]);
        for pair in requests.windows(2) {
            assert!(pair[1].1 - pair[0].1 >= Duration::from_millis(50));
        }
    }

    #[tokio::test]
    async fn pages_are_saved_and_recorded() {
        let ((file, folder), _) = crawl("saved", &["/a", "/b"], |path| match path {
            "/robots.txt" => NOT_FOUND,
            _ => PAGE,
        })
        .await;
        let saved = Database::open(&file.0).unwrap().saved();
        assert_eq!(saved.len(), 2);
        for (_, path) in saved {
            let content = Files::new(&folder.0).load(path.as_ref()).unwrap();
            assert_eq!(content.html, "hi");
        }
    }

    #[tokio::test]
    async fn links_are_followed_from_a_seed() {
        let file = TestFile::new("links-saved");
        let folder = TestFolder::new("links-saved");
        let (base, requests) = server(|path| match path {
            "/robots.txt" => {
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nUser-agent: *\nAllow: /hint\nDisallow: /no"
            }
            "/a" => "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nConnection: close\r\n\r\n<a href='/b#x'>b</a><a href='/b?utm_id=1'>b</a><a href='/no'>n</a><a href='/old'>o</a><a href='http://c.com/'>c</a>",
            "/old" => "HTTP/1.1 301 Moved\r\nLocation: /new\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            _ => PAGE,
        });
        let mut parameters = small();
        parameters.max_body_bytes = 1000;
        let database = Database::open(&file.0).unwrap();
        let mut scheduler = Scheduler::new(parameters, database, Files::new(&folder.0), generator()).unwrap();
        seed(&mut scheduler, &[Url::parse(&format!("{base}/a#top")).unwrap()]).unwrap();
        scheduler.run().await.unwrap();

        // One robots.txt, then every permitted page once, until none is left.
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(paths(&requests), ["/robots.txt", "/a", "/hint", "/b", "/old", "/new"]);
        let database = Database::open(&file.0).unwrap();
        assert_eq!(database.result(&format!("{base}/no")).as_deref(), Some("dropped"));
        assert_eq!(database.saved().len(), 4);
    }

    #[tokio::test]
    async fn crawl_delay_is_respected() {
        // 22 bytes of rules would pass the 10-byte limit of `small`.
        let file = TestFile::new("crawl-delay");
        let folder = TestFolder::new("crawl-delay");
        let (base, requests) = server(|path| match path {
            "/robots.txt" => {
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nConnection: close\r\n\r\nUser-agent: *\nCrawl-delay: 0.3"
            }
            _ => PAGE,
        });
        let mut parameters = small();
        parameters.max_body_bytes = 100;
        let database = Database::open(&file.0).unwrap();
        let mut scheduler = Scheduler::new(parameters, database, Files::new(&folder.0), generator()).unwrap();
        scheduler.add(Url::parse(&base).unwrap());
        scheduler.run().await.unwrap();
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(paths(&requests), ["/robots.txt", "/"]);
        assert!(requests[1].1 - requests[0].1 >= Duration::from_millis(300));
    }

    #[tokio::test]
    async fn banned_site_is_dropped() {
        // robots.txt with the wrong type.
        let (_file, requests) = crawl("banned", &["/a", "/b"], |_| PAGE).await;
        assert_eq!(paths(&requests), ["/robots.txt"]);
    }

    #[tokio::test]
    async fn unavailable_robots_is_asked_again_later() {
        use std::sync::atomic::{AtomicBool, Ordering};
        static ASKED: AtomicBool = AtomicBool::new(false);
        let (_file, requests) = crawl("unavailable", &["/a"], |path| match path {
            "/robots.txt" if !ASKED.swap(true, Ordering::Relaxed) => BROKEN,
            "/robots.txt" => NOT_FOUND,
            _ => PAGE,
        })
        .await;
        assert_eq!(paths(&requests), ["/robots.txt", "/robots.txt", "/a"]);
        assert!(requests[1].1 - requests[0].1 >= Duration::from_millis(200));
    }

    #[tokio::test]
    async fn dead_site_is_given_up_after_three_tries() {
        let (_file, requests) = crawl("dead", &["/a", "/b"], |_| BROKEN).await;
        assert_eq!(paths(&requests), ["/robots.txt"; 3]);
    }

    #[tokio::test]
    async fn only_failures_that_may_go_away_get_a_retry_time() {
        let ((file, _folder), _) = crawl("failures", &["/gone", "/busy"], |path| match path {
            "/busy" => BROKEN,
            _ => NOT_FOUND,
        })
        .await;
        let database = Database::open(&file.0).unwrap();
        let mut failures = database.failures();
        failures.sort();
        assert!(failures[0].0.ends_with("/busy") && failures[0].2.is_some());
        assert!(failures[1].0.ends_with("/gone") && failures[1].2.is_none());
    }

    #[tokio::test]
    async fn seed_on_a_dead_site_stops_after_three_tries() {
        let file = TestFile::new("dead-seed");
        let folder = TestFolder::new("dead-seed");
        let (base, requests) = server(|_| BROKEN);
        let database = Database::open(&file.0).unwrap();
        let mut scheduler = Scheduler::new(small(), database, Files::new(&folder.0), generator()).unwrap();
        seed(&mut scheduler, &[Url::parse(&base).unwrap()]).unwrap();
        scheduler.run().await.unwrap();
        let requests: Vec<_> = requests.try_iter().collect();
        assert_eq!(paths(&requests), ["/robots.txt"; 3]);
    }

    /// Serves `hosts` of this machine (127.0.0.x), each request in `slow` time.
    /// Returns the most requests seen at once, in total and on one host.
    async fn busiest(downloads: usize, hosts: usize) -> (usize, usize) {
        use std::sync::{Arc, Mutex};
        let slow = Duration::from_millis(100);
        let counts = Arc::new(Mutex::new((vec![0; hosts], 0, 0)));
        let file = TestFile::new(&format!("busiest{downloads}"));
        let folder = TestFolder::new(&format!("busiest{downloads}"));
        let mut seeds = Vec::new();
        for host in 0..hosts {
            let listener = TcpListener::bind(format!("127.0.0.{}:0", host + 1)).unwrap();
            for page in ["a", "b"] {
                let address = listener.local_addr().unwrap();
                seeds.push(Url::parse(&format!("http://{address}/{page}")).unwrap());
            }
            let counts = counts.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let (mut stream, counts) = (stream.unwrap(), counts.clone());
                    thread::spawn(move || {
                        let mut buffer = [0; 2048];
                        let n = stream.read(&mut buffer).unwrap();
                        let robots = String::from_utf8_lossy(&buffer[..n]).contains("/robots.txt");
                        {
                            let mut c = counts.lock().unwrap();
                            c.0[host] += 1;
                            c.1 = c.1.max(c.0.iter().sum());
                            c.2 = c.2.max(c.0[host]);
                        }
                        thread::sleep(slow);
                        counts.lock().unwrap().0[host] -= 1;
                        let _ = stream.write_all(if robots { NOT_FOUND } else { PAGE }.as_bytes());
                    });
                }
            });
        }
        let mut parameters = small();
        parameters.downloads = downloads;
        let links = LinkGenerator::new(vec![], vec![], &parameters, 0, 1);
        let database = Database::open(&file.0).unwrap();
        let mut scheduler = Scheduler::new(parameters, database, Files::new(&folder.0), links).unwrap();
        seed(&mut scheduler, &seeds).unwrap();
        scheduler.run().await.unwrap();
        let database = Database::open(&file.0).unwrap();
        assert_eq!(database.saved().len(), hosts * 2);
        for host in 1..=hosts {
            assert_eq!(database.pending(&format!("127.0.0.{host}")), 0);
        }
        let c = counts.lock().unwrap();
        (c.1, c.2)
    }

    /// Each host links only to the next one, so workers depend on each other.
    #[test]
    fn workers_hand_links_to_each_other_and_stop_together() {
        const HOSTS: usize = 6;
        const WORKERS: usize = 4;
        let file = TestFile::new("workers-run");
        let folder = TestFolder::new("workers-run");
        let listeners: Vec<_> = (0..HOSTS)
            .map(|i| TcpListener::bind(format!("127.0.0.{}:0", i + 1)).unwrap())
            .collect();
        let bases: Vec<_> = listeners
            .iter()
            .map(|listener| format!("http://{}/", listener.local_addr().unwrap()))
            .collect();
        let (sender, requests) = mpsc::channel();
        for (i, listener) in listeners.into_iter().enumerate() {
            let next = bases.get(i + 1).cloned().unwrap_or_default();
            let sender = sender.clone();
            thread::spawn(move || {
                for stream in listener.incoming() {
                    let mut stream = stream.unwrap();
                    let mut buffer = [0; 2048];
                    let n = stream.read(&mut buffer).unwrap();
                    let robots = String::from_utf8_lossy(&buffer[..n]).contains("/robots.txt");
                    let page = PAGE.replace("hi", &format!("<a href='{next}'>x</a>"));
                    let reply = if robots { NOT_FOUND } else { &page };
                    let _ = stream.write_all(reply.as_bytes());
                    let _ = sender.send(());
                }
            });
        }

        let mut database = Database::open(&file.0).unwrap();
        database.reset_workers(WORKERS).unwrap();
        database.add_links(&[Url::parse(&bases[0]).unwrap()]).unwrap();
        let workers: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let (file, folder) = (file.0.clone(), folder.0.clone());
                thread::spawn(move || {
                    let mut parameters = small();
                    parameters.max_body_bytes = 1000;
                    let links = LinkGenerator::new(vec![], vec![], &parameters, worker, WORKERS);
                    let database = Database::open(&file).unwrap();
                    let files = Files::new(folder);
                    let mut scheduler = Scheduler::new(parameters, database, files, links).unwrap();
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .unwrap();
                    runtime.block_on(scheduler.run()).unwrap();
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
        assert_eq!(database.saved().len(), HOSTS);
        // One robots.txt and one page for each host: nothing done twice.
        assert_eq!(requests.try_iter().count(), HOSTS * 2);
    }

    #[tokio::test]
    async fn crawl_stops_when_the_files_folder_is_full() {
        let file = TestFile::new("full");
        let folder = TestFolder::new("full");
        let (base, requests) = server(|path| match path {
            "/robots.txt" => NOT_FOUND,
            _ => PAGE, // 2 bytes
        });
        let mut parameters = small();
        parameters.max_files_bytes = 5;
        for pass in 0..2 {
            let mut database = Database::open(&file.0).unwrap();
            database.reset_workers(1).unwrap();
            let files = Files::new(&folder.0);
            database.add_files_bytes(0, files.size().unwrap()).unwrap();
            let mut scheduler =
                Scheduler::new(parameters.clone(), database, files, generator()).unwrap();
            let urls = ["a", "b", "c", "d", "e"].map(|p| Url::parse(&format!("{base}/{p}")).unwrap());
            seed(&mut scheduler, &urls).unwrap();
            scheduler.run().await.unwrap();
            // Full after the third page; a new run starts full.
            let expected: &[&str] = match pass {
                0 => &["/robots.txt", "/a", "/b", "/c"],
                _ => &[],
            };
            assert_eq!(paths(&requests.try_iter().collect::<Vec<_>>()), expected);
        }
        // A higher limit goes on where it stopped.
        parameters.max_files_bytes = 1000;
        let database = Database::open(&file.0).unwrap();
        let files = Files::new(&folder.0);
        let mut scheduler = Scheduler::new(parameters, database, files, generator()).unwrap();
        scheduler.run().await.unwrap();
        assert_eq!(paths(&requests.try_iter().collect::<Vec<_>>()), ["/d", "/e"]);
    }

    #[tokio::test]
    async fn many_downloads_at_once_but_one_per_domain() {
        assert_eq!(busiest(8, 8).await, (8, 1));
    }

    #[tokio::test]
    async fn downloads_at_once_are_limited() {
        assert_eq!(busiest(3, 8).await, (3, 1));
    }

    #[tokio::test]
    async fn site_that_dies_after_its_robots_expired_is_given_up() {
        let file = TestFile::new("dies");
        let folder = TestFolder::new("dies");
        let (base, requests) = server(|_| BROKEN);
        let url = Url::parse(&format!("{base}/a")).unwrap();
        let mut database = Database::open(&file.0).unwrap();
        database.add_links(&[url.clone()]).unwrap();
        database.insert("127.0.0.1", &Robots::Unavailable, SystemTime::now()).unwrap();
        let mut scheduler = Scheduler::new(small(), database, Files::new(&folder.0), generator()).unwrap();
        // A page already queued next to the robots.txt of the Link-Generator.
        scheduler.add(url);
        let run = tokio::time::timeout(Duration::from_secs(5), scheduler.run());
        run.await.expect("endless loop").unwrap();
        assert_eq!(requests.try_iter().count(), 3);
    }

    #[test]
    fn same_key_is_first_in_first_out() {
        let url = Url::parse("http://a.com").unwrap();
        let item = |key, order| ScoredUrl { key, order, url: url.clone() };
        let mut heap = BinaryHeap::from([item(0.0, 1), item(0.0, 0), item(1.0, 2)]);
        let orders: Vec<_> = std::iter::from_fn(|| heap.pop()).map(|i| i.order).collect();
        assert_eq!(orders, [2, 0, 1]);
    }
}
