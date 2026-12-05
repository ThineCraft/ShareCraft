-- Column and content-type definitions are authoritative in Git on refs/sharecraft/schema.
-- These rows are the queryable mirror used to resolve list structures.
alter table nodes drop constraint nodes_kind_check;
alter table nodes add constraint nodes_kind_check
  check (kind in ('site', 'library', 'folder', 'document', 'list'));

create table list_columns_def (
  id uuid primary key,
  level_site uuid references nodes(id),
  name text not null,
  description text not null,
  grp text not null,
  kind jsonb not null,
  created_at text not null,
  created_by jsonb not null,
  changed_at jsonb
);
create index list_columns_def_level on list_columns_def (level_site);

create table content_types (
  id uuid primary key,
  level_site uuid references nodes(id),
  name text not null,
  description text not null,
  parent uuid references content_types(id),
  version integer not null check (version > 0),
  record jsonb not null,
  created_at text not null,
  created_by jsonb not null,
  changed_at jsonb
);
create index content_types_level on content_types (level_site);
create index content_types_parent on content_types (parent);

-- A sequence, rather than max(table_no), means a deleted list never gives its physical table
-- number to a later list.
create sequence list_table_no;

create table lists (
  id uuid primary key references nodes(id),
  site uuid not null references nodes(id),
  content_type uuid not null references content_types(id),
  database text not null default 'main',
  table_no integer not null unique default nextval('list_table_no'),
  next_column integer not null default 1,
  next_group integer not null default 1,
  synced_tip text,
  structure_pending boolean not null default false,
  unavailable boolean not null default false
);
create index lists_site on lists (site);
create index lists_content_type on lists (content_type);

create table list_column_map (
  list_id uuid not null references lists(id) on delete cascade,
  column_id uuid not null references list_columns_def(id),
  group_id uuid,
  physical text not null,
  pg_type text not null,
  primary key (list_id, column_id)
);

create table list_group_map (
  list_id uuid not null references lists(id) on delete cascade,
  group_id uuid not null,
  parent_group uuid,
  repeating boolean not null,
  physical text,
  primary key (list_id, group_id)
);

create table schema_sync (
  only_row boolean primary key default true check (only_row),
  synced_tip text
);
insert into schema_sync default values;
