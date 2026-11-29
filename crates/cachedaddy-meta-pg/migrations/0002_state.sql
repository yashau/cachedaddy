-- State documents the core keeps beside the cache, apart from entries and blobs: so far the ACME
-- accounts and certificates (keys `acme/...`), which every replica shares.
create table state (
    key text collate "C" primary key,
    value bytea not null
);
