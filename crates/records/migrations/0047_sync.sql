-- The change list DriveCraft sync reads (design 5.3, D252 to D254). Every change to an item of a
-- document library gets a row; the newest row per node and library is all a reader needs, so
-- the sweeper may drop older ones. Rows for deleted items are kept 30 days; when the sweeper
-- drops one it raises the library's floor, and a bookmark below the floor must start again.
--
-- Readers order by the writing transaction (`xid`), not by `seq`: a sequence number is drawn
-- before its transaction commits, so a reader could pass a number whose row commits later. A
-- bookmark is instead a horizon, the oldest transaction still open (`pg_snapshot_xmin`): every
-- transaction below it has finished, so every row below it is visible and final. `seq` still
-- breaks ties between rows of one transaction, and is a folder's version. The newer of two rows of a
-- node is the one with the higher (xid, seq): access rows take no lock on the node, so their seq
-- may be out of step with their transaction's order.
create sequence node_change_seq;

create table node_changes (
  seq bigint primary key default nextval('node_change_seq'),
  library_id uuid not null,
  node_id uuid not null,
  what text not null check (
    what in ('created', 'renamed', 'moved', 'deleted', 'restored', 'revised', 'access')),
  at timestamptz not null default now(),
  xid xid8 not null default pg_current_xact_id()
);
create index node_changes_library on node_changes (library_id, xid, seq);
create index node_changes_node on node_changes (node_id, seq);

create table change_floors (
  library_id uuid primary key,
  floor bigint not null
);

-- The library of a node: the node itself if it is one, else its nearest ancestor that is.
-- Null for a site, and for anything not under a library. It follows parents through deleted
-- nodes too, so a node in the recycle bin is still in the library it was deleted from.
create function node_library(start uuid) returns uuid
language sql stable as $$
  with recursive up (id, parent_id, kind) as (
    select id, parent_id, kind from nodes where id = start
    union all
    select n.id, n.parent_id, n.kind from nodes n join up on n.id = up.parent_id
      where up.kind <> 'library'
  )
  select id from up where kind = 'library' limit 1
$$;

-- Writes the rows, one per (library, node) given. Takes no lock: readers order by transaction.
create function record_node_changes(libs uuid[], ids uuid[], whats text[]) returns void
language plpgsql as $$
begin
  if libs is null then
    return;
  end if;
  insert into node_changes (library_id, node_id, what)
    select t.library_id, t.node_id, t.what
    from unnest(libs, ids, whats) as t (library_id, node_id, what)
    order by t.node_id;
end
$$;

-- An access change on the scope nodes `scopes`, and on those only. A site is not in a library,
-- but what its people may do reaches every library of it, so for a site each of its libraries
-- (as the scope node of its own root) is recorded.
create function record_access_changes(scopes uuid[]) returns void
language plpgsql as $$
declare
  libs uuid[];
  ids uuid[];
  whats text[];
begin
  select array_agg(s.lib), array_agg(s.id), array_agg('access'::text) into libs, ids, whats
  from (select distinct n.id, node_library(n.id) as lib from nodes n
        where n.purged_at is null
          and ((n.id = any(scopes) and n.kind <> 'site')
               or (n.kind = 'library' and n.parent_id = any(scopes)))) s
  where s.lib is not null;
  perform record_node_changes(libs, ids, whats);
end
$$;

-- New nodes below a library (a library's own row is not an item of it).
create function nodes_changes_after_insert() returns trigger
language plpgsql as $$
declare
  libs uuid[];
  ids uuid[];
  whats text[];
begin
  select array_agg(s.lib), array_agg(s.id), array_agg('created'::text) into libs, ids, whats
  from (select n.id, node_library(n.id) as lib from new_rows n
        where n.kind not in ('site', 'library') and n.deleted_at is null) s
  where s.lib is not null;
  perform record_node_changes(libs, ids, whats);
  return null;
end
$$;

-- Deleted, restored, moved, renamed, or scope changed nodes below a library. A node that
-- changed library is recorded in both, with everything below it (the old library's readers
-- must drop it, the new one's must learn it); one row per node and library, the strongest
-- change winning: deleted or restored, then moved, then access, then renamed.
create function nodes_changes_after_update() returns trigger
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
    where n.kind not in ('site', 'library') and n.purged_at is null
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

create trigger nodes_changes_insert after insert on nodes
  referencing new table as new_rows
  for each statement execute function nodes_changes_after_insert();
create trigger nodes_changes_update after update on nodes
  referencing old table as old_rows new table as new_rows
  for each statement execute function nodes_changes_after_update();

-- A document's current revision changed. Row level, with a WHEN clause: documents are updated
-- often for other reasons (their name, on every projection), and only this change costs a call.
create function documents_changes_after_update() returns trigger
language plpgsql as $$
declare
  lib uuid;
begin
  lib := node_library(new.id);
  if lib is not null then
    perform record_node_changes(array[lib], array[new.id], array['revised']);
  end if;
  return null;
end
$$;

create trigger documents_changes_update after update on documents
  for each row when (old.revision is distinct from new.revision)
  execute function documents_changes_after_update();

-- Assignments are what a scope's access is made of; any change to them is an access change of
-- that scope node alone.
create function assignments_changes_after_insert() returns trigger
language plpgsql as $$
begin
  perform record_access_changes((select array_agg(distinct node_id) from new_rows));
  return null;
end
$$;

create function assignments_changes_after_delete() returns trigger
language plpgsql as $$
begin
  perform record_access_changes((select array_agg(distinct node_id) from old_rows));
  return null;
end
$$;

create trigger assignments_changes_insert after insert on assignments
  referencing new table as new_rows
  for each statement execute function assignments_changes_after_insert();
create trigger assignments_changes_delete after delete on assignments
  referencing old table as old_rows
  for each statement execute function assignments_changes_after_delete();
create trigger assignments_changes_update after update on assignments
  referencing new table as new_rows
  for each statement execute function assignments_changes_after_insert();

-- A person joining or leaving a group changes what they may see wherever the group holds an
-- assignment: an access change of each of those scope nodes (a site's libraries, for a site).
create function group_members_changes_after_insert() returns trigger
language plpgsql as $$
begin
  perform record_access_changes((
    select array_agg(distinct a.node_id) from assignments a
    where a.principal_kind = 'group'
      and a.principal_id in (select group_id from new_rows)));
  return null;
end
$$;

create function group_members_changes_after_delete() returns trigger
language plpgsql as $$
begin
  perform record_access_changes((
    select array_agg(distinct a.node_id) from assignments a
    where a.principal_kind = 'group'
      and a.principal_id in (select group_id from old_rows)));
  return null;
end
$$;

create trigger group_members_changes_insert after insert on group_members
  referencing new table as new_rows
  for each statement execute function group_members_changes_after_insert();
create trigger group_members_changes_delete after delete on group_members
  referencing old table as old_rows
  for each statement execute function group_members_changes_after_delete();
