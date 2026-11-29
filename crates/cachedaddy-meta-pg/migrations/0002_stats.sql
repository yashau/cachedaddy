-- Schema version 2: the stats history (R38), hourly and daily buckets.
--
-- One row per bucket, cache and dimension: `kind` is `cache` (the whole cache, `name` empty),
-- `group` (a stats group) or `client` (a named client address prefix). `start` is the bucket's
-- start in seconds since the Unix epoch. Every replica adds its own flushes to the rows (`x = x +
-- excluded.x`), so they hold the sum; `storage_bytes` is a level, replaced by the latest flush
-- that has one.
create table stats_hourly (
    start bigint not null,
    cache text collate "C" not null,
    kind text collate "C" not null check (kind in ('cache', 'group', 'client')),
    name text collate "C" not null,
    requests bigint not null check (requests >= 0),
    hits bigint not null check (hits >= 0),
    misses bigint not null check (misses >= 0),
    revalidated bigint not null check (revalidated >= 0),
    stale bigint not null check (stale >= 0),
    coalesced bigint not null check (coalesced >= 0),
    negative bigint not null check (negative >= 0),
    errors bigint not null check (errors >= 0),
    bytes_served bigint not null check (bytes_served >= 0),
    upstream_bytes bigint not null check (upstream_bytes >= 0),
    upstream_errors bigint not null check (upstream_errors >= 0),
    evictions bigint not null check (evictions >= 0),
    storage_bytes bigint check (storage_bytes >= 0),
    primary key (start, cache, kind, name)
);

create table stats_daily (like stats_hourly including all);

update meta set value = 2 where name = 'schema';
