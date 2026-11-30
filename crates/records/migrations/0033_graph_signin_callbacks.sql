-- The mailbox of the browser sign-in (D125): Microsoft's redirect back may reach any front end, so
-- the one that receives it leaves the code here for the run's task in the front end that started
-- the sign-in. The verifier and the nonce never come here: they stay in that front end's memory,
-- and a code is useless without its verifier. Only the SHA-256 of the state is kept. A code is
-- cleared when the task takes it; rows go when the run ends, or when they expire.

create table graph_signin_callbacks (
  state_hash bytea primary key check (octet_length(state_hash) = 32),
  run uuid not null references graph_signin_runs(id) on delete cascade,
  started_by uuid not null references users(id),
  expires_at timestamptz not null,
  code text,
  error text,
  error_codes jsonb,
  arrived_at timestamptz,
  taken_at timestamptz
);

create index graph_signin_callbacks_run on graph_signin_callbacks (run);