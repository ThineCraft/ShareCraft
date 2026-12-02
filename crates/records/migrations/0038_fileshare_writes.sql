-- File-share write-back (D154, D155, D158). A new share library asks for read and write and
-- settles after its first listing; one left read-only keeps the reason; a version of a file
-- that ShareCraft went on top of is kept in the share's holding folder.

-- Connected, and wants read and write once the write and disk checks pass.
alter table library_sources add column mode_settling boolean not null default false;
-- Why a library that wanted read and write is read-only (the check's sentence).
alter table library_sources add column mode_reason text
  check (char_length(mode_reason) <= 300);

-- Where a covered version is kept on the share: its path in the connected folder.
alter table source_versions add column held_path text
  check (char_length(held_path) <= 1024);
