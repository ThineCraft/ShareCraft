-- GitHub write-back (plans/2026-12-02-github-writes-design.html, D170 to D190). Owned by the
-- GitHub track. The neutral queue, the away reasons protected and gone, and read_write for a
-- GitHub library are Plan 0's (0037).

-- Every commit ShareCraft made on a library's branch (D184, D189): a commit is recognised as
-- ShareCraft's own even when its record of the branch head is late.
create table github_commits (
  library_id uuid not null references library_sources(library_id) on delete cascade,
  commit_id text not null check (commit_id ~ '^[0-9a-f]{40}$'),
  parent_id text not null check (parent_id ~ '^[0-9a-f]{40}$'),
  by_user uuid references users(id),
  entries integer not null check (entries > 0),
  rebuilt boolean not null default false,
  made_at timestamptz not null,
  -- What the turn's commits did (entries finished, paths taken), recorded on its last commit
  -- before the branch moves and cleared once the entries are finished: a restart in between
  -- finishes them as they landed.
  landing jsonb,
  primary key (library_id, commit_id)
);

-- A path the repository's .gitattributes sends to Git LFS: read-only in ShareCraft (D177).
alter table source_items add column lfs boolean not null default false;
-- A file that left the branch as an executable (mode 100755) comes back as one when restored.
alter table source_items add column github_executable boolean not null default false;

-- The LFS patterns of the library's .gitattributes files, as <folder>/<pattern> lines, so a
-- new path can be judged before it exists (D177); and the sentence naming the rule of a branch
-- that refused ShareCraft's commits after the switch (D181), shown while away as protected.
alter table library_sources add column github_lfs_patterns text[] not null default '{}';
alter table library_sources add column github_rule text;
-- A read-and-write GitHub library holds its files' current content and versions as SharePoint's
-- and a share's do: kept, never evicted.
-- When this branch and the file-share track merge, the view defined last (0038's or this one)
-- must still list every kind ('sharepoint', 'share', 'github'): a kind left out of it has its
-- held content evicted.
create or replace view source_kept (sha256) as
  select v.sha256 from source_versions v
    join library_sources s on s.library_id = v.library_id
   where v.sha256 is not null and s.kind in ('sharepoint', 'share', 'github') and s.mode = 'read_write'
  union
  select i.content_sha256 from source_items i
    join library_sources s on s.library_id = i.library_id
   where i.content_sha256 is not null and s.kind in ('sharepoint', 'share', 'github')
     and s.mode = 'read_write';