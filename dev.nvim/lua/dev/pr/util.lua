local M = {}

function M.notify(msg, level)
  vim.notify("dev: " .. msg, level)
end

--- Runs git in `dir`; calls `cb(stdout)` on the main loop, `cb(nil, stderr)` when it fails.
function M.git(dir, args, cb)
  local cmd = { "git", "-C", dir, "--no-pager" }
  vim.list_extend(cmd, args)
  vim.system(
    cmd,
    { text = true },
    vim.schedule_wrap(function(r)
      if r.code == 0 then
        cb(r.stdout)
      else
        cb(nil, vim.trim(r.stderr or ""))
      end
    end)
  )
end

--- Asks `question`, answered `yes` or "cancel"; calls `cb()` on `yes` only.
function M.confirm(question, yes, cb)
  require("dev.permission").select({ yes, "cancel" }, { prompt = question, kind = "dev.confirm" }, function(choice)
    if choice == yes then
      cb()
    end
  end)
end

--- Closes the float `win` (by `close`, else as a window) once the cursor is in a window that is
--- no float: left behind, it stays over the text, away from the keys that close it. A float
--- opened from it (a reply, a question) leaves it open.
function M.transient(win, close)
  local group = vim.api.nvim_create_augroup("dev.float." .. win, { clear = true })
  vim.api.nvim_create_autocmd("WinEnter", {
    group = group,
    callback = function()
      vim.schedule(function()
        local current = vim.api.nvim_get_current_win()
        local open = vim.api.nvim_win_is_valid(win)
        if open and (current == win or vim.api.nvim_win_get_config(current).relative ~= "") then
          return
        end
        pcall(vim.api.nvim_del_augroup_by_id, group)
        if open then
          if close then
            close()
          else
            pcall(vim.api.nvim_win_close, win, true)
          end
        end
      end)
    end,
  })
end

--- `path` with the home directory as `~`.
function M.tilde(path)
  return vim.fn.fnamemodify(path, ":~")
end

--- The first line of `text`, cut to `width` characters.
function M.first_line(text, width)
  local line = vim.trim(((text or ""):match("^%s*([^\n]*)")) or "")
  width = width or 60
  if vim.fn.strchars(line) > width then
    line = vim.fn.strcharpart(line, 0, width - 1) .. "…"
  end
  return line
end

--- `text` split into lines, without the empty line after a final newline.
function M.lines(text)
  local lines = vim.split(text or "", "\n", { plain = true })
  if #lines > 1 and lines[#lines] == "" then
    lines[#lines] = nil
  end
  return lines
end

--- How long ago the ISO 8601 UTC time `iso` was, e.g. `3 h ago`.
function M.ago(iso)
  local y, mo, d, h, mi, s = tostring(iso or ""):match("^(%d+)-(%d+)-(%d+)T(%d+):(%d+):(%d+)")
  if not y then
    return iso and tostring(iso) or ""
  end
  local now = os.time()
  -- `os.time` reads the fields as local time.
  local offset = now - os.time(os.date("!*t", now) --[[@as osdateparam]])
  local fields = { year = y, month = mo, day = d, hour = h, min = mi, sec = s }
  for k, v in pairs(fields) do
    fields[k] = tonumber(v)
  end
  local t = os.time(fields) + offset
  local secs = now - t
  if secs < 60 then
    return "just now"
  elseif secs < 3600 then
    return ("%d min ago"):format(math.floor(secs / 60))
  elseif secs < 86400 then
    return ("%d h ago"):format(math.floor(secs / 3600))
  elseif secs < 30 * 86400 then
    local days = math.floor(secs / 86400)
    return ("%d day%s ago"):format(days, days == 1 and "" or "s")
  end
  return ("%s-%s-%s"):format(y, mo, d)
end

return M
