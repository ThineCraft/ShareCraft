alter table schema_sync
  add column broken_columns uuid[] not null default '{}',
  add column broken_types uuid[] not null default '{}';
