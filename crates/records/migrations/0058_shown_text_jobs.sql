-- Lookup shown text: a change to an item's shown column in list `target_list` is carried to the
-- lists whose lookup columns point at it. `target_item` is null for the whole list.
create table shown_text_jobs (
    id bigserial primary key,
    target_list uuid not null,
    target_item uuid,
    created_at timestamptz not null default now()
);
