-- SharePoint editing: a library of SharePoint Online may be read and write. A change made in
-- ShareCraft waits in one ordered queue (content saves in source_writes, structure changes in
-- sharepoint_ops) until it is sent; a library that cannot be written to right now is "away";
-- the bytes of a read-and-write library are kept, with the versions ShareCraft has seen.

-- SharePoint libraries may be read and write.
alter table library_sources drop constraint library_sources_kind_mode_check;
alter table library_sources add constraint library_sources_kind_mode_check
  check (kind in ('share', 's3', 'sharepoint') or mode = 'read_only');
alter table library_sources drop constraint library_sources_write_state_check;
alter table library_sources add constraint library_sources_write_state_check
  check (write_state in ('ok', 'blocked', 'away'));
alter table library_sources
  add column away_since timestamptz,
  add column away_reason text check (away_reason in ('unreachable', 'throttled', 'sign_in',
    'forbidden', 'check_out', 'approval', 'minor_versions', 'required_columns')),
  add column away_checked_at timestamptz;

-- One order for a SharePoint library's content and structure changes.
create sequence sharepoint_queue_seq;
alter table source_writes add column seq bigint unique,                    -- null for S3
  add column waiting text check (char_length(waiting) <= 300);
alter table source_writes drop constraint source_writes_state_check;
alter table source_writes add constraint source_writes_state_check
  check (state in ('scanning', 'ready', 'failed', 'waiting'));

create table sharepoint_ops (
  seq bigint primary key default nextval('sharepoint_queue_seq'),
  library_id uuid not null references library_sources(library_id),       -- no cascade: disconnect refused
  node_id uuid not null references nodes(id),
  kind text not null check (kind in ('folder', 'rename', 'delete')),
  name text check (char_length(name) between 1 and 400),
  parent_id uuid references nodes(id),
  old_name text check (char_length(old_name) between 1 and 400),
  old_parent_id uuid references nodes(id),
  base_tag text,
  by_user uuid not null references users(id),
  state text not null default 'ready' check (state in ('ready', 'waiting', 'failed')),
  error text check (char_length(error) <= 300),
  attempts integer not null default 0 check (attempts >= 0),
  next_try_at timestamptz,
  made_at timestamptz not null
);
create index sharepoint_ops_library on sharepoint_ops (library_id, seq);
create index sharepoint_ops_node on sharepoint_ops (node_id);

create table sharepoint_versions (
  id uuid primary key,
  library_id uuid not null references library_sources(library_id) on delete cascade,
  node_id uuid not null references nodes(id),
  revision text not null unique check (revision ~ '^[0-9a-f]{40}$'),
  graph_version text check (char_length(graph_version) <= 100),
  label text check (char_length(label) <= 40),
  size bigint not null check (size >= 0),
  modified_ns bigint,
  modified_by text check (char_length(modified_by) <= 256),
  by_user uuid references users(id),
  sha256 text references blobs(sha256) on delete set null,                -- null: not held here
  reason text not null check (reason in ('listed', 'opened', 'covered', 'sent', 'replaced', 'binned')),
  covered boolean not null default false,
  recorded_at timestamptz not null,
  unique (node_id, graph_version)
);
create index sharepoint_versions_node on sharepoint_versions (node_id);
create index sharepoint_versions_sha256 on sharepoint_versions (sha256);

-- Bytes a read-and-write SharePoint library keeps: never evicted, not counted against the cache.
create view sharepoint_kept (sha256) as
  select v.sha256 from sharepoint_versions v
    join library_sources s on s.library_id = v.library_id
   where v.sha256 is not null and s.kind = 'sharepoint' and s.mode = 'read_write'
  union
  select i.content_sha256 from source_items i
    join library_sources s on s.library_id = i.library_id
   where i.content_sha256 is not null and s.kind = 'sharepoint' and s.mode = 'read_write';

alter table graph_signin_runs
  add column site_role text not null default 'read' check (site_role in ('read', 'write'));
