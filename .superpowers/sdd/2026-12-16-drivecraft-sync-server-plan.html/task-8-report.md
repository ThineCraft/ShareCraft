# Task 8 report: one commit per sync run for GitHub (D261)

## What github_queue already did
It groups by time only. `window_due` sends the waiting changes once the newest is `github_commit_quiet` (20 s) old, or the oldest `github_commit_oldest` (2 min) old, or `github_commit_max_entries` wait, or someone asked "update now". `runs_by_person` then makes one commit per person per turn. It has no idea of a sync run, so a run whose writes pause more than 20 s or last more than 2 min splits into several commits. So the "otherwise" branch of the brief applied: a run-aware hold was built.

## Built
- `crates/server/src/sync_runs.rs` (new): in-memory registry of runs keyed by (person, run id). A run is held while not ended and under 2 min since its last write. `end`, `holds`, `finished`, `device_of`, `around` (touches the run before and after a write), `touch`. Bounded: 64 runs per person, forgotten 24 h after the last write.
- `sync.rs`: `SyncCaller.run` and `UploadCaller.run` from `X-Sync-Run` (not a UUID: `422 invalid_request`). Device-key callers only; a browser never has a run.
- `api/uploads.rs`: start and finish run inside `around`, each chunk touches the run (a long upload keeps it open).
- `api/sync.rs`: folder, PATCH and DELETE inside `around`; new `POST /api/sync/v1/runs/{id}/end` answering `204`.
- `github_queue.rs`: `ready()` holds an entry (and its dependents, via the existing `held`/`dependents` logic) while one of its person's open runs covers it, unless "update now" was asked; `send_library` treats an entry of an ended run as due at once (like a flush); the commit message is `DriveCraft: <n> changes from <device>` when all entries of the person's commit belong to runs of one PC (author stays the person, body and trailers as before).
- `github_commit.rs`: `run_message`, `message` refactored to share `titled` and `clip`.

## Decisions
- Ownership: a run is the pair (person, id). Another person's writes with the same id form their own run and never join; their `end` is answered `204` with no effect (chosen over 404 so a run's existence is not revealed).
- A write belongs to a run when its record time lies between the run's first write (minus 5 s) and its last write (plus 5 s), so browser edits by the same person outside that span are not held.

## TDD
RED, before any implementation (`cargo xtask test -j 3 -p server --test sync_github -- --test-threads=3`):
```
a_bad_run_id_is_refused            left: 201 right: 422
run_never_ended_commits_after_two_minutes   left: 2 right: 0
a_run_belongs_to_the_person_who_began_it    left: 404 right: 204
run_of_three_writes_is_one_commit  left: 3 right: 0
test result: FAILED. 1 passed; 4 failed   (writes_without_a_run passed: it pins today's behaviour)
```
GREEN after: `test result: ok. 5 passed`. Then `--test github_writes --test sync_writes --test sync_github --lib`: 30 passed, 11 passed, 5 passed, 582 passed (lib includes 2 new unit tests in sync_runs).
Tests: `run_of_three_writes_is_one_commit`, `run_never_ended_commits_after_two_minutes`, `writes_without_a_run_commit_as_today`, `a_run_belongs_to_the_person_who_began_it`, `a_bad_run_id_is_refused`.

## Files
crates/server/src/{sync_runs.rs (new), lib.rs, sync.rs, github_queue.rs, github_commit.rs, api/sync.rs, api/uploads.rs}, crates/server/tests/sync_github.rs (new).

## Self-review
Held entries bypass the scan/infected handling until released, which is fine (they are checked when they go). Runs touch the commit message only for GitHub libraries, the only queue that reads the registry.

## Concerns
- The "paused clock" test passes the turn time (`send_at(115 s / 125 s)`), not tokio's paused time: the queue works on a passed-in `now`.
- Registry is in memory: after a server restart a run's waiting writes go by the usual window (possibly several commits), never lost.
- `1 changes` is verbatim from the brief for a one-change run.
- A write finished after the caller cancelled the finish request more than 5 s after the run's last touch is not held; it goes by the usual window.
- A browser edit by the same person inside the run's span is held and joins the run's commit.
- Clippy was not run.

---

# Fix round 1

## Changes
1. Cap: `Run::open` now also needs `now < started + 30 min` (`MOST_HELD`); after that the run's writes go by the normal window. Unit test `sync_runs::tests::run_held_at_most_thirty_minutes` (a write every 119 s for 40 min; held at 29 min, not at 31 min; `touch_at` takes the time, `holds` takes `now`).
2. Run id per queued write, no migration: a write belongs to a run only if the request that queued it carried the run id. The id travels in a task-local (`sync_runs::with_run`, propagated through `to_completion`'s spawn like the device name). Every place that queues a GitHub change calls `sync_runs::tag_entry(library, node)` just before queueing (`source_write::stage`; `sharepoint_write.rs`: new folder, rename/move, deletes, restore); it notes (person, run id) for that item, or forgets an older note when the request has no run (so a browser edit never inherits one). `holds`, `finished`, `device_of` and the new `id_of` take the queue entry and match by that note (same person, run known, entry within the run's span). Writes with no note are never held. The sender also cuts each person's commits by run (`split_by_sync_run`), so two runs of one person (two PCs) make a commit each, named for their own device.
3. Subject: `DriveCraft: 1 change from <device>` for one change, `<n> changes` otherwise.

Deviation to flag: I did not add migration 0051. The queue rows live in `source_writes` and `source_ops`, which are filled by many struct literals (`NewOp`, `NewPendingWrite`) across records and tests; adding a column would touch all of them. The note is in memory (as the runs already are), so a restart forgets it and writes made before it go by the usual window. If you want it persisted, it needs a column on both tables.

## Tests
New: `browser_edit_during_a_run_commits_on_its_own`, `two_runs_of_one_person_name_their_own_device` (sync_github.rs); unit `run_held_at_most_thirty_minutes`, `a_change_with_no_run_forgets_the_note` (sync_runs.rs). `run_of_three...`/`run_never_ended...` kept (they now see `3 changes`/`2 changes`; one-change run: `1 change`).
RED first (src stashed, tests kept): `cargo xtask test -j 3 -p server --test sync_github -- --test-threads=3 browser_edit two_runs`
```
test browser_edit_during_a_run_commits_on_its_own ... FAILED   (only the browser edit goes: left: 0 right: 1)
test two_runs_of_one_person_name_their_own_device ... FAILED   (left: 0 right: 2)
```
GREEN: `cargo xtask test -j 3 -p server --test sync_github --test github_writes --test sync_writes --lib -- --test-threads=3`
```
lib 584 passed; github_writes 30 passed; sync_github 7 passed; sync_writes 11 passed
```

---

# Fix round 2

## Changes
1. `sync_runs.rs` rebuilt as one `Registry` (runs by person then id, notes by (library, node)) behind one mutex; every call is O(1). Each run keeps the set of keys noted for it, so replacing or forgetting a note touches only that run; a person's cap (64) scans only that person's runs; a sweep of runs older than 24 h (dropping their notes) runs at most once a minute, not per touch. No scan of the notes map is ever made, and only one mutex exists.
2. `github_queue.rs`: `cut_by_run` groups a person's entries by run id (first appearance order), so interleaved a1 b1 a2 b2 are two commits; if one item has entries of two runs, queue order is kept (each stretch of one run is a commit).

## Tests
Unit (sync_runs, on a local `Registry`, so they cannot disturb each other): `a_hundred_thousand_touches_and_notes_stay_fast_and_expired_notes_are_dropped` (100,000 touches and 100,000 notes under 2 s; a later touch sweeps the run and leaves no notes); the earlier ones now use local registries. Unit (github_queue): `interleaved_runs_are_a_commit_each_unless_they_share_an_item`. Integration: `interleaved_runs_are_one_commit_each` (a1 b1 a2 b2, both ended: 4 sent, 2 commits, Desk PC's then Laptop's).
Command: `cargo xtask test -j 3 -p server --test sync_github --test github_writes --test sync_writes --lib -- --test-threads=3`
```
lib 586 passed; github_writes 30 passed; sync_github 8 passed; sync_writes 11 passed
```
These tests were written together with the code (no separate RED run this round).

---

# Fix round 3

## Changes
`github_queue.rs` `cut_by_run` is back to consecutive stretches: queue order is kept and each stretch of entries of one run (or of none) is a commit, so a change that depends on an earlier one of another run (a folder made or renamed, then a file written into it) is never reordered. Interleaved runs give more commits (accepted). Rounds 1-2 are otherwise unchanged.

## Tests
Unit `interleaved_runs_keep_queue_order` (a1 b1 a2 b2 is four groups in queue order; two consecutive entries of one run stay one group). Integration `interleaved_runs_keep_queue_order_one_commit_per_stretch` (four commits, each `DriveCraft: 1 change from <its own PC>`, newest first Laptop, Desk PC, Laptop, Desk PC).
Command: `cargo xtask test -j 3 -p server --test sync_github --test github_writes --lib -- --test-threads=3`
```
lib 586 passed; github_writes 30 passed; sync_github 8 passed
```
