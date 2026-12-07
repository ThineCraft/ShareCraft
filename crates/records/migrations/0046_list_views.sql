create table list_personal_views (
  id uuid primary key,
  list_id uuid not null references lists(id) on delete cascade,
  owner uuid not null references users(id) on delete cascade,
  name text not null,
  body jsonb not null,
  version int not null default 1,
  updated_at timestamptz not null default now(),
  unique (list_id, owner, name)
);
