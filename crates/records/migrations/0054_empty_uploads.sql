-- 0054: an empty file can be uploaded: a session may declare a size of 0 (it is complete as
-- soon as it starts, and finishes with no chunks).
alter table upload_sessions drop constraint upload_sessions_size_check;
alter table upload_sessions add constraint upload_sessions_size_check check (size >= 0);
