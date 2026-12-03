# Web crawler: design decisions

## Goal and constraints

- Rust web crawler built in one week. The dataset it produces is the product.
- Disk 900 GB. HTML text only: check `Content-Type` before reading the body. Cap body size.
- No daily download budget for now; the limit is disk space: the crawl stops when the files folder reaches `max_files_bytes`. (Earlier plan: phone tethering, 300 GB a month, about 10 GB a day.)
- Crates: `tokio`, `reqwest` (no hand-written HTTP), `scraper`, `url`, `serde` and `serde_json` for config, `rusqlite` for the database, `psl` for the Public Suffix List.
- Shared-nothing workers: the database is the only point of connection between threads. No shared memory, locks or channels between them.

## Architecture (from my diagram, `webcrawlerarchitecture.jpg`)

Components (ovals): Scheduler (score-based), Parser, Analyzer, Link-Generator, plus the `.json` parameters loader.
Data structures (green): `HashMap` Last-Request, `links[]`, `synth. data`, Files, Pages / P. tables.
Other data: seed URLs, request, robots.txt, content, metadata, Domain store.

Flow:
1. Seed URLs and `.json` parameters feed the **Scheduler**.
2. **Link-Generator** sends URLs to the **Scheduler**, which scores them and keeps them in its `BinaryHeap`.
3. The Scheduler picks the best URL whose host is ready according to **Last-Request**, updates Last-Request and issues a **request**. robots.txt is fetched and checked first, and cached in the **Domain** store.
4. A request yields **content** and **metadata**.
5. Content is written to **Files** (plain `.html`, no compression for now). **Parser** extracts `links[]`. **Analyzer** produces `synth. data` (SimHash, quality features).
6. Metadata goes to Domain. Parser and Analyzer output goes to Pages / P. tables, with Files holding the paths.
7. Link-Generator reads from persistence, canonicalises and filters links, and sends them to the Scheduler.

Code layout: every block of the diagram has its own file, plus `main.rs`. No other files.

## Documentation

Write everything in English. `INTERFACES.md` documents each structure passed between components, what the producer guarantees and what the consumer requires. Keep it in step with the code.

## Decisions already made

- **Scheduler:** score-based, one `BinaryHeap` of URLs per shard. The Scheduler computes the scores itself, as specified in `SCORE.md`. An `aging` parameter from the `.json` multiplies each URL's waiting time to prevent starvation. A URL whose host is not ready goes back into the heap. Sleep until the earliest ready time instead of busy-looping. There is no Wait Queue or Priority Queue. Up to `downloads` (64) requests at once, one per domain; the queue holds 10 times as many URLs. At most one page per domain is pending (queued or being downloaded): the count is in the `pending` column of the domain table, raised by the Link-Generator when it takes a page, lowered when a request ends, and reset to zero when a crawl starts. At most 10 robots.txt per domain are pending, counted in memory. The Link-Generator chooses the domains in the way of CFS: lowest time used first, with weights in `share` in the `.json`, documented in `LINK_GENERATOR.md`.
- **Last-Request:** `HashMap` from registrable domain to the time of the last request and its delay, shared by all subdomains. A host is ready when `now >= last + delay`. The delay is the `.json` default as a minimum; any longer `Crawl-delay` is respected. If robots.txt is unavailable, its URL leaves the Scheduler at once; the number of tries and the time of the next one are kept in the database, and the Link-Generator selects it again only when it is due (fixed delay from the `.json`). After 3 failures in a row it is asked again only when it expires (`robots_max_age_ms`). robots.txt itself is per subdomain.
- **Request:** input is a URL and a kind (page or robots.txt). `fetch` returns one enum: `Ok(Content, Metadata)` for 2xx, `RequestFailure(Metadata, Reason)` for other responses, including a wrong `Content-Type` or an oversized body, and `NetworkError` with the URL and the error type. Content is a decoded `String`. Metadata holds url, final URL, status, content type, bytes, elapsed time and fetch time.
- **robots.txt:** for a new site the Scheduler requests robots.txt as a normal request, before the site's pages. The Scheduler coordinates: it checks Domain, calls request, passes the outcome to `robots.rs` and stores the resulting `Robots` value (raw text, delay, meaning of the status) in Domain.
- **Seen-set:** the database of Pages holds the metadata of successful requests and acts as the seen-set for finished URLs. Link-Generator owns an internal `pending` set for URLs that are queued or in flight. Remove a URL from pending when its fetch ends (success or failure). Failed pages are retried with exponential delay (10, 20, 40, 80 minutes, then given up), only for network errors, 429 and 5xx. Put a cache or Bloom filter in front of database lookups.
- **Canonicalisation:** start with the `url` crate's `Url::parse` plus fragment removal, tracking-parameter stripping and non-HTTP scheme filtering, at the start of link generation. Hard per-host caps, depth limits and trap defences are deferred (Day 4). Keep a clean seam in Link-Generator so they can be added later without schema or queue changes.
- **Parsing:** use `scraper` inside `spawn_blocking`. Select `a[href]`, resolve with `Url::join` (respect `<base href>`). Store the raw HTML so it can be re-parsed later.
- **Write order:** write the file to disk before the Pages or index row, so a crash never leaves a row pointing at nothing.
- **Concurrency:** data parallelism. N worker threads, each with a `current_thread` tokio runtime and its own copy of every component and data structure (Scheduler, request, Parser, Analyzer, Link-Generator, Last-Request). Only the database is outside the workers. Worker `i` handles only the domains where `hash(domain) % N == i`; its Link-Generator takes only those from the database. No shared locks between workers. N is the number of CPU threads (`available_parallelism`). The `downloads` setting is shared between the workers. The crawl ends when no worker has anything left to do, decided through the `workers` table. Links to another worker's domain are written to the database, where the owner's Link-Generator reads them; there are no channels between workers. The database is the only point of connection between threads, so global state such as the daily download counter and the stop condition also goes through it.
- **Persistence:** SQLite, opened by all workers (it allows one writer at a time). A domain is the registrable domain (Public Suffix List) and is identified by the hash of its name only, computed with `DefaultHasher::new()` (it only needs to be consistent within a run; not `RandomState`, which differs between instances). Each domain record holds its subdomains, each with its robots.txt, and all the site's URLs. Metadata is about the site; each URL keeps little data: the outcome and the file path.
- **Fetcher details:** one `reqwest::Client` per worker, explicit timeouts, limited redirect policy, custom User-Agent read from the `.json` parameters, `Content-Type` check, streamed body with a byte cap. robots.txt status handling: 200 parse, 401/403 disallow all, 404/410 allow all (cache it), 5xx or timeout means temporary back-off. robots.txt is saved in the domain's table with its download time; the Link-Generator selects it again once expired. The Link-Generator handles `Allow` and `Disallow`: both are recorded in the database under the domain; `Allow` entries are links to follow, `Disallow` entries are strings matched against links later. Matching supports `*` and `$` (longest rule wins, `Allow` wins a tie). This filter stays in the Link-Generator, documented in `LINK_GENERATOR.md`; URLs queued before robots.txt was stored (hand-picked seeds) are not rechecked. A 200 robots.txt with problems (wrong or missing `Content-Type`, oversized body) sets a `banned` boolean in the database and the site is not crawled. Redirects are not followed but saved as links, so they take the normal flow. The exception is robots.txt, followed on its own host. A robots.txt redirect to another host saves that host's home page as a new link; a permanent one (301, 308) also bans the old address, a temporary one means try again later.

## Build order

1. Request and robots.txt fetcher (starting point).
2. Parser and link normalisation, Link-Generator with the pending set.
3. Files and the index or database.
4. Score-based Scheduler with Last-Request.
5. Analyzer and SimHash.
6. Sharding, link graph and trap defences, PageRank, visualiser.

## Open questions

- Cross-shard fingerprint sharing: per-shard dedup only, a periodic merge, or route by hash prefix.
- Blog and news quality features.
- Runtime seed interface (a watched file or a local endpoint).
