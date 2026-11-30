-- SharePoint set-up by one administrator sign-in: what a connection remembers of how it was
-- made, and the one sign-in run that may be active at a time. No column here holds a token, a
-- device code, a user code or a secret value; a key id is the id of a secret in Microsoft, and
-- a secret is only ever the id of a row in secrets.

-- A connection's name may be 80 characters, as the server and the page say.
alter table graph_tenants drop constraint graph_tenants_name_check;
alter table graph_tenants add constraint graph_tenants_name_check
  check (char_length(name) between 1 and 80);

alter table graph_tenants
  add column set_up_by text not null default 'manual' check (set_up_by in ('manual', 'signin')),
  add column app_object_id text check (app_object_id ~ '^[0-9a-f-]{36}$'),
  add column app_sp_id text check (app_sp_id ~ '^[0-9a-f-]{36}$'),
  add column secret_key_id text check (secret_key_id ~ '^[0-9a-f-]{36}$'),
  add column check_pending boolean not null default false;

create table graph_signin_runs (
  id uuid primary key,
  purpose text not null check (purpose in ('setup', 'grant', 'renew')),
  started_by uuid not null references users(id),
  started_at timestamptz not null default now(),
  host text not null check (host ~ '^[a-z0-9-]+\.sharepoint\.com$'),
  connection uuid not null,               -- the graph_tenants id made or used
  name text not null check (char_length(name) between 1 and 80),
  library_address text check (char_length(library_address) <= 1000),
  state text not null check (state in ('waiting', 'working', 'done', 'failed', 'cancelled', 'expired')),
  step text,                              -- the step reached, for the page and for resuming
  message text check (char_length(message) <= 600),
  reason text check (char_length(reason) <= 40),
  signed_in_as text check (char_length(signed_in_as) <= 256),
  app_object_id text,
  app_id text,
  app_sp_id text,
  role_assignment_id text,
  new_key_id text,
  new_secret uuid references secrets(id) on delete set null,
  finished_at timestamptz,
  -- Written by every recorded step and every wait try: a run whose task is gone stops writing.
  last_step_at timestamptz not null default now(),
  -- Whether this run approved a library.
  library_approved boolean not null default false,
  -- How a run that is done ended: everything in place, or done with something left to do.
  outcome text check (outcome in ('complete', 'partial'))
);

create unique index graph_signin_runs_one_active on graph_signin_runs ((true))
  where state in ('waiting', 'working');
