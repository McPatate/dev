--- The trees a workspace has on other hosts: those of the workspaces made for it there, and of
--- the one it was made for. The review tree lists them under their host, dimmed: their files
--- are not on this host. Asked for one of them, the editor says how to get to it from where the
--- user is.
local api = vim.api
local conn = require("dev.client")

local M = {}

local val = conn.val

--- By workspace home: `{ host, id, workspace, home, trees }[]`, `host` the name this host
--- gives the other one, `trees` as that one lists them.
local known = {}

--- How often the other hosts of a workspace are asked again when nothing says they changed, ms.
M.EVERY = 30000

local asked = {}

--- The trees of the workspace at `home` on the hosts reached now, as last listed.
function M.of(home)
  return known[home] or {}
end

local function request(method, params, cb)
  conn.request(require("dev.peers").local_root(), method, params, function(err, res)
    cb(not err and res or nil)
  end, true)
end

--- Asks the hosts the workspace at `home` has trees on for them, then `done()` if they are not
--- as last listed. A host that is not reached has none to show: its trees could not be opened.
function M.refresh(home, done)
  local w = require("dev.workspace").get(home)
  if not w or require("dev.peers").parse(home) then
    return
  end
  local related = {}
  for _, s in ipairs(type(w.satellites) == "table" and w.satellites or {}) do
    related[#related + 1] = { id = val(s.host), home = val(s.home) }
  end
  if type(w.of) == "table" and val(w.of.host) then
    related[#related + 1] = { id = val(w.of.host), home = val(w.of.home) }
  end
  local function take(groups)
    table.sort(groups, function(a, b)
      return a.host < b.host
    end)
    if not vim.deep_equal(groups, known[home] or {}) then
      known[home] = #groups > 0 and groups or nil
      if done then
        done()
      end
    end
  end
  if #related == 0 then
    return take({})
  end
  asked[home] = vim.uv.now()
  request("dev/peers", vim.empty_dict(), function(res)
    local by_id = {}
    for _, p in ipairs(res and val(res.peers) or {}) do
      if val(p.id) and p.state == "connected" then
        by_id[p.id] = p.name
      end
    end
    local groups, left = {}, 0
    for _, r in ipairs(related) do
      local name = by_id[r.id]
      if name then
        left = left + 1
        request("dev/workspaces", { host = name }, function(listed)
          for _, theirs in ipairs(listed and val(listed.workspaces) or {}) do
            if theirs.home == r.home and #(val(theirs.trees) or {}) > 0 then
              groups[#groups + 1] =
                { host = name, id = r.id, workspace = theirs.name, home = theirs.home, trees = theirs.trees }
            end
          end
          left = left - 1
          if left == 0 then
            take(groups)
          end
        end)
      end
    end
    if left == 0 then
      take(groups)
    end
  end)
end

--- `M.refresh`, unless the hosts were asked a short while ago.
function M.refresh_if_old(home, done)
  if not asked[home] or vim.uv.now() - asked[home] >= M.EVERY then
    M.refresh(home, done)
  end
end

local function quoted(text)
  return "'" .. text:gsub("'", [['\'']]) .. "'"
end

--- How to get to the workspace `g` (of `M.of`) from where the user is: `cb(why, command)`.
--- From an editor of this host, its peer is opened. From an editor run here over ssh (`dev peer
--- open`), the user is on another machine: its own editor when the trees are there, else the
--- peer as that machine names it.
function M.way(g, cb)
  local here = ("dev peer open %s %s"):format(g.host, g.workspace)
  local from = (vim.env.SSH_CONNECTION or ""):match("^%S+")
  if not from then
    return cb(("it is on %s: from a terminal of this host, run"):format(g.host), here)
  end
  request("dev/peers", vim.empty_dict(), function(res)
    local user
    for _, p in ipairs(res and val(res.peers) or {}) do
      local host = (p.url or ""):match("^%a+://%[?([^%]/]-)%]?:%d+") or (p.url or ""):match("^%a+://([^:/]+)")
      if host == from then
        user = p
      end
    end
    if not user then
      return cb(
        ("it is on %s, as this host names it: from the machine you are on, if it names it so, run"):format(g.host),
        here
      )
    end
    if val(user.id) == g.id then
      return cb(
        ("it is on %s, the machine you are on: leave this editor, then run there"):format(user.name),
        ("cd %s && nvim"):format(quoted(g.home))
      )
    end
    request("dev/peers", { host = user.name }, function(theirs)
      for _, p in ipairs(theirs and val(theirs.peers) or {}) do
        if val(p.id) == g.id then
          return cb(
            ("it is on %s: leave this editor, then on %s, the machine you are on, run"):format(p.name, user.name),
            ("dev peer open %s %s"):format(p.name, g.workspace)
          )
        end
      end
      cb(
        ("it is on %s, which %s, the machine you are on, has no peer for: add it there with `dev peer add`, then run"):format(
          g.host,
          user.name
        ),
        here
      )
    end)
  end)
end

local ns = api.nvim_create_namespace("dev.hosts")

--- Shows how to get to `what` (`#12`, a tree's name) of the workspace `g`: the command in a
--- float, where `c` copies it and `q` closes.
function M.show(g, what)
  M.way(g, function(why, command)
    local lines =
      { ("%s is not on this host"):format(what), why .. ":", "", "  " .. command, "", "c copies it · q closes" }
    local buf = api.nvim_create_buf(false, true)
    vim.bo[buf].buftype, vim.bo[buf].bufhidden, vim.bo[buf].swapfile = "nofile", "wipe", false
    api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    vim.bo[buf].modifiable = false
    api.nvim_buf_set_extmark(buf, ns, 0, 0, { end_col = #lines[1], hl_group = "Title" })
    api.nvim_buf_set_extmark(buf, ns, #lines - 1, 0, { end_col = #lines[#lines], hl_group = "Comment" })
    local width = 0
    for _, line in ipairs(lines) do
      width = math.max(width, vim.fn.strdisplaywidth(line))
    end
    width = math.min(width + 2, vim.o.columns - 8)
    local win = api.nvim_open_win(buf, true, {
      relative = "editor",
      row = math.floor((vim.o.lines - #lines) / 2) - 1,
      col = math.floor((vim.o.columns - width) / 2),
      width = width,
      height = #lines,
      border = vim.o.winborder == "" and "rounded" or nil,
      title = (" %s "):format(g.host),
      title_pos = "center",
    })
    api.nvim_set_option_value("wrap", true, { scope = "local", win = win })
    api.nvim_win_set_cursor(win, { 4, 2 })
    local function close()
      if api.nvim_win_is_valid(win) then
        api.nvim_win_close(win, true)
      end
    end
    vim.keymap.set("n", "c", function()
      vim.fn.setreg('"', command)
      pcall(vim.fn.setreg, "+", command)
      close()
      require("dev.pr.util").notify("copied: " .. command)
    end, { buffer = buf, nowait = true, desc = "dev: copy the command" })
    for _, lhs in ipairs({ "q", "<Esc>" }) do
      vim.keymap.set("n", lhs, close, { buffer = buf, nowait = true, desc = "dev: close" })
    end
    require("dev.pr.util").transient(win, close)
  end)
end

return M
