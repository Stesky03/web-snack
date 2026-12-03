# Link-Generator

File: `src/link_generator.rs`. One instance per worker thread.

## Status

Implemented and unit-tested: cleaning, taking turns, saving, filtering, batches, `Allow` entries, retries, robots.txt expiry and the blacklist.

## Role

All link filtering lives here. The Link-Generator cleans every link before it is saved, and decides which saved URLs reach the Scheduler.

```
Parser, redirects, Allow, seeds ──record──> database ──next_batch──> Scheduler
                                                                       │
                                                    done(url) <────────┘
```

Worker `i` of `N` takes only from domains where `hash(domain) % N == i`. `record` saves links to any domain.

The Scheduler owns it and calls it on the same thread, passing its database.

## Interface

```rust
fn new(blacklist: Vec<String>, tracking: Vec<String>, parameters: &Parameters, worker: usize, workers: usize) -> LinkGenerator
fn record(&self, database: &mut Database, links: &[Url]) -> rusqlite::Result<()>
fn next_batch(&mut self, database: &mut Database) -> rusqlite::Result<Vec<Url>>
fn done(&mut self, database: &mut Database, url: &Url) -> rusqlite::Result<()>

fn clean(link: &Url, tracking: &[String]) -> Option<Url>
fn allow_links(robots_url: &Url, robots: &Robots) -> Vec<Url>
```

## `record`: saving links

Every link takes this way: links found in pages, redirect targets, `Allow` entries and seeds.

1. **Clean** it (below).
2. **Drop** it if its path is `/robots.txt`, or if its host is blacklisted (`blacklist.json`, subdomains included).
3. **Save** it. A link already known is left as it is.

### Cleaning

- Only `http` and `https` links with a host are kept.
- The fragment (`#...`) is removed.
- Tracking parameters are removed. They are listed in `tracking.json`; a final `*` matches any ending, as in `utm_*`. Names are case-sensitive.
- The other parameters stay in their order, exactly as written. An empty query is removed.
- `Url` itself lowercases the scheme and host and removes a default port.

## `next_batch`: choosing URLs

The Scheduler calls it at each step of its loop. It fills the queue and takes no more.

| Limit | Setting | Value |
|---|---|---|
| URLs queued or being downloaded, all workers | `downloads` × 10 | 640 |
| pages of one domain, subdomains included | fixed | 1 |
| robots.txt addresses of one domain | `max_pending_per_domain` | 10 |
| robots.txt addresses, all workers | half of the queue | 320 |

A saved page is **waiting** if it was never downloaded, or if it failed and its retry time has passed.

1. **robots.txt first.** In the order the subdomains were found, for each one with waiting pages whose robots.txt is missing, due for another try or expired, its robots.txt address is taken. Banned subdomains are skipped.
2. **Then pages**, one from each domain with no page pending, lowest turn first (see "Taking turns"). Only subdomains whose robots.txt is current and permits crawling count. Inside a domain, subdomains with due retries come first, then the one with the oldest page.
3. **Filter** each page: blacklist, then `Allow` / `Disallow`. A refused page is marked `dropped` and never read again.
4. **Count** what was taken.

Pages of a new site therefore stay in the database until its robots.txt has been read.

### The pending count

`pending` in the `domains` table counts the pages taken and not yet done. robots.txt addresses are counted in memory only.

- `next_batch` takes a page only from a domain whose count is 0. It then adds what it took.
- `done(url)` subtracts one. The Scheduler calls it when the request has ended and its result is saved.
- `main` resets every count to zero when a crawl starts.

`pending` holds the same URLs in memory, so that none is taken twice.

## Taking turns

Sites share the queue in the way Linux CFS shares a processor. Each domain has a `vruntime`: the time it has used, in milliseconds.

```
when a page request ends, in success or failure:
    vruntime = vruntime + share.delay * delay + share.response * elapsed
    last_visit = now

turn = vruntime + share.wait * last_visit
```

- The domain with the lowest `turn` is served first. Slow sites and sites with a long delay get fewer visits.
- The delay counts for at most one day. robots.txt requests cost nothing.
- **Floor:** the highest `vruntime` a worker has picked. It never goes down and is kept for the next crawl (the lowest of all workers).
- **New site:** it enters the line when its robots.txt is usable, with `vruntime = max(vruntime, floor - share.new_bonus_ms)`. It is ahead of the others, but only for a limited time.
- **Parked site:** a domain with no page to download, now or at a later retry, has an empty `turn` and leaves the line. A new link or a new robots.txt puts it back, by the same rule as a new site, so it has not saved up time.
- **`share.wait`:** 0 means that only the time used counts. Keep it small: a worker's `vruntime` values grow far more slowly than the clock, so a weight of 1 is almost plain round-robin.
- `reset_turns` computes every `turn` again when a crawl starts, because the weights may have changed.

Each domain row holds its worker, so a worker reads only its own domains through the index `domains_by_turn`.

## `Allow` entries are new links

After each robots.txt download, the Scheduler passes the result of `allow_links` to `record`. An entry is a link only if it is a path starting with one `/`, without `*` or `$`. The others still count as rules in matching.

## `Allow` / `Disallow` matching

### Interface

```rust
pub fn is_allowed(path: &str, allow: &[String], disallow: &[String]) -> bool
```

**The caller must pass:**

- `path`: the URL path, followed by `?` and the query if there is one. It starts with `/`. No scheme, host or fragment.
- `allow`, `disallow`: the entries of the robots.txt group that applies to our User-Agent, for the same subdomain as the URL. `robots.rs` selects the group.

**The function guarantees:**

- It has no side effects and does no I/O.
- Empty entries are ignored, so an empty `Disallow:` blocks nothing.

### Pattern syntax

| Syntax | Meaning |
|---|---|
| plain text | must match from the start of the path; case-sensitive |
| `*` | any run of characters, including none, and including `/` and `?` |
| `$` as last character | the path must end here |
| `$` elsewhere | an ordinary character |

Without `$`, a rule is a prefix: anything may follow.

### Precedence

1. Collect the `Allow` and `Disallow` entries that match.
2. The longest entry wins, measured in bytes of the entry as written, `*` and `$` included.
3. On a tie, `Allow` wins.
4. If nothing matches, the path is allowed.

The order of lines in robots.txt does not matter.

### How `matches` works

The rule is split at each `*` into literal pieces.

1. The first piece must be a prefix of the path.
2. Each following piece is searched in what remains, and the first occurrence is taken. Taking the earliest one leaves the most text for later pieces, so no backtracking is needed.
3. With `$`, the last piece must instead be a suffix of what remains. With `$` and no `*`, nothing may remain.

Example: `/*.pdf$` against `/a.pdf/b.pdf`. The pieces are `/` and `.pdf`. `/` is a prefix, leaving `a.pdf/b.pdf`. The last piece is anchored and is a suffix of it: match.

### Examples

Rules: `Allow: /search/about`, `Disallow: /search`, `Disallow: /*?sort=`, `Disallow: /*.pdf$`.

| Path | Allowed | Deciding rule |
|---|---|---|
| `/articles/1` | yes | none matches |
| `/search?q=x` | no | `/search` |
| `/search/about` | yes | `/search/about` is longer than `/search` |
| `/searching` | no | `/search` is a prefix |
| `/list?sort=up` | no | `/*?sort=` |
| `/list?page=2` | yes | none matches |
| `/a/b.pdf` | no | `/*.pdf$` |
| `/a/b.pdf?x=1` | yes | `$` requires the path to end at `.pdf` |

### Tests

`cargo test` runs the tests at the bottom of `src/link_generator.rs`: prefixes, `*`, `$`, precedence, blocking everything and empty entries.

## Failed robots.txt

A robots.txt that is unavailable leaves the Scheduler at once, so it holds no place in the queue. The database keeps the number of failures in a row and the time of the next try, `unavailable_delay_ms` (10 minutes) later. `next_batch` takes it only when that time has passed. After `max_robots_tries` failures in a row there is no next try: it is asked again only when it expires (24 hours). One usable answer clears the count. A restart changes none of this.

A page already queued when its robots.txt fails is released too. It stays saved and waits for a usable robots.txt.

A crawl does not wait for tries that are not due: they are left for the next run, as with pages.

## robots.txt expiry

A stored robots.txt expires after `robots_max_age_ms` (24 hours). It is requested again only if its subdomain has waiting pages. Until the new copy arrives, those pages are not sent. Banned subdomains are never requested again.

## Known limitations, accepted

- URLs already in the Scheduler are not checked again when new rules arrive.
- Percent-encoding is not normalised beyond what `Url::parse` does. A rule that encodes a character differently from the URL does not match it.
- Pages of a subdomain that forbids all crawling stay in the database as waiting.
- Sites with a very long delay keep their places in the queue meanwhile.
- robots.txt is requested in the order the subdomains were found, not by turn.
- Each visit of a domain reads all its subdomains: slow for a domain with a very large number of them.
- A domain's page waits its time in the queue; its turn is fixed when it enters.
- Sites counted before the turns existed start at 0, like new ones.
- A retry that is not due when the run ends waits for the next run.

## Open

- Trap defences: depth limits and caps on the pages of a site.
