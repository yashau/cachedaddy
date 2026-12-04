-- Schema version 5: the request budgets the replicas count together (docs/design.md, *Request
-- budgets*). A budget's requests per slot, a slot being a 32nd of its window numbered from the
-- Unix epoch by the server's clock; the slots older than a window are deleted as it is taken.
-- Nothing here outlives a window, so the dump leaves it out.
create table budget_slots (
    budget text collate "C" not null,
    slot bigint not null,
    count bigint not null check (count >= 0),
    primary key (budget, slot)
);

-- Takes up to p_want requests of the budget p_budget: at most p_limit in any span of 32 slots of
-- p_slot_ms each, counted as the core counts a budget of its own (a slot leaves the count once it
-- is wholly older than the window). Under an advisory lock on the budget, held to the end of the
-- caller's transaction, so replicas taking at once count one after another; it takes no other
-- lock. Returns the requests granted (counted in the current slot), those left in the window, how
-- long the current slot lasts, and, when none is granted, how long until one may be.
create function budget_take(
    p_budget text,
    p_limit bigint,
    p_slot_ms bigint,
    p_want bigint,
    out granted bigint,
    out remaining bigint,
    out slot_left_ms bigint,
    out retry_ms bigint
) language plpgsql volatile as $$
declare
    now_ms bigint;
    cur bigint;
    total bigint;
    oldest bigint;
begin
    perform pg_advisory_xact_lock(hashtextextended(current_schema() || '/budget/' || p_budget, 0));
    now_ms := floor(extract(epoch from clock_timestamp()) * 1000)::bigint;
    cur := now_ms / p_slot_ms;
    delete from budget_slots where budget = p_budget and slot < cur - 32;
    select coalesce(sum(count), 0), min(slot) into total, oldest
        from budget_slots where budget = p_budget and count > 0;
    granted := greatest(least(p_want, p_limit - total), 0);
    if granted > 0 then
        insert into budget_slots (budget, slot, count) values (p_budget, cur, granted)
            on conflict (budget, slot) do update set count = budget_slots.count + excluded.count;
    end if;
    remaining := greatest(p_limit - total - granted, 0);
    slot_left_ms := (cur + 1) * p_slot_ms - now_ms;
    retry_ms := case
        when granted > 0 then 0
        else greatest((coalesce(oldest, cur) + 33) * p_slot_ms - now_ms, 1)
    end;
end;
$$;

update meta set value = 5 where name = 'schema';
