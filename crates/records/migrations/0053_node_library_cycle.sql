-- 0053: two walks of the parent chain ended for ever when the data held a cycle (a test makes
-- one on purpose, and a damaged database could hold one): node_library and the sub walk of
-- the nodes update trigger both used union all. union drops a row the walk has already met,
-- so a cycle ends the walk and finds no library.
create or replace function node_library(start uuid) returns uuid
language sql stable as $$
  with recursive up (id, parent_id, kind) as (
    select id, parent_id, kind from nodes where id = start
    union
    select n.id, n.parent_id, n.kind from nodes n join up on n.id = up.parent_id
      where up.kind <> 'library'
  )
  select id from up where kind = 'library' limit 1
$$;

create or replace function nodes_changes_after_update() returns trigger
language plpgsql as $$
declare
  libs uuid[];
  ids uuid[];
  whats text[];
begin
  with recursive changed as (
    select n.id,
           node_library(n.id) as new_lib,
           node_library(o.parent_id) as old_lib,
           (o.parent_id is distinct from n.parent_id and n.deleted_at is null) as moved_up,
           case when o.deleted_at is null and n.deleted_at is not null then 'deleted'
                when o.deleted_at is not null and n.deleted_at is null then 'restored'
                when o.parent_id is distinct from n.parent_id then 'moved'
                when o.unique_scope is distinct from n.unique_scope then 'access'
                when o.name is distinct from n.name then 'renamed'
           end as what
    from new_rows n join old_rows o on o.id = n.id
    where n.kind not in ('site', 'library')
      and (n.purged_at is null or (o.deleted_at is null and n.deleted_at is not null))
  ),
  roots as (
    select id, new_lib, old_lib from changed
    where moved_up and old_lib is distinct from new_lib
  ),
  -- The live nodes below a node that changed library. Deleted ones are left out: they are not
  -- carried to the new library; if one is restored later it is recorded there, as restored.
  sub as (
    select r.id as root, n.id, r.new_lib, r.old_lib
    from roots r join nodes n on n.parent_id = r.id
    where n.deleted_at is null and n.purged_at is null
    union
    select s.root, n.id, s.new_lib, s.old_lib
    from sub s join nodes n on n.parent_id = s.id
    where n.deleted_at is null and n.purged_at is null
  ),
  emit as (
    select new_lib as lib, id, what,
           case what when 'deleted' then 1 when 'restored' then 1 when 'moved' then 2
                     when 'access' then 3 else 4 end as prio
    from changed where what is not null and new_lib is not null
    union all
    select old_lib, id, 'moved', 2 from roots where old_lib is not null
    union all
    select new_lib, id, 'moved', 2 from sub where new_lib is not null
    union all
    select old_lib, id, 'moved', 2 from sub where old_lib is not null
  ),
  one as (
    select distinct on (lib, id) lib, id, what from emit order by lib, id, prio
  )
  select array_agg(lib), array_agg(id), array_agg(what) into libs, ids, whats from one;
  perform record_node_changes(libs, ids, whats);
  return null;
end
$$;
