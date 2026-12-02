-- One write queue for every store that takes changes later: SharePoint, file shares and GitHub.
-- The SharePoint queue's tables take neutral names (their rows, order and sequence are kept),
-- the away reasons and structure kinds both later tracks need are added, an away library may
-- carry the store's own retry time, and a GitHub library may be read and write.

-- Every read-and-write store that queues may be read and write.
alter table library_sources drop constraint library_sources_kind_mode_check;
alter table library_sources add constraint library_sources_kind_mode_check
  check (kind in ('share', 's3', 'sharepoint', 'github') or mode = 'read_only');

-- Away reasons for a full store, a store gone (folder or branch), and a protected branch.
alter table library_sources drop constraint library_sources_away_reason_check;
alter table library_sources add constraint library_sources_away_reason_check
  check (away_reason in ('unreachable', 'throttled', 'sign_in', 'forbidden', 'check_out',
    'approval', 'minor_versions', 'required_columns', 'full', 'gone', 'protected'));
-- The store's own "not before" time (GitHub's retry time); null: none.
alter table library_sources add column away_until timestamptz;

-- The structure queue, under a neutral name; its rows and their order are kept.
alter sequence sharepoint_queue_seq rename to source_queue_seq;
alter table sharepoint_ops rename to source_ops;
alter index sharepoint_ops_pkey rename to source_ops_pkey;
alter index sharepoint_ops_library rename to source_ops_library;
alter index sharepoint_ops_node rename to source_ops_node;
alter table source_ops drop constraint sharepoint_ops_kind_check;
alter table source_ops add constraint source_ops_kind_check
  check (kind in ('folder', 'rename', 'delete', 'restore', 'purge'));

-- The versions ShareCraft knows of; graph_version is now the store's own version id.
drop view sharepoint_kept;
alter table sharepoint_versions rename to source_versions;
alter index sharepoint_versions_pkey rename to source_versions_pkey;
alter index sharepoint_versions_node rename to source_versions_node;
alter index sharepoint_versions_sha256 rename to source_versions_sha256;

-- Bytes a read-and-write library that holds its files keeps: never evicted, not counted
-- against the cache.
create view source_kept (sha256) as
  select v.sha256 from source_versions v
    join library_sources s on s.library_id = v.library_id
   where v.sha256 is not null and s.kind in ('sharepoint', 'share') and s.mode = 'read_write'
  union
  select i.content_sha256 from source_items i
    join library_sources s on s.library_id = i.library_id
   where i.content_sha256 is not null and s.kind in ('sharepoint', 'share')
     and s.mode = 'read_write';
