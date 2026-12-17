-- The time a file was last modified on the PC that uploaded it (design 5.4): DriveCraft sends it
-- with an upload, the session keeps it until the upload finishes, and the revision it makes
-- keeps it as its modified time. Both are null for a browser upload, whose modified time is
-- the time of saving.
alter table upload_sessions add column modified_at timestamptz;
alter table revisions add column modified_at timestamptz;
