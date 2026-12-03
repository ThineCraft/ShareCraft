-- Live rooms of read-and-write queued libraries (SharePoint, file share, GitHub; D178).

-- A file whose live room closed while Git held checkpoints its library's queue did not have (the
-- last stage failed): the write worker queues Git's current bytes once no room is open on it,
-- so a room's last edits are never kept in Git only.
create table live_unstaged (
  node_id uuid primary key references nodes(id) on delete cascade,
  since timestamptz not null
);
