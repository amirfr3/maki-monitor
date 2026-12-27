local STATUS_DISPLAY = "watch"

local function focused_session()
  local ok, session = pcall(function()
    return maki.session.current()
  end)
  return ok and session or nil
end

local function format_rows(rows)
  local lines = {}
  for _, row in ipairs(rows) do
    local next_text = row.next_in and (tostring(row.next_in) .. "s") or "-"
    lines[#lines + 1] = string.format("%s %s %s %s next: %s",
      row.key, row.kind, tostring(row.active), row.signature, next_text)
  end
  return lines
end

maki.api.register_command({
  name = "/monitor-status",
  description = "Show every active watch: key, kind, state, signature, next deadline",
  nargs = 0,
  handler = function()
    maki.async.spawn(function()
      local rows = engine.status()
      if #rows == 0 then
        return maki.ui.flash("monitor: no watches")
      end
      local lines = format_rows(rows)
      local session = focused_session()
      if session then
        local ok, res, err = pcall(maki.session.notify, table.concat(lines, "\n"), {
          session = session,
          display = STATUS_DISPLAY,
        })
        if not ok then
          maki.log.warn("monitor: status notify failed: " .. tostring(res))
        elseif not res then
          maki.log.warn("monitor: status notify failed: " .. tostring(err))
        end
      end
      local first = lines[1]
      if #lines > 1 then
        first = first .. " (+" .. (#lines - 1) .. " more)"
      end
      maki.ui.flash(first)
    end)
  end,
})

maki.api.register_command({
  name = "/monitor-release",
  description = "Release a watch by key, or every watch when no key is given",
  nargs = "?",
  handler = function(opts)
    maki.async.spawn(function()
      local key = (opts.fargs and opts.fargs[1]) or ""
      if key == "" then
        return maki.ui.flash(engine.release(nil)
          and "monitor: released watches" or "monitor: nothing to release")
      end
      if engine.release(key) then
        return maki.ui.flash("monitor: released " .. key)
      end
      maki.ui.flash("no such watch: " .. key)
    end)
  end,
})
