-- Pictures pasted while people edit together, kept by their SHA-256 for the other editors of the
-- same document to fetch. The sweep removes a picture once it is old, its document has no open
-- live room and the live log holds no entry that may still name it.
create table live_media (
  document_id uuid not null references documents(id) on delete cascade,
  sha256 bytea not null check (octet_length(sha256) = 32),
  mime text not null,
  bytes bytea not null,
  created_at timestamptz not null default now(),
  primary key (document_id, sha256)
);
