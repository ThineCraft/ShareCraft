-- Device keys (design 5.1, D249): the key DriveCraft holds for one PC, and the one-time codes
-- that hand it over. Only SHA-256 hashes are stored; a key is shown once, in the answer that
-- makes it, and a code is shown once, to the browser page that makes it.
create table device_keys (
  id uuid primary key,
  user_id uuid not null references users(id),
  key_hash bytea not null unique,
  device text not null check (char_length(device) between 1 and 100),
  created_at timestamptz not null default now(),
  last_used_at timestamptz,
  -- 90 days after the last use; every use moves it on.
  expires_at timestamptz not null,
  removed_at timestamptz
);
create index device_keys_user on device_keys (user_id, created_at);

create table device_codes (
  code_hash bytea primary key,
  user_id uuid not null references users(id),
  device text not null check (char_length(device) between 1 and 100),
  -- The PKCE challenge: base64url(sha256(verifier)), S256 only.
  challenge text not null,
  redirect text not null,
  created_at timestamptz not null default now(),
  used_at timestamptz
);
