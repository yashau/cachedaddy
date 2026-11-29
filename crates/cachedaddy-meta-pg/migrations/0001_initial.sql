-- The metadata store's schema, version 1. Every table lives in the store's schema (the session's
-- search_path); the migrations table sqlx keeps is beside them.
--
-- Times are nanoseconds since the Unix epoch (bigint: the years 1970 to 2262). Digests are the
-- 32 bytes of a SHA-256. Text keys use the "C" collation, so every order (the LRU listings'
-- ties, the dump's entries) is by bytes, as redb's is.
--
-- The sizes are kept in shards of 16, chosen by a digest's first byte, so concurrent commits of
-- different blobs, from any replica, rarely wait on the same counter row: a counter is summed when
-- it is read.

-- The schema version this store was last migrated to. A build refuses a store of a newer one.
create table meta (
    name text collate "C" primary key,
    value bigint not null
);
insert into meta (name, value) values ('schema', 1);

-- A cache's key to the blob holding its bytes.
create table entries (
    cache text collate "C" not null,
    key text collate "C" not null,
    digest bytea not null check (length(digest) = 32),
    size bigint not null check (size >= 0),
    fetched_at bigint not null,
    last_used bigint not null,
    etag text,
    last_modified text,
    -- The header fields replayed to clients, in order: names and values, pairwise.
    header_names text[] not null,
    header_values text[] not null,
    primary key (cache, key),
    check (cardinality(header_names) = cardinality(header_values))
);
-- Each cache's least recently used first (entries_by_last_used).
create index entries_by_last_used on entries (cache, last_used, key);
-- Who refers to a blob, to evict it with every entry referring to it.
create index entries_by_digest on entries (digest);

-- Every blob with a record: referenced, or orphaned and not yet forgotten.
create table blobs (
    digest bytea primary key check (length(digest) = 32),
    size bigint not null check (size >= 0),
    -- How many entries, of any cache, refer to it.
    refs bigint not null check (refs >= 0),
    -- The latest last-used time of any entry that referred to it.
    last_used bigint not null,
    -- When its last reference went; set exactly while it has none.
    orphaned_at bigint,
    check ((refs = 0) = (orphaned_at is not null))
);
-- Referenced blobs, least recently used first (blobs_by_last_used).
create index blobs_by_last_used on blobs (last_used, digest) where refs > 0;
-- Orphans, oldest first (orphans).
create index orphans on blobs (orphaned_at, digest) where orphaned_at is not null;

-- How many of a cache's entries refer to a blob: a cache's size counts each blob once.
create table cache_blobs (
    cache text collate "C" not null,
    digest bytea not null,
    count bigint not null check (count > 0),
    primary key (cache, digest)
);

-- The bytes of the distinct blobs each cache refers to, in shards; cache_size sums them.
create table cache_sizes (
    cache text collate "C" not null,
    shard smallint not null check (shard between 0 and 15),
    size bigint not null check (size >= 0),
    primary key (cache, shard)
);

-- The bytes of every blob with a record, and of the orphaned ones, in shards.
create table sizes (
    shard smallint primary key check (shard between 0 and 15),
    total bigint not null check (total >= 0),
    orphaned bigint not null check (orphaned >= 0 and orphaned <= total)
);
insert into sizes (shard, total, orphaned) select shard, 0, 0 from generate_series(0, 15) as shard;

-- The coordinator's leases (cachedaddy-coord-pg): one row per key being fetched by some replica.
create table leases (
    cache text collate "C" not null,
    key text collate "C" not null,
    -- The part of an object fetched in parts, or -1 for the whole entry.
    part bigint not null check (part >= -1),
    -- The fencing token: from lease_tokens, so larger for every grant than for any before it.
    token bigint not null,
    -- What other replicas are told holds it: the owner's internal address, or its name.
    owner text not null,
    -- The holding process, unique per start.
    holder text not null,
    -- On the database's clock, the one clock every replica's lease is judged by.
    expires_at timestamptz not null,
    primary key (cache, key, part)
);
create sequence lease_tokens as bigint;
