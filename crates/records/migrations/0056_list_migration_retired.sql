-- A failed migration whose job list was retried stays as history but no longer holds its column.
alter table list_migrations add column retired_at timestamptz;
