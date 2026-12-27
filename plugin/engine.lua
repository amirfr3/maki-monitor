local DEFAULT_INTERVAL = 300
local STALE_INTERVALS = 3
local ARM_DELAY_MS = 1000
local RESCAN_MS = 30000
local WAKE_LABEL = "watch"
local STATUS_SIG_MAX = 60

engine = {}

local last_wake = {}
local last_sig = {}
local stale_seen = {}
local blocked_seen = {}
local retry_at = {}
local last_timer_fire = {}

local pending = {} -- session -> { at = unix, turn = bool }
local rescan_at = adapters.now() + RESCAN_MS
local timer
local busy = false
local pending_pass = {} -- session -> from_turn bool
local rearm_queued = false
local rearm_on_load = false

local function log(fmt, ...)
  if select("#", ...) > 0 then
    maki.log.info("monitor: " .. string.format(fmt, ...))
  else
    maki.log.info("monitor: " .. fmt)
  end
end

local function warn(fmt, ...)
  if select("#", ...) > 0 then
    maki.log.warn("monitor: " .. string.format(fmt, ...))
  else
    maki.log.warn("monitor: " .. fmt)
  end
end

local function blocked_until(r)
  return math.max(tonumber(r.quiet_until) or 0, tonumber(r.retry_not_before) or 0)
end

local function deliver(session, text, wake, display)
  local ok, res, err = pcall(maki.session.notify, text, {
    session = session,
    wake = wake,
    display = display,
  })
  if not ok then
    warn("notify failed: %s", tostring(res))
  elseif not res then
    warn("notify failed: %s", tostring(err))
  end
end

-- Watch records from `watch/` plus every record a source plugin contributes
-- through the `monitor.watch_sources` slot. The slot is called under pcall so
-- one failing layer costs only its own records.
local function collect(now, on_load)
  local all, torn = adapters.records(now)
  local ok, extra = pcall(adapters.watch_sources, now, on_load)
  if not ok then
    warn("watch source failed: %s", tostring(extra))
  elseif type(extra) == "table" then
    for _, r in ipairs(extra) do
      if type(r) == "table" and type(r.key) == "string" then
        all[#all + 1] = r
      end
    end
  end
  return all, torn
end

local function drop_absent(full_keys)
  local maps = { last_wake, last_sig, stale_seen, blocked_seen, retry_at, last_timer_fire }
  for _, map in ipairs(maps) do
    for key in pairs(map) do
      if not full_keys[key] then
        map[key] = nil
      end
    end
  end
end

local function full_scan(records)
  local full = {}
  for _, r in ipairs(records) do
    full[r.key] = true
  end
  return full
end

local function record_deadline(r, now)
  local key = r.key
  local interval = r.interval or DEFAULT_INTERVAL
  local at, turn
  local function add(candidate, is_turn)
    if candidate and candidate > now then
      if not at or candidate < at or (candidate == at and is_turn and not turn) then
        at, turn = candidate, is_turn and true or false
      end
    end
  end
  add(r.next_at, false)
  add(retry_at[key], r.timer_cadence == false)
  if last_wake[key] ~= nil and r.timer_cadence then
    add(last_wake[key] + interval, false)
  end
  add(r.retry_not_before, false)
  add(r.quiet_until, false)
  if r.updated and r.updated > 0 then
    add(r.updated + STALE_INTERVALS * interval, false)
  end
  return at, turn
end

local function compute_pending(session, mine, now)
  local at, turn = nil, false
  for _, r in ipairs(mine) do
    local da, dt = record_deadline(r, now)
    if da and (not at or da < at or (da == at and dt and not turn)) then
      at, turn = da, dt
    end
  end
  if at then
    pending[session] = { at = at, turn = turn }
  else
    pending[session] = nil
  end
end

local function join_summaries(records)
  local blocks = {}
  for _, r in ipairs(records) do
    blocks[#blocks + 1] = r.summary or ""
  end
  return table.concat(blocks, "\n\n")
end

local function render_due(due, now)
  local groups, order = {}, {}
  for _, r in ipairs(due) do
    local src = r.source or "watch"
    if not groups[src] then
      groups[src] = {}
      order[#order + 1] = src
    end
    groups[src][#groups[src] + 1] = r
  end
  local blocks = {}
  for _, src in ipairs(order) do
    local group = groups[src]
    local first = group[1]
    local text
    if type(first.render_due) == "function" then
      local ok, rendered = pcall(first.render_due, group, now)
      if ok and type(rendered) == "string" then
        text = rendered
      else
        warn("render_due failed: %s", tostring(rendered))
      end
    end
    if not text then
      text = join_summaries(group)
    end
    blocks[#blocks + 1] = text
  end
  return table.concat(blocks, "\n\n")
end

local function sort_due(due)
  table.sort(due, function(a, b)
    local au, bu = a.updated or 0, b.updated or 0
    if au ~= bu then
      return au < bu
    end
    return a.key < b.key
  end)
end

local function do_check(session, from_turn)
  if not session then
    return
  end
  local now = adapters.now()
  local all, torn = collect(now, false)
  local full = full_scan(all)
  local mine = {}
  for _, r in ipairs(all) do
    if r.owner_session == session then
      mine[#mine + 1] = r
    end
  end
  local due, due_set = {}, {}
  for _, r in ipairs(mine) do
    local key = r.key
    local interval = r.interval or DEFAULT_INTERVAL
    local block = blocked_until(r)
    local stale = r.updated ~= nil and r.updated > 0
      and (now - r.updated) > STALE_INTERVALS * interval
    local changed = last_sig[key] ~= nil and last_sig[key] ~= r.signature
    local next_at = r.next_at or 0
    local timer_due = next_at ~= 0 and next_at <= now and last_timer_fire[key] ~= next_at
    local blocked_lapse = block > 0 and now >= block and blocked_seen[key] ~= block
    local retry_due = retry_at[key] ~= nil and now >= retry_at[key]
    local future_next_at = next_at > now
    local is_due = false
    if not future_next_at and now >= block then
      local outside_turn = r.timer_cadence or from_turn
      if blocked_lapse
        or (stale and not stale_seen[key])
        or (changed and r.notable and outside_turn)
        or (last_wake[key] ~= nil and now >= last_wake[key] + interval and outside_turn)
        or timer_due
        or retry_due
        or last_wake[key] == nil then
        is_due = true
      end
    end
    if is_due then
      due[#due + 1] = r
      due_set[key] = true
    end
    if now >= block then
      stale_seen[key] = stale or nil
      last_sig[key] = r.signature
    end
  end

  if #due > 0 then
    sort_due(due)
    local text = render_due(due, now)
    local display = due[1].display or WAKE_LABEL
    local wake = false
    for _, r in ipairs(due) do
      if r.wake ~= false then
        wake = true
      end
    end
    log("waking session=%s records=%d", tostring(session), #due)
    deliver(session, text, wake, display)
    for _, r in ipairs(due) do
      local key = r.key
      last_wake[key] = now
      blocked_seen[key] = blocked_until(r)
      retry_at[key] = nil
      if (r.next_at or 0) ~= 0 and r.next_at <= now then
        last_timer_fire[key] = r.next_at
      end
    end
  end

  if from_turn then
    for _, r in ipairs(mine) do
      local key = r.key
      local interval = r.interval or DEFAULT_INTERVAL
      if not due_set[key] and r.timer_cadence == false and last_wake[key] ~= nil
        and now < last_wake[key] + interval and now >= blocked_until(r)
        and (r.next_at or 0) <= now then
        retry_at[key] = last_wake[key] + interval
      end
    end
  end

  if not torn then
    drop_absent(full)
  end
  compute_pending(session, mine, now)
end

local function do_rearm(on_load)
  local now = adapters.now()
  rescan_at = now + RESCAN_MS
  local all, torn = collect(now, on_load)
  local full = full_scan(all)
  local sessions, listed = {}, {}
  for _, r in ipairs(all) do
    local s = r.owner_session
    if s and not listed[s] then
      listed[s] = true
      sessions[#sessions + 1] = s
    end
  end
  for s in pairs(pending) do
    if not listed[s] then
      sessions[#sessions + 1] = s
    end
  end
  table.sort(sessions)
  for _, s in ipairs(sessions) do
    do_check(s, false)
  end
  if not torn then
    drop_absent(full)
  end
end

local function schedule(now)
  if timer then
    timer:stop()
    timer = nil
  end
  local best
  for _, entry in pairs(pending) do
    if not best or entry.at < best then
      best = entry.at
    end
  end
  local at = best
  if not at or rescan_at < at then
    at = rescan_at
  end
  local delay_ms = math.max(1, math.ceil((at - now) * 1000))
  timer = maki.defer_fn(function()
    timer = nil
    maki.async.spawn(function()
      engine.on_timer()
    end)
  end, delay_ms)
end

local function drain()
  if busy then
    return
  end
  busy = true
  while true do
    if rearm_queued then
      local on_load = rearm_on_load
      rearm_queued = false
      rearm_on_load = false
      do_rearm(on_load)
    elseif next(pending_pass) ~= nil then
      local session, from_turn = next(pending_pass)
      pending_pass[session] = nil
      do_check(session, from_turn)
    else
      break
    end
  end
  busy = false
  schedule(adapters.now())
end

function engine.request(session, from_turn)
  if not session then
    return
  end
  local cur = pending_pass[session]
  pending_pass[session] = (cur or false) or (from_turn and true or false)
  if not busy then
    drain()
  end
end

function engine.request_rearm(on_load)
  rearm_queued = true
  rearm_on_load = rearm_on_load or (on_load and true or false)
  if not busy then
    drain()
  end
end

function engine.on_timer()
  local now = adapters.now()
  if rescan_at <= now then
    engine.request_rearm(false)
    return
  end
  local best_session, best_at
  for session, entry in pairs(pending) do
    if not best_at or entry.at < best_at then
      best_session, best_at = session, entry.at
    end
  end
  if best_session and best_at <= now then
    local turn = pending[best_session] and pending[best_session].turn
    pending[best_session] = nil
    engine.request(best_session, turn)
  else
    schedule(now)
  end
end

function engine.emit(session, notice)
  if not session or not notice or notice.notify == false then
    return
  end
  deliver(session, notice.summary or "", notice.wake ~= false, notice.display)
end

function engine.release(key)
  local now = adapters.now()
  local all = collect(now, false)
  local hit = 0
  for _, r in ipairs(all) do
    if key == nil or r.key == key then
      if type(r.release) == "function" then
        local ok, done = pcall(r.release, r.key)
        if ok and done then
          hit = hit + 1
        end
      elseif r.raw_path then
        local raw = adapters.read_json(r.raw_path)
        if raw then
          raw.released = true
          maki.fs.atomic_write(r.raw_path, maki.json.encode(raw))
          hit = hit + 1
        end
      end
    end
  end
  if hit > 0 then
    engine.request_rearm(false)
  end
  return hit > 0
end

local function one_line(value)
  return (tostring(value or ""):gsub("%s+", " "):gsub("^%s+", ""):gsub("%s+$", ""))
end

function engine.status()
  local now = adapters.now()
  local all = collect(now, false)
  local rows = {}
  for _, r in ipairs(all) do
    local at = record_deadline(r, now)
    local sig = one_line(r.signature)
    if #sig > STATUS_SIG_MAX then
      sig = sig:sub(1, STATUS_SIG_MAX)
    end
    rows[#rows + 1] = {
      key = r.key,
      kind = r.kind or "state",
      active = true,
      signature = sig,
      next_in = at and math.max(0, at - now) or nil,
      next_at = at,
    }
  end
  table.sort(rows, function(a, b)
    if (a.next_at or 0) ~= (b.next_at or 0) then
      return (a.next_at or 0) < (b.next_at or 0)
    end
    return a.key < b.key
  end)
  return rows
end

maki.api.create_autocmd("TurnEnd", {
  callback = function(ev)
    local data = ev.data or {}
    local reason = data.reason
    if reason == "cancelled" or reason == "dropped" then
      return
    end
    maki.async.spawn(function()
      local ok, suppress = pcall(adapters.turn_end, data)
      if not ok then
        warn("turn-end slot failed: %s", tostring(suppress))
      elseif suppress then
        return
      end
      engine.request(data.session_id, true)
    end)
  end,
})

maki.api.create_autocmd("SessionFocusChanged", {
  callback = function()
    maki.async.spawn(function()
      engine.request_rearm(true)
    end)
  end,
})

maki.defer_fn(function()
  maki.async.spawn(function()
    engine.request_rearm(true)
  end)
end, ARM_DELAY_MS)
