-- Signing in with a work or school Microsoft account (design 2026-12-22).

-- An account made by a Microsoft sign-in has no password.
alter table users
  alter column password_hash drop not null,
  -- An administrator's mark: link this account at the next Microsoft sign-in with its email.
  add column microsoft_connect_next boolean not null default false;

-- Which way a session was signed in.
alter table sessions
  add column signed_in_with text not null default 'password'
    check (signed_in_with in ('password', 'microsoft'));

-- The Entra identity an account is linked to: at most one each way.
create table entra_links (
  user_id uuid primary key references users(id) on delete cascade,
  tenant_id uuid not null,
  object_id uuid not null,
  linked_at timestamptz not null default now(),
  last_sign_in_at timestamptz,
  unique (tenant_id, object_id)
);

-- One row at most. The client secret lives in the secret store; this row names it.
create table microsoft_signin_settings (
  id boolean primary key default true check (id),
  enabled boolean not null,
  tenant_id uuid not null,
  client_id uuid not null,
  secret uuid references secrets(id),
  secret_expires date,
  session_hours integer not null check (session_hours between 1 and 720),
  last_outcome text,
  last_outcome_at timestamptz,
  set_by uuid references users(id),
  updated_at timestamptz not null default now()
);

-- Sign-ins waiting for Microsoft to answer, by the SHA-256 of their state. The verifier and
-- nonce are sealed under this server's key.
create table microsoft_signins (
  state_hash bytea primary key,
  binding_hash bytea not null,
  -- The client address that started it (IPv6 as its /64): each holds only so many.
  address text not null,
  key_id integer not null,
  seal_nonce bytea not null,
  ciphertext bytea not null,
  next text not null,
  quiet boolean not null,
  expires_at timestamptz not null
);
create index microsoft_signins_expires on microsoft_signins (expires_at);
