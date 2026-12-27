# Goldfish review report: unified-watch-engine.md

*   **Target:** `docs/designs/unified-watch-engine.md`
*   **Rounds run:** 14 (cap lifted by the user for round 14)
*   **Outcome:** stopped at the user's round cap, not formally converged.
*   **Final round:** structural CLEAN, implementation_readiness CLEAN,
    design_critic 1 Major, codebase_details 2 Majors.

## Round history

| Round | Result |
| --- | --- |
| 1 | 5 Blockers, several Majors (job record filtered out, supervisor adapter inverted `watch_until`, timer `next_at` never consumed, phase 1 double-wake) |
| 2 | 1 Blockers/Majors: first-observation timer wake, deadline scheduling, `test_matrix_gate.lua`, stale baseline |
| 3 | Majors: `last_sig` first-observation, `rearm()` semantics, renewal filter, module wiring |
| 4 | Majors: stale `supervisor_gate` baseline (557 lines, `wake_on_load` and `watcher_alive` exist), memory drop per session, `quiet_until` twice, `/supervisor-watch` owner |
| 5 | Majors: `defer_fn` argument order, supervisor 60 s cadence loop, test seams for the activation switch |
| 6 | Majors: duplicate supervisor key, `status()` and filter contracts, env seam scope, supervisor retry |
| 7 | Majors: tool name conflict with gates, renewal filter sync read, `/monitor-status` delivery, `probe_dead` cache |
| 8 | Majors: discovery of records written while idle (rescan), batch vs per-record render, load-time `session.current()` in moved `supervisor.lua` |
| 9 | Blocker: cadence due fired on rescan; `probe_dead` sticky, renewal retired session, `raw` field, third load-time call |
| 10 | Majors: throttled retry could not deliver, lapsed `quiet_until` did not wake |
| 11 | Majors: `retry_at` dropped by rescan, `package_with` file list, group ordering |
| 12 | Majors: Alternative D missing, env seam across parallel tests, renewal filter vs `renewed` guard, `request` queue, positive renewal test |
| 13 | Majors: rescan re-armed supervisor signature wake, clock (`maki.uv.gettimeofday` absent at pin), `request` single slot, `owns_running_registry` definition |
| 14 | Open (below) |

## Open findings (round 14)

### Major

1.  **PR source record cannot deliver on rescan** (design_critic).
    `unified-watch-engine.md`: PR source record sets `notable = true`,
    `timer_cadence = false`. Rule 3 now requires `timer_cadence` or
    `from_turn` for `changed` delivery, so a rescan (`from_turn = false`)
    never wakes on new alerts. Also a `TurnEnd` arms `retry_at` every 300 s
    for the PR record while it exists. Fix direction: split the flag into
    `cadence_deadline` and `wake_outside_turn`, or synthesize the PR record
    only while `unread > 0`.

2.  **`renew()` flag ordering described wrongly** (codebase_details).
    The doc says `renew()` sets `renewed[session]` after `maki.session.new`
    returns an id. The code sets `renewed[session] = true` at
    `supervisor_gate.lua:290`, before the template read and before
    `session.new`, and clears it only when `session.new` fails (`:306`).
    Fix: state the real ordering and port verbatim.

3.  **Retry arming on nil arithmetic / blocked record** (codebase_details,
    finding text cut before the recommendation). Rule 5's retry arm reads
    `now < last_wake[key] + interval`; with `last_wake` nil in some path it
    is not guarded explicitly against the blocked and first-observation
    cases. Fix: add an explicit `last_wake[key] ~= nil` guard in the retry
    sentence.

### Nits (unfixed, from round 14 and earlier)

*   Rule 2 drop clears memory for a torn (unreadable) record; skip the drop
    when the file exists but failed to parse.
*   `pending[session]` entry shape (`{at, turn}`) unspecified.
*   Moved `/supervisor-stop` and `/supervisor-status` handlers still name
    gate helpers (`last_sig`, `cancel_timer`, `snapshot`); say what they
    call.
*   Record JSON example omits `raw` while showing legacy values.
*   Rule 5 is six topics in one numbered item; split into sub-bullets.
*   Line-wrap and duplication nits from rounds 7-13.

## Verified against the baseline

Line counts (627 / 275 / 557), gate line citations, `MIN_WAKE = 60`,
`STALE_INTERVALS = 3`, `RENEW_THRESHOLD = 200000`, 16 existing tests,
`plugin.toml` grants, host loader/runtime behaviors (sorted `plugin/*.lua`,
shared environment, per-plugin commands, tool `NameConflict` rollback),
and the PR follower plan (`pr_followers.json` single cursor,
`pr_alerts.jsonl`, `active.json`).
