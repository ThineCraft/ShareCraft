-- Type changes: structure jobs, per-column migrations and per-item flags.

create table structure_jobs (
    id uuid primary key,
    type_id uuid not null references content_types(id),
    type_version int not null,
    started_by uuid references users(id),
    created_at timestamptz not null default now(),
    finished_at timestamptz
);

create table structure_job_lists (
    job_id uuid not null references structure_jobs(id) on delete cascade,
    list_id uuid not null references lists(id) on delete cascade,
    position int not null,
    state text not null check (state in ('waiting', 'running', 'done', 'failed')),
    error text,
    primary key (job_id, list_id)
);

-- One copy of a replaced column (or group), or one required/unique check on existing values.
-- A 'rule' row has old_id = new_id = the column and rule = {"rule_kind": "required"|"unique"}.
create table list_migrations (
    id uuid primary key,
    list_id uuid not null references lists(id) on delete cascade,
    job_id uuid references structure_jobs(id) on delete set null,
    kind text not null check (kind in ('column', 'group', 'rule')),
    old_id uuid not null,
    new_id uuid not null,
    rule jsonb not null,
    source jsonb not null,
    target jsonb not null,
    state text not null
        check (state in ('copying', 'indexing', 'switching', 'dropping', 'done', 'failed')),
    last_id uuid,
    copied bigint not null default 0,
    unconverted bigint not null default 0,
    total bigint not null,
    error text,
    created_at timestamptz not null default now(),
    updated_at timestamptz not null default now()
);

-- A column is replaced by at most one unfinished migration at a time.
create unique index list_migrations_one_active on list_migrations (list_id, old_id)
    where state not in ('done', 'failed');

create index list_migrations_job_ix on list_migrations (job_id);

create table list_item_flags (
    list_id uuid not null references lists(id) on delete cascade,
    item_id uuid not null,
    column_id uuid not null,
    reason text not null check (reason in ('unconverted', 'required', 'unique')),
    old_value jsonb,
    flagged_at timestamptz not null default now(),
    primary key (list_id, item_id, column_id)
);
