-- Schema version 6: more stats counts (the docs, *Stats history*) and the `type` dimension.
--
-- `upstream_requests` (HTTP requests sent upstream), `upstream_not_found` (404 and 410 answers),
-- `saves` and `saved_bytes` (Actions cache saves committed, and their bytes), `refetched` (misses
-- that replaced a stale copy); rows written before have none of them, so they start at zero.
-- `kind` takes `type` too: a row per type of request a protocol names (an OCI manifest or blob).
alter table stats_hourly
    add column upstream_requests bigint not null default 0 check (upstream_requests >= 0),
    add column upstream_not_found bigint not null default 0 check (upstream_not_found >= 0),
    add column saves bigint not null default 0 check (saves >= 0),
    add column saved_bytes bigint not null default 0 check (saved_bytes >= 0),
    add column refetched bigint not null default 0 check (refetched >= 0);
alter table stats_daily
    add column upstream_requests bigint not null default 0 check (upstream_requests >= 0),
    add column upstream_not_found bigint not null default 0 check (upstream_not_found >= 0),
    add column saves bigint not null default 0 check (saves >= 0),
    add column saved_bytes bigint not null default 0 check (saved_bytes >= 0),
    add column refetched bigint not null default 0 check (refetched >= 0);

-- The check on `kind` was named by PostgreSQL (and `stats_daily`'s copied by `like`), so it is
-- found by what it checks rather than by name.
do $$
declare
    c record;
begin
    for c in
        select conrelid::regclass as tbl, conname from pg_constraint
        where conrelid in ('stats_hourly'::regclass, 'stats_daily'::regclass)
            and contype = 'c' and pg_get_constraintdef(oid) like '%kind%'
    loop
        execute format('alter table %s drop constraint %I', c.tbl, c.conname);
    end loop;
end;
$$;
alter table stats_hourly add constraint stats_hourly_kind
    check (kind in ('cache', 'group', 'client', 'type'));
alter table stats_daily add constraint stats_daily_kind
    check (kind in ('cache', 'group', 'client', 'type'));

update meta set value = 6 where name = 'schema';
