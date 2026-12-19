-- A shared column whose kind was changed in the gallery names the column that replaced it; pickers
-- leave it out.
alter table list_columns_def add column replaced_by uuid;
