-- Room passes (desktop co-editing, D436): a secret a PC gets with its device key, good for five
-- minutes, for the live room of one document. Only its SHA-256 is stored.
create table room_passes (
  hash bytea primary key,
  doc uuid not null,
  user_id uuid not null references users(id),
  device_key uuid not null references device_keys(id) on delete cascade,
  expires_at timestamptz not null
);
create index room_passes_expiry on room_passes (expires_at);
