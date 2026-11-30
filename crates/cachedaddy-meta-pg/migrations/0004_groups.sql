-- Schema version 4: each entry's stats group (R38), and the counts the stats API reads per group
-- and per cache: a group's bytes (each blob its entries refer to once, as a cache's size) and its
-- entries, a cache's entries.
alter table entries add column grp text collate "C";

-- How many of a group's entries refer to a blob: a group's size counts each blob once.
create table group_blobs (
    cache text collate "C" not null,
    grp text collate "C" not null,
    digest bytea not null,
    count bigint not null check (count > 0),
    primary key (cache, grp, digest)
);

-- A group's bytes and entries, in shards like cache_sizes (an entry counts in its blob's shard),
-- so the layers of one image or the files of one package, committed at once, rarely wait on one
-- row; read as their sums.
create table group_sizes (
    cache text collate "C" not null,
    grp text collate "C" not null,
    shard smallint not null check (shard between 0 and 15),
    size bigint not null check (size >= 0),
    objects bigint not null check (objects >= 0),
    primary key (cache, grp, shard)
);

-- A cache's entries, beside its bytes.
alter table cache_sizes add column objects bigint not null default 0 check (objects >= 0);
-- The entries stored before this version, counted (they have no group).
insert into cache_sizes (cache, shard, size, objects)
select cache, get_byte(digest, 0) % 16, 0, count(*) from entries group by 1, 2
on conflict (cache, shard) do update set objects = excluded.objects;

update meta set value = 4 where name = 'schema';
