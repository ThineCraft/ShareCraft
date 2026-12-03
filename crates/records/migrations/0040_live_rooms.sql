-- Live rooms of read-and-write queued libraries (SharePoint, file share, GitHub; D178).

-- A file whose live room closed while Git held checkpoints its library's queue did not have (the
-- last stage failed): the write worker queues Git's current bytes once no room is open on it,
-- so a room's last edits are never kept in Git only.
create table live_unstaged (
  node_id uuid primary key references nodes(id) on delete cascade,
  since timestamptz not null
);

-- A queued change that is a live room's checkpoint: only such a change is held by its room's
-- cadence and names the room's editors as co-authors (D178). A later save of the file that is
-- not a room's (an upload, a restore) clears it.
alter table source_writes add column room boolean not null default false;
