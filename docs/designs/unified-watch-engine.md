# maki-monitor and maki-supervisor: a generic watch engine with domain plugins

*   **Author:** amirfr3
*   **Status:** Draft (revision 2: monitor stays generic, supervisor splits out)
*   **Date:** 2026-12-27

--------------------------------------------------------------------------------

## Overview

`maki-monitor` is the generic supervision plugin: supervised jobs, a watch
engine over watch records, and generic commands to inspect and release any
watch. Domain logic lives in plugins that build on it:

*   `maki-supervisor`: supervisor tools and commands, the supervisor registry
    source, and supervisor session renewal (autocompaction).
*   `maki-matrix-watch`: the run-matrix state source plus `matrix_session` and
    `/matrix-release`.

Each domain plugin plugs into the monitor engine through declared maki slots.
No plugin reads another plugin's private state or calls another plugin's Lua.

## The Problem

Three pieces of Lua did the same wake loop before this work:

*   `plugin/monitor.lua` (627 lines, fork of `lu-zero/maki-monitor`): per-job
    `meta.json`, `JobExit` autocmd, `maki.session.notify(..., wake=true)`.
*   `matrix_gate.lua` (275 lines): matrix state files, `TurnEnd` autocmd plus
    `maki.defer_fn` timer, `owner_session` routing, signature escalation,
    interval throttle, release, load re-arm.
*   `supervisor_gate.lua` (557 lines): the same loop over supervisor
    registries, plus `watch_until` suppression with a `watcher_alive` probe,
    renewal on `TurnEnd`, and supervisor tools and commands.

Revision 1 folded all three into one plugin. That mixed two layers of
responsibility: a monitor must not know the supervisor registry schema, the
supervisor tools, or session renewal (autocompaction), and the supervisor
should not carry the matrix schema either. One plugin also forced one package
permission set on every domain feature.

The gaps the gates had also still apply:

*   A quiet supervisor run (a live watcher owns the wake) returns without
    `schedule()` (`supervisor_gate.lua:209-213`), so a lapsed `watch_until`
    waits for the next `TurnEnd` or focus change.
*   `matrix_gate.lua`'s single timer is cancelled when the checked session
    owns nothing (`matrix_gate.lua:166-172`), so another session's turn end
    can cancel the owner's pending wake.
*   The gate load blocks call `maki.session.current()` (`matrix_gate.lua:226`,
    `supervisor_gate.lua:547`), which hangs at load time inside a pack plugin
    (`plugin/monitor.lua:282`, fork `AGENTS.md`).

## Goals

*   `maki-monitor` stays generic: job tools, the watch engine, records under
    `~/.local/state/maki/watch/`, and generic commands that work for every
    source (`/monitor-status`, `/monitor-release`).
*   Domain plugins (`maki-supervisor`, `maki-matrix-watch`) own their state
    schema, their source adapter, their render and release logic, their tools
    and commands, and their own permissions.
*   One engine rule set: owner routing, signature escalation, interval
    throttle, per-session timers, a rescan pass, quiet and retry blocks,
    release, and a deferred load arm that never calls `session.current()`.
*   Supervisor renewal (autocompaction) stays in the supervisor plugin.
*   The existing tools, commands and state directories keep working:
    `~/.local/state/maki/matrix/*.json`, `~/.local/state/maki/supervisor/*.json`,
    the monitor tools, `matrix_session`, `/matrix-release`, the supervisor
    tools and commands.

## Non-Goals

*   Do not change `watch_matrix.py` verdict logic, `sup_watch.py` pane
    events, the genui dashboard, or the PR follower plan's own flow.
*   Do not implement the PR follower now; it becomes a supervisor-plugin
    source (or its own plugin) when the plan reaches step 4.
*   Do not support waking across maki processes.
*   Do not add webhooks, a daemon, or a database.
*   Do not rename the existing monitor or gate tools in this change.

## Decisions

*   **Plugin boundaries.** `maki-monitor` has no matrix or supervisor word in
    its code. `maki-supervisor` and `maki-matrix-watch` are separate packages,
    each with its own `plugin.toml`.
*   **Dependency gate.** `maki-supervisor` checks at load that the monitor
    tool `monitor_list` exists; without it the chunk returns, logs one
    warning, and registers no tools, commands, or slot layers. Managed pack
    packages load in name order, and `maki-monitor` sorts before
    `maki-supervisor`, so the monitor package is loaded first. The monitor
    pack entry is named `maki-monitor` for that order. `maki-matrix-watch` and
    the supervisor's slot layers can be set before the monitor declares its
    slots; a layer attaches when the owner declares.
*   **Extension slots.** Monitor declares two maki slots:
    *   `monitor.watch_sources(now, on_load) -> records`: default returns
        `{}`. A source plugin layers it to append records computed from its
        own state files.
    *   `monitor.turn_end(data) -> suppress`: default returns `false`. A
        plugin layers it to suppress the check for that turn (supervisor
        renewal) or to observe it.
    The slots are called from an async task, so a source may use blocking
    host calls such as the `jobwait` liveness probe. `maki.api.declare_slot`
    and `maki.api.set_slot` exist at the test host pin (`2b6aaeeb`).
*   **Record callbacks.** A source record may carry two functions that stay
    in process and never enter JSON: `render_due(records, now)` for its batch
    text, and `release(key)` for `/monitor-release`. Records from
    `~/.local/state/maki/watch/` carry only data.
*   **Generic commands.** `/monitor-status` and `/monitor-release [key]` work
    on every source: a release calls the record's `release` callback or
    writes `released = true` to the watch file. No command name carries a
    domain word.
*   **State directories stay.** `~/.local/state/maki/matrix/` and
    `~/.local/state/maki/supervisor/` stay the source of truth for their
    scripts. `~/.local/state/maki/watch/` is for any writer that uses the
    record schema directly.
*   **Test seams.** Every plugin honors `MAKI_MONITOR_STATE_ROOT` and
    `MAKI_MONITOR_CONFIG_ROOT`, so one test can load all packages with
    isolated roots.

## Deferred Checks

*   **Host API floor**: which `min_maki_version` the packages declare. The
    test host has `defer_fn`, the `JobExit`/`TurnEnd`/`SessionFocusChanged`
    autocmds, `maki.session.new`, `maki.async.spawn`, `maki.fs.dir`,
    `maki.fs.atomic_write`, `maki.ui.flash`, `register_command`,
    `jobstart`/`jobwait`, and `declare_slot`/`set_slot`; it lacks
    `maki.uv.gettimeofday`, so the clock is `os.time()`.
*   **Matrix plugin location**: `maki-matrix-watch` as its own small repo
    (proposed) or folded into the supervisor plugin. Decided before its
    phase.
*   **PR source handoff**: the PR source lands in the supervisor plugin when
    the follower plan reaches step 4; `/supervisor-watch` lands with it.

## Critical User Journeys (CUJs)

### CUJ 1: generic watch record

*   **Given**: a script or plugin writes
    `~/.local/state/maki/watch/<key>.json` with `owner_session`, a `summary`,
    and a future `next_at`.
*   **When**: `next_at` passes while the session is idle.
*   **Then**: the engine wakes the owner once from its timer, with no turn end.

### CUJ 2: matrix run

*   **Given**: `watch_matrix.py` wrote its state file under
    `~/.local/state/maki/matrix/`, and `maki-matrix-watch` is installed.
*   **When**: a run fails; then the matrix completes.
*   **Then**: the wake names the failure at once on a new signature, repeats
    at the watcher interval otherwise, and a `/reload` with an idle session
    still delivers the next wake. `/matrix-release` persists the release.

### CUJ 3: supervisor run

*   **Given**: a supervisor registry with unfinished agents, and
    `maki-supervisor` is installed.
*   **When**: `watch_until` is in the future and the watcher is alive; then
    the watcher dies and `watch_until` lapses; then the session passes 200k
    context tokens.
*   **Then**: the engine stays quiet while the watcher is alive, wakes at the
    lapse with no turn end (or at once on load after a dead-probe), and
    renewal retires the session so later turn ends do not wake it.

### CUJ 4: session isolation

*   **Given**: session A owns a watch; session B has a turn end.
*   **When**: B ends a turn.
*   **Then**: A's cadence and pending timer are untouched and B gets no wake.

## Technical Plan (Architecture)

```text
                     ┌─────────────────────────────┐
  monitor() jobs ───▶│        maki-monitor         │
  ~/.local/state/    │ job tools, JobExit          │
   maki/watch/*.json │ engine: rules, timers,      │──▶ maki.session.notify
                     │   rescan, load arm          │
  slot monitor.\     │ commands: /monitor-status,  │
  watch_sources ────▶│   /monitor-release          │
  slot monitor.\     └─────────────▲───────────────┘
  turn_end ──────────┐             │
                     │  layers     │
  ┌──────────────────┴───┐   ┌─────┴──────────────────┐
  │   maki-supervisor    │   │   maki-matrix-watch    │
  │ registry source,     │   │ matrix state source,   │
  │ watcher_alive probe, │   │ matrix_session,        │
  │ renewal, supervisor  │   │ /matrix-release        │
  │ tools and commands   │   └────────────────────────┘
  └──────────────────────┘
  PR source (future, supervisor plugin or own package)
```

### Watch record

One schema for every source. New writers put it in
`~/.local/state/maki/watch/<key>.json`; source plugins return the same
fields plus the optional callbacks.

```json
{
  "key": "matrix:<key>",
  "kind": "state",
  "owner_session": "Ci…",
  "interval": 300,
  "active": true,
  "done": false,
  "released": false,
  "quiet_until": 0,
  "signature": "failed=1|…",
  "notable": true,
  "summary": "run matrix still unfinished: 1 failed",
  "wake": true,
  "display": "run matrix still unfinished",
  "timer_cadence": true,
  "next_at": 0,
  "retry_not_before": 0,
  "cursor": 0,
  "updated": 1766600000
}
```

Field rules:

*   `key` is stable for one logical watch and unique across sources; legacy
    keys are prefixed `matrix:<key>` and `supervisor:<run>`.
*   `source` is set by a source plugin on its records (`"matrix"`,
    `"supervisor"`, later `"pr"`); records from `watch/` use `"watch"`. It
    selects the group for `render_due` and the release path.
*   `kind` (`state`, `timer`, `pr`) only selects a default display label.
*   `owner_session` empty means never wake.
*   `active = true`, `done = false`, and `released = false` means the watch
    participates. `quiet_until` and `retry_not_before` do not affect
    participation; they delay delivery and feed the timer.
*   `interval` is the repeat cadence after a wake with an unchanged
    signature. The supervisor source uses the constant `MIN_WAKE = 60`.
*   `quiet_until` suppresses delivery while `now < quiet_until`; the
    supervisor source sets it from `watch_until` after the `watcher_alive`
    probe on `on_load`.
*   `signature` is an opaque string compared for equality.
*   `notable` requests an immediate wake on a `signature` change.
*   `summary` is the block placed in the wake message. `display` is the
    notify label; nil resolves to `"watch"` in rule 4. `emit()` passes
    `display` through with no fallback.
*   `wake` controls whether the notify starts a turn (default true).
*   `timer_cadence` (default true) says whether `last_wake + interval` is a
    pending deadline and a due condition for a check not started by a
    `TurnEnd`. Matrix sets true; supervisor sets false.
*   `next_at` is the timer source: when non-zero and `<= now` the watch is
    due once for that value. Absent normalizes to 0.
*   `retry_not_before` suppresses wakes until a deadline.
*   `cursor` is reserved for the PR source.
*   `updated` is the producer heartbeat. With no liveness probe in `maki.uv`,
    a record whose `updated` is present and older than `3 × interval` is
    stale; a record with no `updated` (supervisor) is never stale.
*   `raw` is the source's parsed object, opaque to the engine, read only by
    the source's callbacks.
*   In-process callback fields, never in JSON: `render_due(records, now)`
    (batch text for a group; falls back to joined `summary` blocks) and
    `release(key) -> bool` (called by `/monitor-release`; falls back to
    writing the `watch/` file).

### Engine rules

Constants: `DEFAULT_INTERVAL = 300`, `STALE_INTERVALS = 3`,
`ARM_DELAY_MS = 1000`, `RESCAN_MS = 30000`, `WAKE_LABEL = "watch"`.

1.  **Participation.** Read records from `~/.local/state/maki/watch/*.json`
    and from the `monitor.watch_sources` slot. A record participates for
    `session` when `owner_session == session`, `active`, not `done`, and not
    `released`. One-shot notices are not records; they use `emit()` (rule 9).
2.  **Per-watch state.** For each participating record:
    `stale = updated ~= nil and updated > 0 and now - updated >
    STALE_INTERVALS * interval`; `changed = last_sig[key] ~= nil and
    last_sig[key] ~= signature`; `timer_due = next_at ~= 0 and next_at <=
    now and last_timer_fire[key] ~= next_at`; `blocked_until = max(quiet_until
    or 0, retry_not_before or 0)`. At the end of every pass assign
    `stale_seen[key] = stale or nil` and `last_sig[key] = signature` for
    every participating record with `now >= blocked_until`, whether or not
    it woke. A blocked record is not observed. A key absent from the full
    scan across all owners drops its entries in `last_sig`, `last_wake`,
    `stale_seen`, `blocked_seen`, `retry_at`, and `last_timer_fire`; a file
    that exists but fails to parse is skipped and does not drop memory. A
    session's check never drops another session's keys.
3.  **Due.** A record with `next_at > now` is not due until `next_at`
    passes; none of the bullets below apply to it. A record with `now <
    blocked_until` is not due. A participating record is due when any of:
    *   `blocked_until > 0 and now >= blocked_until` and
        `blocked_seen[key] ~= blocked_until`;
    *   `stale` and not `stale_seen[key]`;
    *   `changed` and `notable`, and either `timer_cadence` is true or the
        check came from a `TurnEnd` (`from_turn`);
    *   `last_wake[key] ~= nil` and `now >= last_wake[key] + interval`, and
        either `timer_cadence` is true or the check came from a `TurnEnd`;
    *   `timer_due`;
    *   `retry_at[key] ~= nil` and `now >= retry_at[key]`;
    *   `last_wake[key] == nil` (first observation; the wake the gates do
        today for a watch with no future `next_at`).
4.  **Wake.** When any record is due: sort the due records by
    `(updated or 0, key)` ascending. Group the due records by `source`. A
    group whose first record carries `render_due` renders through it; any
    other group contributes its `summary` blocks. Groups keep the order of
    their first record and are joined by `"\n\n"`. `display` is the first
    due record's `display` when set, otherwise `WAKE_LABEL`. `wake` is true
    when any due record has `wake ~= false`. Call
    `maki.session.notify(text, {session, wake = wake, display = display})`
    inside `pcall`; a raise or false return logs and continues. Stamp
    `last_wake[key] = now` and `blocked_seen[key] = blocked_until` for each
    due record, clear `retry_at[key]`, and set `last_timer_fire[key] =
    next_at` for each timer-due record; `last_sig[key]` was already stamped
    in rule 2.
5.  **Deadlines, rescan, and timer.** For each participating record the next
    deadline is the earliest future time among: `next_at` when `> now`; the
    cadence time `last_wake + interval` when a `last_wake` exists and
    `timer_cadence` is true; `retry_at[key]` when set; `retry_not_before`;
    `quiet_until`; and the staleness time `updated + STALE_INTERVALS *
    interval`. `pending[session]` is `{at = <earliest deadline across that
    session's records>, turn = <true when it is a retry_at for a
    timer_cadence = false record>}`; a session with no deadline has no
    entry. The engine keeps `rescan_at = now + RESCAN_MS` so records created
    or grown by an external writer while the session is idle are found. One
    `maki.defer_fn` timer runs for the minimum of every `pending` entry and
    `rescan_at`. On a session deadline: drop that session's entry; run
    `check(session, true)` when the entry was a `retry_at` for a
    `timer_cadence = false` record, otherwise `check(session, false)`. On
    `rescan_at`: run `rearm(false)`. Other sessions' entries are never
    touched. A timer does not need a `TurnEnd`. For a record with
    `timer_cadence = false`, a pass with `from_turn = true` that finds the
    record not in the pass's due set, with `last_wake[key] ~= nil` and `now
    < last_wake[key] + interval`, sets `retry_at[key] = last_wake[key] +
    interval`; it clears when it fires, when the record is due, or when the
    key leaves the full scan. Passes are serialized through
    `engine.request(session, from_turn)`: a trigger arriving while a pass
    runs coalesces into `pending_pass[session] = pending_pass[session] or
    from_turn`, and the running pass drains every queued session before it
    releases the timer. `rearm(on_load)` reads the sources, runs the
    supervisor source's `watcher_alive` probe when `on_load` is true, calls
    `check(session, false)` for every owner session, and reschedules.
6.  **Release.** `release(key)`: for a source record with a `release`
    callback, call it; for a `watch/` record, set `released = true`
    atomically; when no key is given, release every record the engine can
    reach. Released records leave the due set and the timer is recomputed.
    For a source key whose release lives in the legacy state file (for
    example `/matrix-release` writing `active = false`), the command keeps
    its domain-specific behavior in that plugin.
7.  **Per-key memory.** `last_wake`, `last_sig`, `stale_seen`,
    `blocked_seen`, `retry_at`, `last_timer_fire` live in memory and reset
    at reload; the first check after a load wakes once for a due watch with
    no future `next_at`.
8.  **Entry points.** `engine` owns the `TurnEnd` autocmd. It skips
    `cancelled` and `dropped`, calls the `monitor.turn_end` slot with the
    event data (`session_id`, `reason`, `context_size`) inside an async
    task, and skips `check(session, true)` for the turn when the slot
    returns true. `SessionFocusChanged` calls `rearm(true)`, and the load
    block schedules `maki.defer_fn(function() rearm(true) end,
    ARM_DELAY_MS)`. Neither calls `maki.session.current()` at load.
    `/monitor-release` and `/monitor-status` call the engine.
9.  **One-shot notice.** `emit(session, {key, summary, display, notify,
    wake})`: when `notify` is true, call `maki.session.notify(summary,
    {session = session, wake = wake, display = display})` inside `pcall`
    once, without storing a watch. The job source uses it in phase 3 of the
    monitor: `notify = code ~= -1 and not (meta.notify_on_success == false
    and code == 0)`, `wake = meta.wake ~= false`, `display = nil`, `summary
    = "[job N] \"cmd\" exited with code C"`.

### Extension slots

Defined by `maki-monitor` in `plugin/engine.lua` (or `sources.lua`):

```lua
local sources = maki.api.declare_slot("monitor.watch_sources",
  function(now, on_load) return {} end, { capability = {} })
local turn_end = maki.api.declare_slot("monitor.turn_end",
  function(data) return false end, { capability = {} })
```

Source plugin:

```lua
maki.api.set_slot("monitor.watch_sources", function(prev, now, on_load)
  local out = prev(now, on_load)
  for _, r in ipairs(my_records(now, on_load)) do
    out[#out + 1] = r
  end
  return out
end)
maki.api.set_slot("monitor.turn_end", function(prev, data)
  if my_filter(data) then return true end
  return prev(data)
end)
```

The chain is called from an async task, so a layer can park on a host call
(`jobstart`/`jobwait` for the supervisor probe). A layer must not raise; an
error skips the layer and logs.

### Domain plugins

**`maki-supervisor`** (separate package, own `plugin.toml`: `fs_read`,
`fs_write`, `env`, `run` (the `pgrep` probe), `agent`, `session_write`).
At load it checks `maki.api.get_tool("monitor_list")`; when the monitor is
absent it logs one warning and returns without registering anything:

*   source layer: reads `~/.local/state/maki/supervisor/*.json`. A registry
    is a record only when `status == "running"` and
    `#unfinished_agents(reg) > 0` (matching `snapshot()`). Record:
    `key = "supervisor:" .. run`, `source = "supervisor"`, `interval = 60`,
    `timer_cadence = false`, `quiet_until = watch_until` (or 0 when the
    `watcher_alive` probe at `on_load` finds no process),
    `signature` copied from `supervisor_gate.lua`'s `signature(runs)`,
    `notable = true`, `display = "supervisor: agents unfinished"`,
    `render_due` copied from `supervisor_gate.lua`'s `render()`, `raw = reg`,
    `release(key)` marks the registry `status = "stopped"`. The probe uses
    `maki.fn.jobstart({"pgrep", "-f", "sup_watch.py --registry " .. path},
    {scope = "plugin"})` plus `maki.fn.jobwait(id, 2000)` and caches the dead
    stamp per path (`probe_dead[path]`), cleared when a probe finds the
    watcher alive.
*   turn_end layer: renewal. `renew_requested[session]` and
    `renewed[session]`. The layer returns true when either is set (retired or
    renewal started), or when `owns_running_registry(session)` is true and
    `context_size >= RENEW_THRESHOLD = 200000`; in that case it sets
    `renew_requested`, spawns `renew(session, context_size)` and returns
    true. `renew()` keeps the gate's ordering: `renewed[session] = true`
    before the template read and `maki.session.new`, cleared only when
    `session.new` returns no id (`supervisor_gate.lua:290,306`); a missing
    `RENEW.md` retires the session with one warning. `RENEW.md` is resolved
    under `MAKI_MONITOR_CONFIG_ROOT` (default `~/.config/maki`).
*   tools and commands: `supervisor_session`, `supervisor_judge`,
    `/supervisor`, `/supervisor-stop` (rewrites the registries; the source
    stops producing the record and the engine drops its memory on the next
    pass), `/supervisor-status` (renders its own records through its
    `render_due`), `/supervisor-ignore`. Command handlers may call
    `maki.session.current()` when invoked; nothing calls it at load.

**`maki-matrix-watch`** (separate small package, own `plugin.toml`:
`fs_read`, `fs_write`, `env`):

*   source layer: reads `~/.local/state/maki/matrix/*.json`; a record for a
    state with `active and not done and not released`:
    `key = "matrix:" .. (state.key or path)`, `source = "matrix"`,
    `interval = state.interval or 300`, `timer_cadence = true`,
    `signature` and `notable` copied from `matrix_gate.lua`, `display = "run
    matrix still unfinished"`, `render_due` copied from `matrix_gate.lua`'s
    `render()`, `raw = state`, `release` unused (see the command).
*   `matrix_session` tool and `/matrix-release` command copied from
    `matrix_gate.lua`; the command writes `active = false, released = true`
    into the state file, the same file `/monitor-release matrix:<key>`
    writes through the source's `release` callback. Give the matrix record a
    `release(key)` callback that performs the same write so both commands
    agree.

### Module wiring

A package loads `plugin/*.lua` sorted by name into one environment per
package; separate packages each have their own environment and cannot see
each other's globals. So:

*   `maki-monitor`: `plugin/adapters.lua` (roots, `now()`, watch record
    reader, slot setup; assigns global `adapters`), `plugin/engine.lua`
    (`engine`), `plugin/monitor.lua` (existing job tools), `plugin/status.lua`
    (generic commands). Load order: `adapters → engine → monitor → status`.
*   `maki-supervisor`: one or two files that register their slot layers,
    tools, and commands; a `roots.lua` helper honoring the two env overrides.
*   `maki-matrix-watch`: adapter helpers, slot layer, `matrix_session`,
    `/matrix-release`.

### Plugin surface

*   `maki-monitor` tools: `monitor`, `monitor_peek`, `monitor_wait`,
    `monitor_stop`, `monitor_list` (unchanged).
*   `maki-monitor` commands: `/monitor-status` (all active watches: `key
    kind active <one_line(signature) up to 60 chars> next: Ns | -`; full rows
    through `maki.session.notify(text, {session = focused, display =
    "watch"})` with no wake, flash first row plus ` (+N more)`, or `monitor:
    no watches`), `/monitor-release [key]` (one key, or every watch; unknown
    key flashes `no such watch: <key>`).
*   `maki-supervisor`: the supervisor tools and commands listed above.
*   `maki-matrix-watch`: `matrix_session`, `/matrix-release`.

## Alternatives Considered

### Alternative A: one plugin with every domain adapter

*   **Pros**: one package, one permission set, one install.
*   **Cons**: the monitor's permission manifest must carry the supervisor's
    `run`, `agent`, and `session_write` grants; a matrix schema change
    forces a monitor release; supervisor autocompaction sits in a generic
    tool.
*   **Reason for Rejection**: mixes domain logic into a generic plugin and
    widens its permissions.

### Alternative B: domain plugins rewrite watch records into `watch/`

*   **Pros**: monitor reads one directory, no slots.
*   **Why rejected**: signatures and renders must be recomputed on every
    engine pass. A writer that only updates files on its own events leaves
    the engine reading stale records, so the engine cannot stay event-driven
    without a source callback.

### Alternative C: keep the three plugins as they were and share a Lua module

*   **Pros**: smallest diff.
*   **Cons**: gates stay the transport and the UI surface; a `lua/` module
    cannot be a pack package and has no real-host test harness; job, matrix,
    and PR sources still have no common home.
*   **Reason for Rejection**: keeps three surfaces and no shared tests.

--------------------------------------------------------------------------------

## Non-Functional Requirements

*   **Compatibility**: `watch_matrix.py` and `sup_watch.py` keep their state
    directories and schemas. The source layers keep the gates' signatures,
    render text, staleness, `watch_until` suppression, and renewal ordering.
    Existing commands and tools keep their names.
*   **Isolation**: a plugin's permission set matches what it does. Monitor has
    no `run`/`agent`/`session_write` beyond what its job tools need; the
    supervisor plugin carries the `pgrep` probe and renewal grants.
*   **Reload**: load re-arm reads owner sessions from records and sources; a
    source plugin's layer is registered again at its load. No plugin calls
    `maki.session.current()` at load.
*   **Degradation**: a refused UI call costs only that row or segment. A
    source layer that raises is skipped and logged; other sources still run.
*   **Performance**: one `watch/` read plus one slot call per pass, one
    rescan every 30 s, and one `pgrep`/`jobwait` probe per quiet supervisor
    record on `rearm(true)`.
*   **Security**: state files are user-owned under `~/.local/state/maki/`.
    No network. Only the supervisor plugin and the monitor job tools hold
    `run`.

## Risks & Mitigations

| Risk | Mitigation |
|---|---|
| Monitor missing when supervisor loads | The supervisor returns at load with one warning and registers no tools, commands, or layers. |
| A missing source plugin silently drops its watches | `/monitor-status` lists sources' records; the skill docs name the required package; the legacy state file stays on disk. |
| Slot layer raises | Engine calls each layer under `pcall`; an error logs and skips that layer only. |
| Tool name conflict while gates and domain plugins coexist | `maki-supervisor` and `maki-matrix-watch` are installed only after their gate files and `require` lines are gone. |
| Stale `watch_until` after a reload or sleep | The supervisor source probes at `on_load` and clears `quiet_until` when the watcher is gone. |
| Torn state file | Skip the record and keep its memory; no wake from a bad read. |
| Several sessions own watches | Per-session `pending[session]`; `check(B)` never cancels A. |
| Retirement and matrix watches | A high-context session with only a matrix watch is not retired; the renewal layer checks `owns_running_registry` before suppressing. |
| Load-time `session.current()` hang | No plugin calls it at load. |
| Two plugins claim the same slot name | maki refuses a second declaration; the owner name stays the monitor package. |

--------------------------------------------------------------------------------

## Detailed Implementation Plan

### Package `amirfr3/maki-monitor` (generic)

*   `plugin/adapters.lua`: keep the two root helpers, `now()`, the watch
    record reader, `enabled()`-free (no gate-file switch needed once domain
    plugins own their adapters). Drop the matrix and supervisor readers, their
    renders and signatures, and the `pgrep` probe. Add the two slot
    declarations (`monitor.watch_sources`, `monitor.turn_end`).
*   `plugin/engine.lua`: drop `add_turn_end_filter`; call the turn_end slot
    from the `TurnEnd` handler; read records from `watch/` plus the sources
    slot; wake and deadline rules as in the Engine rules section; `release`
    uses a record's `release` callback before the file path.
*   `plugin/monitor.lua`: unchanged in this revision (job tools still notify
    directly; moving `handle_exit` to `engine.emit` is a separate follow-up).
*   `plugin/status.lua`: unchanged commands over the generic engine.
*   `plugin/matrix.lua`, `plugin/supervisor.lua`: removed from this package;
    they move to their own packages.
*   `plugin.toml`: `run` returns to what the monitor job tools need;
    `fs_read`, `fs_write`, `env`, `agent`, `session_write` stay as today.
*   `tests/monitor.rs`: keep the monitor job tests and the generic engine
    tests (watch records, owner isolation, quiet lapse, emit, status,
    release, rescan). Drop the matrix and supervisor cases; add slot tests
    with an inline layer loaded after the package.

### Package `amirfr3/maki-supervisor` (new)

*   `plugin/supervisor.lua`: registry root helper, `unfinished_agents`,
    `signature`, `render`, `agent_line`, `watcher_alive` and `probe_dead`,
    supervisor source layer, renewal layer, `supervisor_session`,
    `supervisor_judge`, `/supervisor`, `/supervisor-stop`,
    `/supervisor-status`, `/supervisor-ignore`.
*   `plugin.toml`: `fs_read`, `fs_write`, `env`, `run`, `agent`,
    `session_write`.
*   `tests/`: real-host tests loading `maki-monitor` then this package:
    supervisor wake on load with a dead watcher, quiet with a live watcher,
    lapse wake on timer, renewal retires a high-context session, high-context
    matrix-only session not retired, `watch_until` probe semantics, tools and
    commands registered.

### Package `amirfr3/maki-matrix-watch` (new, small)

*   `plugin/matrix.lua`: matrix record source layer (signature, notable,
    render, release callback), `matrix_session`, `/matrix-release`.
*   `plugin.toml`: `fs_read`, `fs_write`, `env`.
*   `tests/`: matrix first wake, throttle, new failure escalation, release
    through both commands.

### Files outside the packages

*   `~/.config/maki/init.lua`: the monitor pack entry is named
    `maki-monitor` and points at the fork; add entries for
    `maki-supervisor` and `maki-matrix-watch`.
*   `~/.config/maki/lua/matrix_gate.lua`, `supervisor_gate.lua`: already
    removed in the current phase.
*   the local run-matrix skill doc and the local supervisor skill doc: name
    the new packages.
*   the local matrix-gate Lua test: its assertions are ported to the
    `maki-matrix-watch` tests and it is removed.

### Phases

1.  **Split the monitor package**: add the slots, strip the matrix and
    supervisor readers from `adapters.lua`, update `engine.lua` (`turn_end`
    slot, source slot, release callback) and tests. The running
    `maki-monitor` alone then has no domain sources until the plugins land;
    do the package installs in the same session to keep the matrix and
    supervisor wakes live.
2.  **Create `maki-matrix-watch`** with the matrix source and its two
    commands; install it; verify a throwaway matrix run.
3.  **Create `maki-supervisor`** with the supervisor source, renewal, tools,
    and commands; install it; verify a copied supervisor registry and a
    high-context renewal.
4.  **PR source** later with the follower plan, as a layer in
    `maki-supervisor` (or its own package).

### Verification

*   `cargo nextest run` in each package.
*   With `maki-monitor` and `maki-matrix-watch` loaded from a temp config
    root: a matrix state file wakes on focus, throttles on the same
    signature, escalates on a new failure, and `/monitor-release matrix:<key>`
    and `/matrix-release` both write `released = true`.
*   With `maki-monitor` and `maki-supervisor` loaded: a quiet record with a
    dead watcher wakes on focus; a live watcher keeps it quiet; the lapse
    wakes from the timer; a high-context session with a running registry is
    retired; a high-context session with only a watch record still wakes.
