-- A file of a connected library (a share, a bucket, SharePoint, or a read-and-write GitHub
-- library) has no revision of its own in `documents`: what it holds is its source item, and
-- what a read answers while a write is queued is that write. A change to either is a change of
-- the file for the change list (D258 to D260), recorded as `revised`: a new source version, the
-- content checksum learned by a first read, the source turning unavailable or available, and a
-- write queued, replaced or finished.
create function source_items_changes_after_update() returns trigger
language plpgsql as $$
declare
  lib uuid;
begin
  lib := node_library(new.node_id);
  if lib is not null then
    perform record_node_changes(array[lib], array[new.node_id], array['revised']);
  end if;
  return null;
end
$$;

create trigger source_items_changes_update after update on source_items
  for each row when (old.revision is distinct from new.revision
                     or old.content_sha256 is distinct from new.content_sha256
                     or old.unavailable is distinct from new.unavailable
                     or old.size is distinct from new.size)
  execute function source_items_changes_after_update();

create function source_writes_changes_after() returns trigger
language plpgsql as $$
declare
  node uuid;
  lib uuid;
begin
  if tg_op = 'DELETE' then
    node := old.node_id;
  else
    node := new.node_id;
  end if;
  lib := node_library(node);
  if lib is not null then
    perform record_node_changes(array[lib], array[node], array['revised']);
  end if;
  return null;
end
$$;

create trigger source_writes_changes_insert after insert on source_writes
  for each row execute function source_writes_changes_after();
create trigger source_writes_changes_update after update on source_writes
  for each row when (old.revision is distinct from new.revision)
  execute function source_writes_changes_after();
create trigger source_writes_changes_delete after delete on source_writes
  for each row execute function source_writes_changes_after();
