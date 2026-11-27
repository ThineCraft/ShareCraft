-- SharePoint sources: a library connected to a document library of SharePoint Online through
-- Microsoft Graph. Read-only in Phase 1. An administrator records the organisation's tenant
-- (with the sealed client secret, held in `secrets`) and approves the libraries ShareCraft may
-- read; a site's library is then connected to one approved library, or to a folder of it.
alter table library_sources drop constraint library_sources_kind_check;
alter table library_sources add constraint library_sources_kind_check
  check (kind in ('github', 'share', 's3', 'sharepoint'));
-- location stays null for sharepoint; keep kind_location_check as it is.
alter table library_sources drop constraint library_sources_kind_mode_check;
alter table library_sources add constraint library_sources_kind_mode_check
  check (kind in ('share', 's3') or mode = 'read_only');   -- sharepoint is read-only in Phase 1

create table graph_tenants (
  id uuid primary key,
  name text not null check (char_length(name) between 1 and 60),
  host text not null unique check (host ~ '^[a-z0-9-]+\.sharepoint\.com$'),
  tenant_id text not null check (tenant_id ~ '^[0-9a-f-]{36}$'),
  client_id text not null check (client_id ~ '^[0-9a-f-]{36}$'),
  secret uuid not null references secrets(id),
  secret_expires date,
  set_by uuid not null references users(id),
  set_at timestamptz not null default now()
);

create table graph_libraries (
  id uuid primary key,
  tenant uuid not null references graph_tenants(id),
  site_id text not null check (char_length(site_id) between 1 and 300),
  drive_id text not null check (char_length(drive_id) between 1 and 300),
  name text not null check (char_length(name) between 1 and 255),
  web_url text not null check (char_length(web_url) between 1 and 1000),
  approved_by uuid not null references users(id),
  approved_at timestamptz not null default now(),
  unique (tenant, drive_id)
);

create table source_graph (
  library_id uuid primary key references library_sources(library_id) on delete cascade,
  approval uuid not null references graph_libraries(id),
  folder_id text check (char_length(folder_id) <= 300),     -- null: the whole library
  show_restricted boolean not null default false,
  delta_link text check (char_length(delta_link) <= 8000),
  cursor text check (char_length(cursor) <= 8000),
  resyncing boolean not null default false,
  generation bigint not null default 1,
  quiet_polls integer not null default 0 check (quiet_polls >= 0)
);

create table source_graph_items (
  library_id uuid not null references source_graph(library_id) on delete cascade,
  id text not null check (char_length(id) between 1 and 300),
  parent_id text,
  name text not null check (char_length(name) <= 400),
  kind text not null check (kind in ('file', 'folder', 'package')),
  size bigint not null default 0 check (size >= 0),
  etag text,
  quick_xor text check (quick_xor is null or char_length(quick_xor) = 28),
  mtime_ns bigint,
  is_root boolean not null default false,
  deleted boolean not null default false,
  own_permissions boolean not null default false,
  flagged boolean not null default false,
  checked_out_by text check (char_length(checked_out_by) <= 256),
  modified_by text check (char_length(modified_by) <= 256),
  web_url text check (char_length(web_url) <= 2000),
  seen bigint not null,
  primary key (library_id, id)
);
create index source_graph_items_parent on source_graph_items (library_id, parent_id);

alter table source_items add column remote_id text check (char_length(remote_id) <= 300);
create unique index source_items_remote_id on source_items (library_id, remote_id)
  where remote_id is not null;

-- 'flagged': SharePoint marked the item as malware; it is never downloaded.
alter table source_items drop constraint source_items_unavailable_check;
alter table source_items add constraint source_items_unavailable_check
  check (unavailable in ('denied', 'gone', 'too_large', 'locked', 'archived', 'flagged'));
