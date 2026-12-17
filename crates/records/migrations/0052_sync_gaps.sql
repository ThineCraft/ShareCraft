-- 0052: two gaps the final review found in the change list's triggers.
--
-- 1. A node deleted and purged in one statement (the lists' tests and the tree upsert do this)
--    was left out of changed by its purged_at is null filter, so the delete recorded
--    nothing. A delete is now recorded whenever deleted_at goes from null to set, purged or not.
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
    union all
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

-- 2. A source item inserted for a node (a connected library's file is new there, or its source
--    path changed: the old row is deleted and a new one inserted) is a change of the file. The
--    update trigger of 0050 never sees it.
create function source_items_changes_after_insert() returns trigger
language plpgsql as $$
declare
  libs uuid[];
  ids uuid[];
  whats text[];
begin
  select array_agg(s.lib), array_agg(s.node_id), array_agg('revised'::text)
    into libs, ids, whats
  from (select i.node_id, node_library(i.node_id) as lib from new_rows i
        where i.node_id is not null) s
  where s.lib is not null;
  perform record_node_changes(libs, ids, whats);
  return null;
end
$$;

create trigger source_items_changes_insert after insert on source_items
  referencing new table as new_rows
  for each statement execute function source_items_changes_after_insert();