-- When the pending sweep last tried a list's structure, so lists that keep failing take turns
-- with the rest instead of filling every batch.
alter table lists
  add column structure_tried_at timestamptz null;
