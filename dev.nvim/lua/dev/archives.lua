--- The archives: what the sessions of this host's daemon left when they were deleted or reset,
--- with their workspace or alone, and at each compaction. One is read in an editor window, or a
--- new session of the workspace goes on from it.
local M = {}

local api = vim.api
local conn = require("dev.client")
local sessions = require("dev.sessions")

--- By `root\tsession`: the conversation key of the archive shown.
local shown = {}

--- `20261217T191045Z` as `2026-12-17 19:10`.
local function stamped(stamp)
  local y, m, d, h, min = (stamp or ""):match("^(%d%d%d%d)(%d%d)(%d%d)T(%d%d)(%d%d)")
  return y and ("%s-%s-%s %s:%s"):format(y, m, d, h, min) or (stamp or "")
end

local function label(a)
  local live = conn.val(a.live)
  local session = live and live ~= a.session and ("%s (%s)"):format(a.session, live) or a.session
  return ("%s of %s"):format(session, vim.fn.fnamemodify(a.root, ":~"))
end

--- One line for the archive `a`: when, the session, its workspace, its first prompt.
function M.describe(a)
  local title = (conn.val(a.title) or ""):gsub("%s+", " ")
  if vim.fn.strchars(title) > 80 then
    title = vim.fn.strcharpart(title, 0, 79) .. "…"
  end
  return ("%s  %s  %s"):format(stamped(a.last), label(a), title)
end

--- Shows the archive `a` in an editor window, as the panel shows a conversation; `root` is
--- the workspace the editor is in.
function M.read(root, a)
  local activity = require("dev.activity")
  local id = ("%s\t%s"):format(a.root, a.session)
  local key = shown[id]
  if key and api.nvim_buf_is_loaded(activity.buf(key)) and vim.b[activity.buf(key)].dev_archive then
    return require("dev.panel").show_in_editor(activity.buf(key))
  end
  conn.request(root, "dev/archive/read", { root = a.root, session = a.session }, function(err, result)
    if err then
      return
    end
    key = sessions.detached(a.root)
    shown[id] = key
    local buf = activity.buf(key)
    -- A buffer of the editor, not of the panel: the panel's guard leaves it where it is shown.
    vim.b[buf].dev_panel, vim.b[buf].dev_root, vim.b[buf].dev_conv = nil, nil, nil
    vim.b[buf].dev_archive = true
    local name = ("dev://archive%s#%s"):format(a.root, a.session)
    activity.free_name(name, buf)
    api.nvim_buf_set_name(buf, name)
    vim.bo[buf].bufhidden = "wipe"
    pcall(vim.keymap.del, "n", "<C-o>", { buf = buf })
    -- Back to what the window showed: `:bwipeout` would close the window with it.
    vim.keymap.set("n", "q", function()
      local alt = vim.fn.bufnr("#")
      if alt > 0 and alt ~= buf and api.nvim_buf_is_loaded(alt) then
        api.nvim_win_set_buf(0, alt)
      else
        vim.cmd("enew")
      end
    end, { buf = buf, desc = "dev: close the archive" })
    api.nvim_create_autocmd("BufWipeout", {
      buf = buf,
      once = true,
      callback = function()
        shown[id] = nil
        vim.schedule(function()
          activity.drop(key)
        end)
      end,
    })
    local events = result.events or {}
    if conn.val(result.earlier) then
      table.insert(events, 1, {
        kind = "note",
        text = "the end of a longer conversation: older archives are not shown",
      })
    end
    activity.rebuild(key, events)
    require("dev.panel").show_in_editor(buf)
    api.nvim_win_set_cursor(0, { api.nvim_buf_line_count(buf), 0 })
  end)
end

--- Makes a session of `root` that goes on from the archive `a`, and shows it.
function M.revive(root, a)
  sessions.call(
    root,
    "dev/session/create",
    { mode = "archive", from = a.root, source = a.session },
    "go on from an archive",
    function(err, entry)
      if not err then
        sessions.made(root, entry)
      end
    end
  )
end

--- The archives of this host's daemon, the latest first: one is read, or gone on from in a new
--- session of `root`.
function M.pick(root)
  conn.request(root, "dev/archives", {}, function(err, result)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon cannot list its archives: update it and :DevRestart"
      end
      return conn.notify_error(message)
    end
    local archives = result.archives or {}
    if #archives == 0 then
      return vim.notify("dev: no archived conversation", vim.log.levels.INFO)
    end
    sessions.choose(archives, {
      prompt = "dev archive> ",
      kind = "dev.session.archive",
      format_item = M.describe,
    }, function(a)
      if not a then
        return
      end
      local actions = {
        { read = true, text = "read it" },
        { text = ("go on from it in a new session of %s"):format(vim.fn.fnamemodify(root, ":~")) },
      }
      sessions.choose(actions, {
        prompt = ("%s> "):format(label(a)),
        kind = "dev.session.archived",
        format_item = function(action)
          return action.text
        end,
      }, function(action)
        if not action then
          return
        elseif action.read then
          M.read(root, a)
        else
          M.revive(root, a)
        end
      end)
    end)
  end, true)
end

return M
