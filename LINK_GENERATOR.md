# Link-Generator

File: `src/link_generator.rs`. One instance per worker thread.

## Status

| Part | State |
|---|---|
| `Allow` / `Disallow` matching | implemented and unit-tested |
| Blacklist check | implemented and unit-tested |
| Everything else in this document | designed, not implemented |

Nothing calls the matching functions yet, so the compiler reports them as unused.

## Role

The Link-Generator decides which URLs reach the Scheduler. All link filtering lives here.

```
database ──> Link-Generator ──add(url)──> Scheduler
   ^                                          │
   └── links, robots.txt, outcomes <── request / Parser
```

It works only on the domains its worker owns: `hash(domain) % N == i`, where "domain" is the registrable domain. Links found by any worker reach it through the database, which is the only connection between threads.

## Inputs, all read from the database

- Links found in pages.
- `Allow` and `Disallow` entries of each subdomain's robots.txt.
- The download time of each stored robots.txt.
- The `banned` flag of each subdomain.
- URLs already finished.

## Output

`add(url)` on its worker's Scheduler. A URL that is sent:

- is parsed and uses `http` or `https`;
- has no fragment and no tracking parameters;
- belongs to a domain of this worker, on a subdomain that is not banned;
- passes the `Allow` / `Disallow` rules, if they were stored when it was filtered;
- is not already pending or finished.

The Link-Generator computes no score; the Scheduler does.

## Pipeline for a link

1. **Canonicalise:** `Url::parse`, remove the fragment, strip tracking parameters, drop non-HTTP schemes.
2. **Check the subdomain:** drop the link if it is banned or if `is_blacklisted` is true (`blacklist.json`, subdomains included).
3. **Apply the robots.txt rules:** drop the link if `is_allowed` returns `false`.
4. **Deduplicate:** drop it if it is finished or in the `pending` set.
5. **Send:** add it to `pending` and call `add(url)`.

A URL leaves `pending` when its fetch ends, whether it succeeded or failed.

## `Allow` entries are new links

Each `Allow` entry is registered like a newly found link: resolved against its subdomain, recorded in the database, then run through the pipeline above.

An entry containing `*` or `$` is a pattern with no single URL, so it is not registered. It still counts as a rule in matching.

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

## robots.txt expiry

robots.txt is saved in the domain's table with its download time. The Link-Generator reads that time and selects robots.txt again once it has expired.

## Known limitations, accepted

- URLs queued before their robots.txt was stored are not checked. This concerns hand-picked seeds.
- Percent-encoding is not normalised beyond what `Url::parse` does. A rule that encodes a character differently from the URL does not match it.

## Open

- The age at which robots.txt expires (proposed: 24 hours).
- How a re-selected robots.txt passes the "already finished" check.
- The list of tracking parameters.
- How Link-Generator reads the database: how often and how many links at a time.
- Sending failed pages again once `next_try_at` has passed. The Scheduler already records that time.
