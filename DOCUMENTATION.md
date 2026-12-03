# web-snack: how the crawler works

web-snack is a web crawler written in Rust. It starts from a few web addresses, downloads those pages, finds the links inside them, and repeats. The result is a folder of HTML pages and a database that describes them.

**The main rules:**

- It downloads **HTML pages only**, up to 2 MB each.
- It obeys **robots.txt**, the file where a site says what crawlers may do.
- It **never makes two requests to the same site at once**, and it waits between requests.
- **Sites take turns**, so a huge site cannot push out the others.
- It **stops when the pages folder reaches 100 GB**, or when there is nothing left to do.

The numbers in this document are the current settings. All settings are listed in [section 9](#9-settings).

## Contents

1. [Words used](#1-words-used)
2. [The whole picture](#2-the-whole-picture)
3. [The life of one page](#3-the-life-of-one-page)
4. [The components](#4-the-components)
5. [How sites take turns](#5-how-sites-take-turns)
6. [What gets saved](#6-what-gets-saved)
7. [Many workers at once](#7-many-workers-at-once)
8. [When something goes wrong](#8-when-something-goes-wrong)
9. [Settings](#9-settings)
10. [What is missing](#10-what-is-missing)
11. [Where the code is](#11-where-the-code-is)

---

## 1. Words used

Each word has only one meaning in this document.

| Word | Meaning |
|---|---|
| **URL** | A web address, such as `https://blog.example.com/a`. |
| **Host** | The name in a URL: `blog.example.com`. |
| **Site** | The name someone registered, with all its hosts: `example.com`. The code calls it a *domain*. |
| **robots.txt** | A text file on each host with rules for crawlers. |
| **Worker** | One thread of the program. Each has its own sites. |
| **Queue** | The URLs a worker has chosen but not finished, including those downloading now. |
| **Waiting page** | A page that can be chosen: never tried, or failed and due for another try. |
| **Seed** | A starting URL, written by hand. |

---

## 2. The whole picture

Rounded boxes do work. Square boxes are data. Cylinders are kept on disk.

```mermaid
flowchart LR
    seeds["Seed URLs"] --> LG
    json["Settings"] --> S
    json --> LG
    LG(["Link-Generator"]) -->|"URLs to download"| S(["Scheduler"])
    S <--> LR["Last-Request"]
    S -->|"one URL"| R(["Request"])
    R --> C["Content"]
    R --> M["Metadata"]
    C -->|"if it is robots.txt"| RB(["Robots reader"])
    C -->|"if it is a page"| P(["Parser"])
    C -->|"if it is a page"| F[("Files")]
    RB -->|"rules"| DB[("Database")]
    P -->|"links"| LG
    F -->|"file path"| DB
    LG <-->|"save and choose links"| DB
```

**In one sentence:** the Link-Generator chooses URLs, the Scheduler downloads them at the right time, and the links found go back to the Link-Generator.

Each worker has its own copy of every rounded box. Only the files and the database are shared.

Metadata is used to decide what happened. It is not saved.

---

## 3. The life of one page

This is a page that downloads without problems, on a host seen for the first time.

```mermaid
sequenceDiagram
    participant LG as Link-Generator
    participant DB as Database
    participant S as Scheduler
    participant R as Request
    participant W as Website
    participant F as Files
    participant P as Parser

    Note over LG,DB: The link is found
    LG->>DB: save the link
    Note over LG,W: robots.txt comes first
    LG->>S: robots.txt URL
    S->>R: fetch robots.txt
    R->>W: HTTP request
    W-->>R: rules
    R-->>S: content
    S->>DB: save the rules
    Note over LG,W: Then the page, when it is the site's turn
    LG->>DB: which site is next?
    DB-->>LG: this site, this page
    LG->>S: page URL
    S->>R: fetch page
    R->>W: HTTP request
    W-->>R: HTML
    R-->>S: content
    S->>F: 1. save the HTML
    S->>P: 2. find the links
    P-->>S: links
    S->>LG: links
    LG->>DB: 3. save the links
    S->>DB: 4. mark the page as ok
    S->>DB: 5. add the cost to the site
```

**The order of steps 1 to 4 matters.** The page is marked `ok` only after its file and links are safe. After a program crash, the database never points to a missing file.

### The states of a page

```mermaid
stateDiagram-v2
    [*] --> Found: a link to it is saved
    Found --> Queued: it is the site's turn
    Found --> Dropped: robots.txt forbids it
    Queued --> Ok: downloaded
    Queued --> Failed: did not work
    Failed --> Queued: another try is due
    Failed --> GivenUp: no more tries
    Ok --> [*]
    Dropped --> [*]
    GivenUp --> [*]
```

"Queued" exists only in memory. If the program stops, queued pages are chosen again at the next start.

---

## 4. The components

### 4.1 Start-up (`main.rs`)

**Job:** prepare everything and start the workers.

**Steps, in order:**

1. Read the settings and the seeds. A mistake in either stops the program.
2. Create the database, or add missing columns to an old one.
3. Set the "pending" counts to zero, because nothing is queued yet.
4. Divide the sites among the workers.
5. Work out the turn of every site.
6. Measure the pages folder.
7. Save the seeds as links.
8. Start one worker for each CPU thread, and wait for all of them.

### 4.2 Link-Generator (`link_generator.rs`)

**Job:** decide which links are saved, and which URLs are downloaded next. All link filtering happens here.

#### Saving links: `record`

Every link passes through here: seeds, links in pages, redirect targets and `Allow` entries from robots.txt.

| Step | What happens |
|---|---|
| 1 | Links that are not `http` or `https`, or have no host, are thrown away. |
| 2 | The part after `#` is removed. |
| 3 | Tracking parameters such as `utm_source` are removed. The list is in `tracking.json`. |
| 4 | Links to a `robots.txt` file are thrown away. It is requested separately. |
| 5 | Links to sites in `blacklist.json` are thrown away. |
| 6 | The link is saved. If it is already known, nothing changes. |

Example: `HTTP://A.com:80/x?utm_source=b&id=3#top` becomes `http://a.com/x?id=3`.

#### Choosing URLs: `next_batch`

The Scheduler calls this all the time to refill its queue.

```mermaid
flowchart TD
    A{"Room in the queue?"} -->|no| Z["Return nothing"]
    A -->|yes| B["Take robots.txt URLs for hosts that need one"]
    B --> C["Use at most half of the queue for them"]
    C --> D{"Room left?"}
    D -->|no| H["Return the URLs"]
    D -->|yes| E["Look at the site with the lowest turn"]
    E -->|"all sites seen"| H
    E --> G{"Does it have an allowed page?"}
    G -->|yes| I["Take one page"]
    G -->|no| J["Note it as empty"]
    I --> D
    J --> D
```

- **robots.txt URLs** are taken in the order hosts were found. A host needs one if it has waiting pages and its robots.txt is missing, due for another try, or older than 24 hours.
- **Pages** are taken by turn (see [section 5](#5-how-sites-take-turns)). Each site can have only **one page** in the queue.
- **Inside a site**, hosts with a retry that is due come first. Then comes the host with the oldest page.
- **A page forbidden by robots.txt** is marked `dropped` and never looked at again.
- **An empty site** leaves the line until it has something to download.

**Output:** a list of URLs.

**Saved:** dropped pages, pending counts, empty sites and the worker's floor.

#### The robots.txt rules

| Rule text | Meaning |
|---|---|
| `/private` | Every path that starts with `/private`. |
| `*` | Any characters, or none. |
| `$` at the end | The path must end here. |

If several rules match, **the longest rule wins**. If an `Allow` and a `Disallow` are equally long, `Allow` wins. If no rule matches, the page is allowed.

Example with `Disallow: /search` and `Allow: /search/about`:

| Path | Allowed? | Why |
|---|---|---|
| `/news` | yes | no rule matches |
| `/search?q=x` | no | `/search` matches |
| `/search/about` | yes | the `Allow` rule is longer |

A plain `Allow` path is also saved as a new link. One with `*` or `$` is only a rule.

#### Finishing: `done`

`done` removes a URL from the queue. Its place is free at once.

### 4.3 Scheduler (`scheduler.rs`)

**Job:** start each download at the right time, then make sure the result is saved.

**It keeps in memory:**

| Data | What it is for |
|---|---|
| Heap | The queued URLs not being downloaded, in order of score. |
| Busy sites | Sites with a download in progress. |
| Last-Request | When each site may be contacted again. |

**The score:** today only waiting time counts, so the URL that entered the queue first comes out first. The other score parts exist in the code but are not used.

**The main loop:**

```mermaid
flowchart TD
    A{"Pages folder full?"} -->|yes| B["Finish current downloads and stop"]
    A -->|no| C["Ask the Link-Generator for URLs"]
    C --> D{"Anything queued or downloading?"}
    D -->|no| E{"Are all workers out of work?"}
    E -->|yes| F["Stop"]
    E -->|no| G["Wait half a second"]
    G --> A
    D -->|yes| H["Start downloads whose site is ready"]
    H --> I["Wait until a download ends, a site is ready, or half a second passes"]
    I --> J["If a download ended, save its result"]
    J --> A
```

When every download place is taken, it waits only for a download to end.

**Before a download starts,** the Scheduler checks the host's robots.txt:

| Saved robots.txt | What it does |
|---|---|
| Missing | Downloads robots.txt first. The page goes back to the heap. |
| Unavailable | Releases the page from the queue. It stays saved. |
| Forbids everything, or host banned | Does not download the page. |
| Anything else | Downloads the page. |

**After a page download ends:**

| Result | What it does |
|---|---|
| Success | Saves the file, then the links, then marks the page `ok`. |
| Redirect (301, 302, 303, 307, 308) | Saves the target as a new link. The old page is a failure with no retry. |
| Status 429 or 5xx | Saves the failure and plans a retry. |
| Any other bad response | Saves the failure, no retry. |
| Network error | Saves the failure and plans a retry. |

In every case, the cost is added to the site.

### 4.4 Last-Request (`last_request.rs`)

**Job:** remember when each site may be contacted again.

It is a table in memory, from site name to:

```rust
struct LastRequest {
    at: Instant,      // when the last request ended
    delay: Duration,  // how long to wait after it
}
```

- A site is **ready** when `now >= at + delay`. A site not in the table is ready.
- The delay is **1 second, or longer if the site asks for it** with `Crawl-delay`. If its hosts ask for different delays, the longest is used.
- robots.txt requests count too.

### 4.5 Request (`request.rs`)

**Job:** make one HTTP request and report what happened. It does not save anything.

**Input:** a URL, its kind (`Page` or `Robots`) and the size limit.

**The checks, in order:**

1. Did the server answer? The whole request may take at most 10 seconds.
2. Is the status 2xx (success)?
3. Is the type right? Pages must be `text/html`, robots.txt must be `text/plain`.
4. Is the stated size within 2 MB?
5. While reading, is the real size still within 2 MB?

The first check that fails ends the request. The body is not read before checks 2 to 4 pass.

**Redirects are not followed.** The Scheduler saves the target as a link instead. The exception is robots.txt: it is followed up to 5 times on the same host.

**Output:** always one of three results.

```mermaid
classDiagram
    class Outcome {
        <<enumeration>>
        Ok
        RequestFailure
        NetworkError
    }
    class Content {
        html: String
    }
    class Metadata {
        url: Url
        final_url: Url
        status: u16
        content_type: Option String
        bytes: u64
        elapsed: Duration
        fetched_at: SystemTime
    }
    class Reason {
        <<enumeration>>
        Status
        WrongType
        TooLarge
    }
    class NetworkError {
        url: Url
        kind: NetworkKind
    }
    class NetworkKind {
        <<enumeration>>
        Timeout
        Connect
        Other
    }
    Outcome --> Content : Ok
    Outcome --> Metadata : Ok and RequestFailure
    Outcome --> Reason : RequestFailure
    Outcome --> NetworkError : NetworkError
    NetworkError --> NetworkKind
```

| Result | Meaning |
|---|---|
| `Ok` | The whole body arrived and can be used. |
| `RequestFailure` | The server answered, but the answer cannot be used. |
| `NetworkError` | No complete answer arrived. |

For a redirect, `final_url` is the address it points to.

### 4.6 Robots reader (`robots.rs`)

**Job:** turn the result of a robots.txt request into a clear meaning.

| What happened | Meaning | Effect |
|---|---|---|
| 2xx with a valid text file | `Found` | Follow its rules. |
| 401, 403 | `DisallowAll` | Download nothing from this host. |
| 404, 410, other 4xx except 429 | `AllowAll` | Download anything. |
| 429, 5xx, network error | `Unavailable` | Leave the queue, ask again after 10 minutes. After 3 failures in a row, ask again after 24 hours. |
| Temporary redirect to another host | `Unavailable` | As above, and save that host's home page as a link. |
| Permanent redirect to another host | `Banned` | Never crawl this host, and save the other's home page as a link. |
| 2xx with the wrong type, or too large | `Banned` | Never crawl this host. |

Any other status gives `Unavailable`. All of this applies to one host, not to the whole site.

**Reading a valid file:**

- Rules addressed to `web-snack` are used. If there are none, the rules for `*` (everyone) are used.
- `Allow`, `Disallow` and `Crawl-delay` are read. Other lines are ignored.
- If `Crawl-delay` is repeated, the longest is used.

**Output for `Found`:** the full text, the delay (if any), the `Allow` list and the `Disallow` list.

### 4.7 Parser (`parser.rs`)

**Job:** find the links in a page.

1. Read the HTML. Broken HTML is accepted.
2. If the page has a `<base href>`, use it as the starting point for short links.
3. Take the `href` of every `<a>`.
4. Turn each into a full URL. Skip those that are not valid.

**Output:** a list of URLs in page order, each once. It does no filtering: that is the Link-Generator's job.

### 4.8 Files (`files.rs`)

**Job:** keep the downloaded pages on disk, as plain HTML.

**The path is:** `files/<site>/<16-character code made from the URL>.html`

- **`save`** first writes a `.tmp` file, then renames it. A program crash leaves the old page or the new one, never half a page. It returns the path and how many bytes the folder grew.
- **`load`** reads a page back.
- **`size`** measures the whole folder. It runs once, at start-up.

### 4.9 Database (`domain.rs`)

**Job:** store everything except the HTML, and connect the workers.

It is one SQLite file, `crawl.db`. Only one worker can write at a time. The others wait, up to 30 seconds. What it stores is in [section 6](#6-what-gets-saved).

---

## 5. How sites take turns

The method is based on **CFS**, the way Linux shared a processor between programs for many years. Each site has a counter, `vruntime`: **the time it has used, in milliseconds.** The site with the lowest counter goes first.

### The cost of a visit

```
cost      = share.delay × delay + share.response × response time
vruntime  = vruntime + cost
turn      = vruntime + share.wait × time of last visit
```

- Failed page requests cost too. robots.txt requests are free.
- The delay is counted for at most one day.
- `share.wait` is now 0, so **`turn` is the same as `vruntime`**.

**Example**, with both weights at 1:

| Site | Delay | Response | Cost of a visit |
|---|---|---|---|
| A | 1 s | 0.5 s | 1,500 |
| B | 10 s | 0.5 s | 10,500 |

A gets about **7 visits for each visit of B**, when places are scarce.

### New sites: a limited head start

A new site must not wait behind everyone, but must not win forever either.

Each worker keeps a **floor**: the highest `vruntime` it has ever picked. When a site joins the line:

```
vruntime = the larger of:  its own vruntime
                           floor − 10,000
```

With visits that cost 1,500, a new site gets about **7 visits** before it is level with the floor.

### Joining and leaving the line

```mermaid
stateDiagram-v2
    [*] --> OutOfLine: site found
    OutOfLine --> InLine: usable robots.txt saved, or new link saved
    InLine --> Queued: lowest turn
    Queued --> InLine: page finished, cost added
    InLine --> OutOfLine: nothing to download
```

- A new link puts a site in line only if that host's robots.txt is already usable.
- "Nothing to download" means now **or later**. A site with a retry planned stays in line.
- A site that comes back follows the same rule as a new site, so it has not saved up time while away.
- At start-up, a site joins the line only if it has something to download.

---

## 6. What gets saved

### On disk

| Path | Content | Deleted at start-up? |
|---|---|---|
| `files/` | The HTML pages. | no |
| `crawl.db` | The database. | no, except the `workers` table |

### In the database

```mermaid
erDiagram
    DOMAINS ||--o{ SUBDOMAINS : "has hosts"
    SUBDOMAINS ||--o{ RULES : "has rules"
    SUBDOMAINS ||--o{ PAGES : "has pages"
    WORKERS ||--o{ DOMAINS : "owns"
    DOMAINS {
        bigint hash PK
        string name
        int pending
        int worker
        double vruntime
        double turn
        bigint last_visit
    }
    SUBDOMAINS {
        string host PK
        bigint domain_hash
        string robots
        text raw
        bigint delay_ms
        bigint robots_fetched_at
        boolean banned
        string ban_reason
        int robots_tries
        bigint robots_next_try_at
    }
    RULES {
        string host PK
        boolean allow PK
        string pattern PK
    }
    PAGES {
        string url PK
        string host
        string result
        string path
        int failures
        bigint next_try_at
        bigint simhash
    }
    WORKERS {
        int id PK
        bigint finished
        bigint seen
        bigint files_bytes
        double floor
    }
```

The lines show how rows belong together. SQLite does not enforce them.

**`domains`: one row per site**

| Column | Meaning |
|---|---|
| `hash` | A number made from the name. It identifies the site. |
| `name` | For example `example.com`. |
| `pending` | Pages of this site in the queue. |
| `worker` | The worker that owns the site. |
| `vruntime` | Time used, in milliseconds. |
| `turn` | Place in the line, lowest first. Empty: not in line. |
| `last_visit` | Time of the last page request. Before the first one, the time the site was found. |

It also has `responses`, `errors`, `total_elapsed_ms` and `total_bytes`. Nothing fills them yet.

**`subdomains`: one row per host**

| Column | Meaning |
|---|---|
| `host` | For example `blog.example.com`. |
| `domain_hash` | The site it belongs to. |
| `robots` | `found`, `allow_all`, `disallow_all`, `unavailable` or `banned`. Empty: never asked. |
| `raw` | The robots.txt text. |
| `delay_ms` | The delay it asks for. |
| `robots_fetched_at` | When it was downloaded. |
| `banned`, `ban_reason` | Whether the host is banned, and why. |
| `robots_tries` | Failures in a row. |
| `robots_next_try_at` | When to ask again. Empty: no short retry planned. |

**`rules`: one row per robots.txt rule.** `allow` is true for `Allow` and false for `Disallow`. `pattern` is the rule text.

**`pages`: one row per URL**

| Column | Meaning |
|---|---|
| `url`, `host` | The address and its host. |
| `result` | `ok`, `request_failure`, `network_error` or `dropped`. Empty: not tried yet. |
| `path` | Where the file is, inside `files/`. |
| `failures` | Failed tries in a row. |
| `next_try_at` | When to try again. Empty: no retry planned. |
| `simhash` | For the Analyzer. Empty for now. |

**`workers`: one row per worker**, made again at each start

| Column | Meaning |
|---|---|
| `finished` | How many times it ran out of work. |
| `seen` | Used to stop together (see [section 7](#7-many-workers-at-once)). |
| `files_bytes` | Bytes it saved. Worker 0 also counts the files already there. |
| `floor` | See section 5. At a new start, every worker gets the lowest old floor. |

Times are milliseconds since 1970.

---

## 7. Many workers at once

### No shared memory

There is one worker per CPU thread. Workers share **nothing but the files and the database**: they have no common variables and send each other no messages.

Each site belongs to exactly one worker:

```
owner = hash(site name) mod number of workers
```

So two workers can never contact the same site. A link to another worker's site is simply saved, and its owner finds it in the database.

```mermaid
flowchart LR
    W0(["Worker 0"]) <--> DB[("Database")]
    W1(["Worker 1"]) <--> DB
    W2(["Worker 2"]) <--> DB
    W0 --> F[("Files")]
    W1 --> F
    W2 --> F
```

The 64 downloads are divided between the workers. With 12 workers, each gets 5 or 6. Each worker's queue holds 10 times its downloads, so about 640 URLs in total.

### Stopping together

A worker without work cannot simply quit: another worker may still find links for it.

1. When a worker runs out of work, it adds 1 to its `finished` number.
2. It reads the **sum** of all `finished` numbers, and then looks for work.
3. If it finds none, it writes that sum in `seen`. If it finds some, it empties `seen`.
4. **When every `seen` equals the current sum, all workers stop.** Nobody has worked since everybody last looked.

### Stopping because the folder is full

All workers add up `files_bytes`. At 100 GB they start no new downloads, finish the current ones and stop. The folder can therefore end slightly over the limit. The database is not counted.

---

## 8. When something goes wrong

| Problem | What happens |
|---|---|
| Network error, status 429 or 5xx | Retry after 10, 20, 40 and 80 minutes. The fifth failure is final. |
| Any other bad response | No retry. |
| robots.txt unavailable | It leaves the queue and is asked again after 10 minutes. After 3 failures in a row, it is asked again after 24 hours. A restart does not change this. |
| A retry of a page or robots.txt is not due when the crawl ends | It waits for the next start. |
| The program crashes | Saved data stays. Unfinished pages are chosen again. |
| The power goes off | The database may lose its last writes but is not damaged. The newest page files may be incomplete. |
| Disk full, or a database error | The whole program stops with an error. |
| A worker fails | The whole program stops, because the others would wait for it forever. |

---

## 9. Settings

All in `parameters.json`. A missing or unknown setting stops the program at start-up.

| Setting | Now | Meaning |
|---|---|---|
| `user_agent` | `web-snack/0.1` | The name shown to websites. |
| `downloads` | 64 | Downloads at once, all workers together. |
| `max_pending_per_domain` | 10 | Most **robots.txt** URLs of one site in the queue. |
| `default_delay_ms` | 1,000 | Shortest wait between two requests to a site. |
| `unavailable_delay_ms` | 600,000 | Wait before asking again for a failed robots.txt. |
| `robots_max_age_ms` | 86,400,000 | Age at which robots.txt is downloaded again (24 hours). |
| `max_robots_tries` | 3 | Failures in a row before the wait becomes 24 hours. |
| `timeout_ms` | 10,000 | Longest time for one request. |
| `max_body_bytes` | 2,000,000 | Largest page. |
| `max_files_bytes` | 100,000,000,000 | Size of the pages folder that stops the crawl. |
| `retry_delay_ms` | 600,000 | Wait after the first failure. Doubles each time. |
| `max_failures` | 5 | Failures before a page is given up. |
| `share.delay` | 1 | Weight of the delay in a visit's cost. |
| `share.response` | 1 | Weight of the response time in a visit's cost. |
| `share.wait` | 0 | Weight of the last visit time. Keep it small, or it overpowers the cost. |
| `share.new_bonus_ms` | 10,000 | Head start of a new site. |
| `weights.aging` | 1 | Weight of waiting time in the Scheduler's score. |
| other `weights` | 0 | Not used yet. |

Other files:

| File | Content |
|---|---|
| `seeds.txt` | Starting URLs, one per line. Lines starting with `#` are comments. |
| `blacklist.json` | Sites never to crawl, with all their hosts. |
| `tracking.json` | Query parameters to remove. `utm_*` means everything starting with `utm_`. |

---

## 10. What is missing

**Not written yet:**

- **The Analyzer**, which should detect near-identical pages and measure quality.
- **Trap protection:** nothing limits how many pages one site can have, or how deep they go.
- **Most of the Scheduler's score**, and the site totals in `domains`.

**Known limits:**

- Pages not written in UTF-8 are saved with some characters replaced.
- Pages are not compressed.
- robots.txt is requested in the order hosts were found, not by turn. Sites that ask for a very long delay keep their places in the queue while they wait.
- Choosing a page reads all the hosts of its site, which is slow for a site with very many hosts.
- Pages already in the queue are not checked again against new robots.txt rules.
- Pages of a host that forbids everything stay in the database as waiting.

---

## 11. Where the code is

| File in `src/` | Content |
|---|---|
| `main.rs` | Start-up |
| `parameters.rs` | Settings |
| `seed_urls.rs` | Seeds |
| `link_generator.rs` | Link-Generator |
| `scheduler.rs` | Scheduler and score |
| `last_request.rs` | Last-Request |
| `request.rs` | Request |
| `robots.rs` | Robots reader |
| `parser.rs`, `links.rs` | Parser and its output |
| `files.rs` | Files |
| `domain.rs`, `tables.sql`, `workers.sql` | Database and its tables |
| `content.rs`, `metadata.rs` | Output of Request |
| `pages.rs`, `synth_data.rs` | Prepared for the Analyzer, not used yet |

Run the crawler with `cargo run --release` and the tests with `cargo test`.

More detail: [INTERFACES.md](INTERFACES.md), [LINK_GENERATOR.md](LINK_GENERATOR.md) and [SCORE.md](SCORE.md).
