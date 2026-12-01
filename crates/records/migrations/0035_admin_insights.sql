-- The Admin centre reads the event log by kind and time (sign-in activity, the activity log's
-- filters) and by the account acted on or acting (a person's last sign-in, their history).

create index events_kind_at on events (kind, at);
create index events_subject on events (subject, id) where subject is not null;
create index events_actor on events (actor, id) where actor is not null;
create index events_at on events (at, id);
