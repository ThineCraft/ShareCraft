-- One-time setup commands: a code (only its SHA-256 hash is kept) that lets an administrator's
-- PowerShell session register the ShareCraft Setup client in their Microsoft tenant. The saved
-- client itself is the `graph_setup_client` row in settings.

create table graph_setup_commands (
  id uuid primary key,
  code_hash bytea not null unique check (octet_length(code_hash) = 32),
  origin text not null check (char_length(origin) between 1 and 300),
  created_by uuid not null references users(id),
  created_at timestamptz not null default now(),
  expires_at timestamptz not null,
  fetched_at timestamptz,
  used_at timestamptz,
  voided_at timestamptz,
  client_id text,
  tenant_id text
);
