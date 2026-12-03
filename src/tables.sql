-- Standard SQL. Run once, when the database is new.
-- SQLite does not enforce the VARCHAR lengths.
-- Times are milliseconds; dates are milliseconds since 1970.

-- One row per site.
-- "pending" counts the pages taken by the Link-Generator and not yet done.
-- "worker" is the owner. "vruntime" is the time used, see LINK_GENERATOR.md.
-- "turn" orders the sites, lowest first; it is empty while a site has no page
-- to download. "last_visit" is the time it was found until the first visit.
CREATE TABLE domains (
    hash BIGINT NOT NULL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    responses BIGINT DEFAULT 0 NOT NULL,
    errors BIGINT DEFAULT 0 NOT NULL,
    total_elapsed_ms BIGINT DEFAULT 0 NOT NULL,
    total_bytes BIGINT DEFAULT 0 NOT NULL,
    pending INTEGER DEFAULT 0 NOT NULL,
    worker INTEGER DEFAULT 0 NOT NULL,
    vruntime DOUBLE PRECISION DEFAULT 0 NOT NULL,
    turn DOUBLE PRECISION,
    last_visit BIGINT DEFAULT 0 NOT NULL
);

-- One row per subdomain. "robots" is empty until robots.txt is fetched.
-- "robots_tries" counts its failures in a row. "robots_next_try_at" is set only
-- while it is unavailable and is to be tried again.
CREATE TABLE subdomains (
    host VARCHAR(255) NOT NULL PRIMARY KEY,
    domain_hash BIGINT NOT NULL,
    robots VARCHAR(16),
    raw CLOB,
    delay_ms BIGINT,
    robots_fetched_at BIGINT,
    banned BOOLEAN DEFAULT FALSE NOT NULL,
    ban_reason VARCHAR(1024),
    robots_tries INTEGER DEFAULT 0 NOT NULL,
    robots_next_try_at BIGINT
);

-- One row per Allow (true) or Disallow (false) entry.
CREATE TABLE rules (
    host VARCHAR(255) NOT NULL,
    allow BOOLEAN NOT NULL,
    pattern VARCHAR(2048) NOT NULL,
    PRIMARY KEY (host, allow, pattern)
);

-- One row per address. "result" is empty until it is downloaded.
-- "next_try_at" is empty when a failed page must not be tried again.
-- It is quoted because RESULT is a reserved word.
CREATE TABLE pages (
    url VARCHAR(2048) NOT NULL PRIMARY KEY,
    host VARCHAR(255) NOT NULL,
    "result" VARCHAR(16),
    path VARCHAR(1024),
    failures INTEGER DEFAULT 0 NOT NULL,
    next_try_at BIGINT,
    simhash BIGINT
);
