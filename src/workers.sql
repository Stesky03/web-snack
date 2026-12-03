-- Standard SQL. Run at the start of every crawl.

-- One row per worker of the current crawl. "finished" counts the times it ran
-- out of work. "seen" is the sum of all "finished" when it last found nothing
-- to do, and is empty while it works. The crawl is over when every "seen" is
-- equal to that sum: nobody has worked since everybody looked.
-- "files_bytes" is the size of the files it saved; that of worker 0 includes
-- the files already there when the crawl started.
-- "floor" is the highest vruntime of the sites it has picked.
CREATE TABLE workers (
    id INTEGER NOT NULL PRIMARY KEY,
    finished BIGINT DEFAULT 0 NOT NULL,
    seen BIGINT,
    files_bytes BIGINT DEFAULT 0 NOT NULL,
    floor DOUBLE PRECISION DEFAULT 0 NOT NULL
);
