-- The modified time of a revision moves out of `revisions`. The row there is written by the
-- document's recorder just after a save answers, so a time sent with an upload could only be
-- added by waiting for it. Kept on its own, it is written at once, for the revision the upload
-- made, and the recorder's rebuilds of `revisions` never touch it.
create table revision_modified (
  document_id uuid not null references documents(id) on delete cascade,
  revision text not null,
  modified_at timestamptz not null,
  primary key (document_id, revision)
);
insert into revision_modified (document_id, revision, modified_at)
  select document_id, revision, modified_at from revisions where modified_at is not null;
alter table revisions drop column modified_at;
