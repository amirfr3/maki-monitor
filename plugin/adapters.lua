local DEFAULT_INTERVAL = 300
local WATCH_KEY_SUFFIX = ".json"

adapters = {}

function adapters.now()
  return os.time()
end

local function homedir()
  local home = maki.uv.os_homedir()
  return type(home) == "string" and home or "."
end

function adapters.state_root()
  local override = maki.uv.os_getenv("MAKI_MONITOR_STATE_ROOT")
  if type(override) == "string" and override ~= "" then
    return override
  end
  return maki.fs.joinpath(homedir(), ".local/state/maki")
end

function adapters.config_root()
  local override = maki.uv.os_getenv("MAKI_MONITOR_CONFIG_ROOT")
  if type(override) == "string" and override ~= "" then
    return override
  end
  return maki.fs.joinpath(homedir(), ".config/maki")
end

function adapters.list_json(dir)
  local entries = maki.fs.dir(dir)
  if not entries then
    return {}
  end
  local paths = {}
  for _, entry in ipairs(entries) do
    local name = entry[1]
    if type(name) == "string" and name:sub(-#WATCH_KEY_SUFFIX) == WATCH_KEY_SUFFIX then
      paths[#paths + 1] = maki.fs.joinpath(dir, name)
    end
  end
  table.sort(paths)
  return paths
end

function adapters.read_json(path)
  local text = maki.fs.read(path)
  if type(text) ~= "string" then
    return nil
  end
  local ok, value = pcall(maki.json.decode, text)
  if not ok or type(value) ~= "table" then
    return nil
  end
  return value
end

function adapters.watch_key_from_path(path)
  local name = tostring(maki.fs.basename(path) or path)
  return name:sub(1, -(#WATCH_KEY_SUFFIX + 1))
end

local function num(value)
  local n = tonumber(value)
  if n == nil then
    return 0
  end
  return n
end

local function watch_records(now, out, torn)
  local dir = maki.fs.joinpath(adapters.state_root(), "watch")
  for _, path in ipairs(adapters.list_json(dir)) do
    local v = adapters.read_json(path)
    if not v then
      torn.value = true
    else
      local key = type(v.key) == "string" and v.key ~= "" and v.key
        or adapters.watch_key_from_path(path)
      local active = v.active ~= false
      local done = v.done == true
      local released = v.released == true
      if active and not done and not released then
        out[#out + 1] = {
          key = key,
          source = "watch",
          kind = type(v.kind) == "string" and v.kind or "state",
          owner_session = v.owner_session,
          interval = tonumber(v.interval) or DEFAULT_INTERVAL,
          active = true,
          done = false,
          released = false,
          quiet_until = num(v.quiet_until),
          retry_not_before = num(v.retry_not_before),
          updated = tonumber(v.updated),
          signature = tostring(v.signature or ""),
          notable = v.notable ~= false,
          summary = tostring(v.summary or key),
          display = type(v.display) == "string" and v.display or nil,
          wake = v.wake ~= false,
          timer_cadence = v.timer_cadence ~= false,
          next_at = num(v.next_at),
          cursor = num(v.cursor),
          raw = v,
          raw_path = path,
        }
      end
    end
  end
  return out
end

-- Records from `~/.local/state/maki/watch/*.json` only. Domain sources come
-- through the `monitor.watch_sources` slot the engine calls.
function adapters.records(now)
  local out, torn = {}, { value = false }
  watch_records(now, out, torn)
  return out, torn.value
end

-- Plugins layer both slots with maki.api.set_slot. They are called from an
-- async task, so a layer may park on a host call such as jobwait.
adapters.watch_sources = maki.api.declare_slot("monitor.watch_sources",
  function(_now, _on_load)
    return {}
  end, { capability = {} })

adapters.turn_end = maki.api.declare_slot("monitor.turn_end",
  function(_data)
    return false
  end, { capability = {} })
