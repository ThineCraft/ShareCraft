-- The structure generation whose newly added columns still need every live item refilled from
-- Git. Unlike `unavailable`, this work does not stop reads or saves.
alter table lists
  add column refill_generation bigint null;
