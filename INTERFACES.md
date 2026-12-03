# Component interfaces

The data structures passed between components, what the producer guarantees and what the consumer must do. Sections say where something is not written yet. The Analyzer does not exist.

Items marked **(proposed)** are not confirmed. Names and signatures are the intended shape.

## Rules for all components

- Each worker thread has its own instance of every component and data structure.
- The database is the only point of connection between threads.
- Worker `i` owns the domains where `hash(domain) % N == i`. "Domain" means the registrable domain. The hash uses `DefaultHasher::new()`.

## 1. `.json` parameters → all components

```rust
struct Parameters {
    user_agent: String,
    downloads: usize,             // downloads at once, of all workers; the queues hold 10 times as many
    max_pending_per_domain: usize, // robots.txt addresses of one domain queued or being downloaded
    default_delay_ms: u64,
    unavailable_delay_ms: u64, // wait after robots.txt is unavailable
    robots_max_age_ms: u64,    // then robots.txt is requested again
    max_robots_tries: u32,     // then robots.txt is asked again only once expired
    timeout_ms: u64,
    max_body_bytes: u64,
    max_files_bytes: u64,      // the crawl stops when the files folder reaches it
    retry_delay_ms: u64,       // wait after the first failure of a page
    max_failures: u32,         // then the page is given up
    share: Share,              // how the sites share the queue, see LINK_GENERATOR.md
    weights: Weights,          // see SCORE.md
}
struct Share {
    delay: f64,        // weight of the delay of a site
    response: f64,     // weight of the time of a request
    wait: f64,         // weight of the time since the last visit
    new_bonus_ms: f64, // head start of a new site
}
fn load(path: &str) -> Result<Parameters, Box<dyn Error>>
```

- **`parameters.rs` guarantees:** every field is present and none is unknown. `user_agent` is not empty, `downloads`, `max_pending_per_domain`, the timeout, body limit, `max_robots_tries` `max_files_bytes` and `robots_max_age_ms` are not 0, and `aging` and the values of `share` are not negative. Otherwise loading fails at startup.

### Seeds (`seed_urls.rs`)

- **`seeds.txt`:** one URL per line. A line starting with `#` is a comment.
- **Guarantees:** every URL is valid `http` or `https`, without a fragment. A bad line stops the program at startup.

### Blacklist

```rust
fn load_list(path: &str) -> Result<Vec<String>, Box<dyn Error>>
```

- **`blacklist.json`:** a list of lowercase domain names.
- **Link-Generator:** drops links to these domains and their subdomains.
- **`tracking.json`:** query parameters the Link-Generator removes; a final `*` matches any ending.

## 2. Seeds and Link-Generator → Scheduler

```rust
fn add(&mut self, url: Url)
```

- **Link-Generator guarantees:** the URL is clean and not already pending. It is either a robots.txt address that must be requested, or a waiting page permitted by the current robots.txt (see `LINK_GENERATOR.md`). It belongs to one of this worker's domains.
- **Scheduler guarantees:** it calls `done(url)` when the request of a URL has ended, or when it is released without a request.
- **Seeds** are saved through `record` like any link, so they are cleaned and filtered, and reach the Scheduler in a batch.
- **Scheduler requires:** the above. It computes the score itself (see `SCORE.md`); the caller passes none.

## 3. Scheduler → request

```rust
enum Kind { Page, Robots }
fn client(parameters: &Parameters) -> reqwest::Result<Client>
async fn fetch(client: &Client, url: Url, kind: Kind, max_body_bytes: u64) -> Outcome
```

- **Scheduler guarantees:** at most this worker's share of `downloads` runs at once (`for_worker`, at least 1), and one request per domain. The domain is ready according to Last-Request. For `Kind::Page`, robots.txt of the subdomain has been fetched and the subdomain is not banned. For a new subdomain the Scheduler first requests robots.txt as a normal request; the page URL waits in the heap.
- **request requires:** an `http` or `https` URL, and a client built from the parameters (User-Agent, timeout, redirect limit).

## 4. request → Scheduler

```rust
enum Outcome {
    Ok(Content, Metadata),
    RequestFailure(Metadata, Reason),
    NetworkError(NetworkError),
}

struct Content {
    html: String, // holds plain text for robots.txt
}

struct Metadata {
    url: Url,
    final_url: Url,
    status: u16,
    content_type: Option<String>,
    bytes: u64,
    elapsed: Duration,
    fetched_at: SystemTime,
}

enum Reason { Status, WrongType, TooLarge }

struct NetworkError {
    url: Url,
    kind: NetworkKind,
}

enum NetworkKind { Timeout, Connect, Other }
```

**request guarantees:**

- `Ok`: the status is 2xx, the `Content-Type` is accepted for the `Kind`, the body is within `max_body_bytes`, and `html` is valid UTF-8 (invalid input bytes are replaced).
- `RequestFailure`: a response arrived but is not usable (non-2xx status, wrong `Content-Type`, body too large). No body is passed on.
- `NetworkError`: no complete response (DNS, connection, TLS, timeout and similar).
- Accepted types: `text/html` for a page, `text/plain` for robots.txt. A missing type counts as wrong.
- Redirects are not followed: the result is `RequestFailure` with `Reason::Status`, and `final_url` is the address the redirect points to. The Scheduler saves it as a link. Exception: robots.txt is followed on its own host, up to 5 times.
- The `Content-Type` is checked before the body is read, and reading stops at the limit.
- `bytes` counts the body bytes actually read, including for rejected responses **(proposed)**.

**Consumers require:** all three variants handled. Every variant ends the fetch, so the URL leaves the pending set. Downloaded bytes are added to the daily counter in the database.

## 5. Scheduler → `robots.rs`

```rust
fn from_outcome(outcome: Outcome, user_agent: &str) -> Robots
fn redirect_target(outcome: &Outcome) -> Option<Url>

enum Robots {
    Found {
        raw: String,
        delay: Option<Duration>,
        allow: Vec<String>,
        disallow: Vec<String>,
    },
    AllowAll,
    DisallowAll,
    Unavailable,
    Banned(String), // the reason
}
```

- **Scheduler guarantees:** the outcome comes from a `Kind::Robots` fetch.

| Outcome | `Robots` |
|---|---|
| `Ok` | `Found` |
| status 401, 403 | `DisallowAll` |
| status 404, 410 | `AllowAll` |
| other 4xx except 429 | `AllowAll` **(proposed)** |
| status 429 | `Unavailable` **(proposed)** |
| status 5xx, `NetworkError` | `Unavailable` |
| permanent redirect to another host (301, 308) | `Banned` |
| temporary redirect to another host (302, 303, 307) | `Unavailable` |
| 2xx with wrong or missing type, or oversized body (`RequestFailure`) | `Banned` |

- **`robots.rs` guarantees:** it always returns a value. `delay` is `Some` only for a valid, non-negative `Crawl-delay` that applies to our User-Agent.
- **Banned:** the Scheduler stores a `banned` boolean in the database, on the subdomain whose robots.txt it is **(proposed scope)**. A banned subdomain is never crawled and its robots.txt is not requested again.
- **Redirects:** the Scheduler calls `redirect_target` before `from_outcome` and saves the link it returns, the other site's home page, with `add_links`.
- **Consumers require:** `Found` does not by itself permit a URL. The rules go to the database and the Link-Generator applies them (section 6a).

## 6. Scheduler ↔ Domain (`domain.rs`, SQLite)

```rust
fn create(path: &str) -> Result<()>
fn open(path: &str) -> Result<Database>
fn get(&self, host: &str) -> Result<Option<Robots>>
fn insert(&mut self, host: &str, robots: &Robots, fetched_at: SystemTime) -> Result<()>
fn add_robots_failure(&mut self, host: &str, fetched_at: SystemTime, wait: Duration, max: u32) -> Result<()>
fn add_links(&mut self, links: &[Url]) -> Result<()>
fn add_page(&mut self, url: &Url, path: &str) -> Result<()>
fn add_failure(&mut self, url: &Url, result: &str, first: Duration, max: u32) -> Result<()>
fn longest_delay(&self, name: &str) -> Result<Option<Duration>>
fn hosts_needing_robots(&self, now, fresh_after, visit: FnMut(host, page) -> Result<bool>) -> Result<()>
fn domains_by_turn(&self, worker: usize, visit: FnMut(domain, vruntime) -> Result<bool>) -> Result<()>
fn hosts_with_pages(&self, domain: i64, now, fresh_after) -> Result<Vec<String>>
fn park(&mut self, domain: i64) -> Result<()>
fn charge(&mut self, url: &Url, delay: Duration, elapsed: Duration) -> Result<()>
fn raise_floor(&mut self, worker: usize, vruntime: f64) -> Result<()>
fn reset_turns(&mut self) -> Result<()>
fn waiting_pages(&self, host: &str, now, visit: FnMut(Url) -> bool) -> Result<()>
fn drop_pages(&mut self, urls: &[Url]) -> Result<()>
fn add_pending(&mut self, urls: &[Url]) -> Result<()>
fn remove_pending(&mut self, url: &Url) -> Result<()>
fn reset_pending(&mut self) -> Result<()>
fn reset_workers(&mut self, workers: usize) -> Result<()>
fn worker_finished(&mut self, id: usize) -> Result<()>
fn times_finished(&self) -> Result<i64>
fn worker_saw(&mut self, id: usize, seen: Option<i64>) -> Result<()>
fn crawl_is_over(&self) -> Result<bool>
fn add_files_bytes(&mut self, worker: usize, bytes: u64) -> Result<()>
fn files_bytes(&self) -> Result<u64>
```

`main` calls `create` once, before any worker starts. Then each worker opens its own `Database` on the same file.

**The caller must:**

- set `share` after `open`, or the default weights are used (`Scheduler::new` does it);
- call `charge` once for each page request that has ended, before `done`;
- store an `Unavailable` result with `add_robots_failure`, not with `insert`;
- call `insert` only for domains its worker owns. `add_links` accepts any domain;
- pass host names as `Url::host_str` returns them (lowercase);
- not fetch pages of a host whose value is `Unavailable`, `DisallowAll` or `Banned`.

**`domain.rs` guarantees:**

- `get` returns the last value passed to `insert`. `None` means robots.txt was never fetched.
- `insert` replaces the old value and its rules together. Nobody sees half of a change.
- `add_robots_failure` stores `Unavailable`, counts the failure and sets the next try to `fetched_at + wait`. From failure `max` in a row on there is no next try, and only expiry applies. `insert` clears the failures.
- `insert` saves the download time, and sets `banned` and `ban_reason` when the value is `Banned`.
- `add_links` keeps known links unchanged. A link without a host is dropped.
- `add_page` records a success and clears earlier failures. The caller must save the file first.
- `hosts_needing_robots`, `domains_by_turn`, `hosts_with_pages`, `park`, `raise_floor`, `waiting_pages`, `drop_pages`, `add_pending` and `remove_pending` serve the Link-Generator. A `visit` function returns false to stop reading.
- `reset_pending`, `reset_workers` and `reset_turns` are called by `main` once, in this order, when a crawl starts.
- `add_links` and `insert` put a parked domain back in line if its robots.txt is usable.
- `park` changes nothing if the domain has a page to download, even one just added by another worker.
- `synchronous` is `NORMAL`: a power cut may lose the last writes but never corrupts the database.
- `add_failure` counts the failure and sets the time of the next try: the wait starts at `first` and doubles each time. From failure `max` on there is no next try. 
- `longest_delay` is the longest `Crawl-delay` among the subdomains of a domain.
- Workers writing at the same moment wait for each other, up to 30 seconds. After that the call returns an error.

robots.txt is saved with the time of its download. The Link-Generator selects it again once it is older than `robots_max_age_ms`.

## 6b. Scheduler → Files (`files.rs`)

```rust
fn save(&self, url: &Url, content: &Content) -> io::Result<(PathBuf, u64)>
fn size(&self) -> io::Result<u64>
fn load(&self, path: &Path) -> io::Result<Content>
```

- **Name:** `files/<domain>/<hash of the full URL>.html`. The text is stored uncompressed.
- **`save` guarantees:** when it returns, the whole page is in its file and the path (without `files/`) is returned. Saving a URL again replaces its file. If the program crashes, the file is old or new, never half written. A power cut is not covered.
- **Size:** `save` also returns the bytes by which the folder grew, never negative. `size` measures the folder; `main` calls it once when a crawl starts. The sum is kept in the `workers` table, so all workers see it. The Scheduler starts no request once it reaches `max_files_bytes`; those in progress are still saved. Only the contents of the files are counted, not the database.
- **`load` guarantees:** the same text that was saved.
- **The caller must:** record the path with `add_page` only after `save` succeeds. An error, such as a full disk, stops the run.

## 6c. Scheduler → Parser → Domain (`parser.rs`)

```rust
fn parse(content: &Content, url: &Url) -> Links // Vec<Url>
```

- **The caller must:** pass the address the page was downloaded from. The Scheduler calls it inside `spawn_blocking`.
- **`parse` guarantees:** full addresses from `<a href>`, in page order, each once. `<base href>` is respected. Invalid addresses are skipped. Broken HTML is not an error.
- **`parse` does not filter:** the list may hold fragments, `mailto:` links and any site. That is the Link-Generator's work.
- **Scheduler guarantees:** it saves the file, then the links (`add_links`), then the page row (`add_page`). A page marked as done always has its links saved.

## 6a. Domain → Link-Generator: `Allow` and `Disallow`

Both lists are stored in the database under the domain, per subdomain **(proposed scope)**.

- **`robots.rs` guarantees:** the lists hold the values of the group that applies to our User-Agent, without empty values.
- **Link-Generator, `Allow`:** each entry is a link to follow. It is resolved against the subdomain and recorded.
- **Link-Generator, `Disallow`:** each entry is a string to match against links later. A matching link is not passed to the Scheduler.
- **Filtering lives in `link_generator.rs`.** Matching supports `*` and `$`; the longest matching rule wins and `Allow` wins a tie. An `Allow` entry containing `*` or `$` is not recorded as a link. Details are in `LINK_GENERATOR.md`.
- **Accepted gap:** URLs queued before their robots.txt was stored are not checked. Seeds are chosen by hand.

## 7. Scheduler ↔ Last-Request (`last_request.rs`)

```rust
struct LastRequest {
    at: Instant,
    delay: Duration,
}
HashMap<String /* registrable domain */, LastRequest>
```

- **Scheduler guarantees:** it updates the entry for every request, including robots.txt. `delay` is at least `default_delay_ms`, and any longer `Crawl-delay` is kept in full. The wait after `Unavailable` is not here: it is in the database (`robots_next_try_at`), and the URL leaves the Scheduler meanwhile.
- **Readers must:** test `at.elapsed() >= delay`. `at + delay` can overflow, because a site may ask for any delay.
- **Readers can rely on:** the domain is ready when `now >= at + delay`. No entry means ready.
- The delay starts when a request ends. It is the longest one the domain's subdomains ask for.

## 8. Database as the link between workers

| Data | Writer | Reader |
|---|---|---|
| Links to any domain | the worker that found them | the owner's Link-Generator |
| Stop condition, size of the files and floor (`workers` table) | all workers | all workers |

- **Writers guarantee:** a file is on disk before a row points to it.
- **Readers require:** only complete, committed rows.

## 9. Database tables

Defined in `src/tables.sql` and `src/workers.sql`, in standard SQL. `create` makes them if the database is new.

| Table | One row per | Columns |
|---|---|---|
| `domains` | site | `hash`, `name`, `pending`, `worker`, `vruntime`, `turn`, `last_visit`, and the totals `responses`, `errors`, `total_elapsed_ms`, `total_bytes` |
| `subdomains` | subdomain | `host`, `domain_hash`, `robots`, `raw`, `delay_ms`, `robots_fetched_at`, `banned`, `ban_reason`, `robots_tries`, `robots_next_try_at` |
| `rules` | `Allow` or `Disallow` entry | `host`, `allow`, `pattern` |
| `pages` | address | `url`, `host`, `result`, `path`, `failures`, `next_try_at`, `simhash` |

- A rule repeated in a robots.txt is stored once.
- `result` is written `"result"` in SQL, because it is a reserved word.
- `result` is `ok`, `request_failure`, `network_error` or `dropped` (refused by the filters).
- An empty `result` means the address was found but not downloaded yet. Adding such a row is how a link reaches another worker.
- `robots` is `found`, `allow_all`, `disallow_all`, `unavailable` or `banned`.
- `ban_reason` is `wrong type: <type or none>`, `too large` or `redirect: <target>`. It is empty for bans made before it existed.
- Times are milliseconds since 1970.
- `hash` and `simhash` are stored as signed integers. Read them back with `as u64`.
- The site totals and `simhash` have no writer yet.
- The writer of a page result must save the file first.

`Page` and `PageResult` in `pages.rs` describe one row of `pages`.

### How the workers stop together

A worker without work may still get links from the others, so it looks again every half second.

1. When it runs out of work, it raises its `finished` count.
2. It reads the sum of all `finished` counts, then looks for work.
3. If it finds nothing, it stores that sum in `seen`. If it finds work, it empties `seen`.
4. The crawl is over when every `seen` equals the current sum: nobody has worked since everybody looked.

A worker that fails stops the whole program.

## 10. Other structures

| Structure | File | Holds |
|---|---|---|
| `Score` | `scheduler.rs` | all the score terms; only the waiting time is used so far |
| `ScoredUrl` | `scheduler.rs` | a URL, its priority and its arrival number; the highest priority comes out first, then the oldest |
| `Scheduler` | `scheduler.rs` | parameters, database, the heap of `ScoredUrl`, Last-Request |
| `LinkGenerator` | `link_generator.rs` | `pending`: URLs queued or being fetched; blacklist, tracking parameters, robots.txt maximum age |
| `Links` | `links.rs` | the full addresses found in one page |
| `SynthData` | `synth_data.rs` | the SimHash of one page |

- **`ScoredUrl.key` must be a real number:** never NaN, or the order is meaningless.

## Not designed yet

- `content` → Analyzer.
- `synth. data` → Pages / P. tables.
- The table for the daily download counter and the stop signal.
