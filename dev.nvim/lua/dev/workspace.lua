local api = vim.api
local conn = require("dev.client")

--- The workspaces as the daemon lists them (`dev/workspaces`): each holds the conversations
--- (keyed by its home) and its git trees, each tree a stack of branches and their PRs. The
--- editor looks at one tree (or a PR of one) of the current workspace at a time: the focus,
--- which the review, the PR threads and the editor session follow; the conversation follows
--- the home alone.
local M = {}

local val = conn.val

--- The entries of the last answer, in the daemon's order (named first); nil before any.
local list
--- The entries by home.
local by_home = {}
--- Whether the daemon has workspaces: nil until it answered, false for an older one.
local supported
--- Calls waiting for the `dev/workspaces` in flight.
local loading
--- The review checkouts asked for, by path: `{ home, repo, number }`.
local checkouts = {}
--- The tree (or review checkout) looked at in each home.
local focus = {}

--- Called with no argument when the list changes; set by the open picker.
M.on_list = nil

local function norm(path)
  return path and vim.fs.normalize(path)
end

--- The state of a work tree, which `dev/workspaces/changed` does not carry; nor the review
--- counts, which come with `dev/roots`.
local WORK_TREE = { "branch", "head", "dirty", "ahead", "behind", "error", "review", "review_files" }

local function normalize(e, old)
  local w = {}
  for k, v in pairs(e) do
    w[k] = val(v)
  end
  w.home, w.cwd = norm(w.home), norm(w.cwd)
  local before = {}
  for _, t in ipairs(old and old.trees or {}) do
    before[t.path] = t
  end
  local trees = {}
  for i, t in ipairs(w.trees or {}) do
    local tree = {}
    for k, v in pairs(t) do
      tree[k] = val(v)
    end
    tree.path = norm(tree.path)
    tree.stack = vim.tbl_map(function(l)
      local link = {}
      for k, v in pairs(l) do
        link[k] = val(v)
      end
      return link
    end, tree.stack or {})
    local was = before[tree.path]
    for _, k in ipairs(was and WORK_TREE or {}) do
      if tree[k] == nil then
        tree[k] = was[k]
      end
    end
    trees[i] = tree
  end
  w.trees = trees
  w.sessions = type(w.sessions) == "table" and w.sessions or {}
  return w
end

--- Whether `w` is one the user named: its trees map to its home.
local function named(w)
  return w.kind == "made" or w.kind == "adopted"
end
M.named = named

--- The entry of `t`'s stack whose branch is checked out in it.
local function checked_out(t)
  for _, l in ipairs(t.stack or {}) do
    if l.branch == t.branch then
      return l
    end
  end
  if #(t.stack or {}) == 1 and not t.branch then
    return t.stack[1]
  end
end
M.checked_out = checked_out

--- What the rest of the plugin is told: the homes of the trees, and the PR or branch of the
--- trees of named workspaces as contexts are (the daemon lists those apart).
local function publish()
  local homes, extra = {}, {}
  for _, w in ipairs(list or {}) do
    if named(w) then
      homes[w.home] = w.home
      for _, t in ipairs(w.trees) do
        homes[t.path] = w.home
        local l = t.repo and checked_out(t)
        if l and t.path ~= w.home then
          extra[t.path] = {
            kind = l.pr and "pr" or "branch",
            path = t.path,
            repo = t.repo,
            branch = l.branch,
            base = l.base,
            number = l.pr,
            state = l.state,
            draft = l.draft,
          }
        end
      end
    end
  end
  for path, c in pairs(checkouts) do
    homes[path] = c.home ~= path and c.home or nil
    extra[path] = { kind = "pr", path = path, repo = c.repo, number = c.number, checkout = true }
  end
  conn.homes = homes
  require("dev.pr.context").set_extra(extra)
end

local function take_all(entries)
  local fresh, out = {}, {}
  for i, e in ipairs(entries) do
    local w = normalize(e, by_home[norm(val(e.home))])
    out[i], fresh[w.home] = w, w
  end
  local gone = {}
  for _, w in ipairs(list or {}) do
    for _, t in ipairs(w.trees) do
      gone[t.path] = true
    end
  end
  for _, w in ipairs(out) do
    for _, t in ipairs(w.trees) do
      gone[t.path] = nil
    end
  end
  local within = vim.tbl_keys(checkouts)
  for _, w in ipairs(list or {}) do
    within[#within + 1] = w.home
  end
  for _, w in ipairs(out) do
    within[#within + 1] = w.home
  end
  list, by_home = out, fresh
  require("dev.pr.context").settle(vim.tbl_keys(gone), within)
  -- The review checkouts made before this editor started.
  for _, w in ipairs(out) do
    for _, t in ipairs(w.trees) do
      for _, l in ipairs(t.stack or {}) do
        local path = val(l.checkout) and norm(l.checkout)
        if path and l.pr and t.repo and not checkouts[path] then
          checkouts[path] = { home = w.home, repo = t.repo, number = l.pr }
        end
      end
    end
  end
  publish()
  -- The trees are known, or no longer the same: the files listed are those of the one in use.
  require("dev.tabs").follow()
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
  local tree = package.loaded["dev.tree"]
  if tree then
    tree.refresh()
  end
  if M.on_list then
    M.on_list()
  end
end

--- Whether the daemon has workspaces: nil until known.
function M.supported()
  return supported
end

--- Says that the daemon has no workspaces when it has none; true when it has.
function M.can()
  if supported == false then
    require("dev.pr.util").notify("this daemon has no workspaces: update it and :DevRestart", vim.log.levels.WARN)
    return false
  end
  return true
end

--- Asks for the workspaces with the state of their trees (no network), then `cb(list)`.
function M.load(cb)
  if loading then
    loading[#loading + 1] = cb
    return
  end
  loading = { cb }
  require("dev.pr.context").request("dev/workspaces", vim.empty_dict(), function(err, r)
    local cbs = loading
    loading = nil
    if err and (err.message or ""):find("unknown method", 1, true) then
      supported = false
    elseif not err and r then
      supported = true
      take_all(val(r.workspaces) or {})
    end
    for _, f in ipairs(cbs) do
      if f then
        f(list)
      end
    end
  end, true)
end

--- Loads the workspaces once, for the labels and the homes of the trees.
function M.ensure_loaded()
  if supported == nil and not loading then
    M.load()
  end
end

--- `dev/workspaces/changed`: the workspaces as they are, without the state of their trees.
function M.changed(params)
  supported = true
  take_all(val(params.workspaces) or {})
end

--- The entries of the last answer; nil before any.
function M.list()
  return list
end

--- The workspace whose home is `home`.
function M.get(home)
  return home and by_home[home]
end

--- The workspace whose home or tree `path` is.
function M.of(path)
  path = path and conn.home(path)
  return path and by_home[path]
end

--- Whether the file `path` lies in the workspace at `home`: under its home or one of its trees.
function M.holds(home, path)
  if conn.under(home, path) then
    return true
  end
  local w = by_home[home]
  return w ~= nil and M.tree_at(w, path) ~= nil
end

--- `path` as the agents of the workspace at `home` read it: relative to where they work, else
--- whole.
function M.agent_path(home, path)
  local w = by_home[home]
  local cwd = w and w.cwd or home
  return conn.under(cwd, path) and path:sub(#cwd + 2) or path
end

--- The tree of workspace `w` holding `path`, the innermost.
function M.tree_at(w, path)
  local best
  for _, t in ipairs(w and w.trees or {}) do
    if (path == t.path or conn.under(t.path, path)) and (not best or #t.path > #best.path) then
      best = t
    end
  end
  return best
end

--- The trees of the workspace at `home`; the home alone when it is no listed workspace.
function M.trees(home)
  local w = by_home[home]
  if w and #w.trees > 0 then
    return w.trees
  end
  return { { path = home, stack = {} } }
end

--- The tree (or review checkout) the editor looks at in the workspace at `home`: the one it
--- switched to, else that of the current buffer, else the first tree, else the home.
function M.focus(home)
  if focus[home] then
    return focus[home]
  end
  local buf = api.nvim_get_current_buf()
  if conn.is_file_buf(buf) and conn.root(buf) == home then
    local tree = conn.tree(buf)
    -- In a workspace of a peer, the file open may be one of this host.
    local peers = require("dev.peers")
    if not peers.parse(home) or peers.parse(tree) then
      return tree
    end
  end
  local w = by_home[home]
  local first = w and (vim.iter(w.trees):find(function(t)
    return t.cwd
  end) or w.trees[1])
  return first and first.path or home
end

--- The tree the editor switched to in the workspace at `home`, if it did.
function M.focused(home)
  return focus[home]
end

--- The editor looks at the tree at `path` in the workspace at `home`: picked there, it is its
--- working directory too, so that what goes by it (file pickers, git tools, a new file) acts on
--- the tree under review and not on another checkout of the workspace. No buffer is closed.
function M.set_focus(home, path)
  local was = focus[home]
  focus[home] = path
  if
    path == was
    or type(path) ~= "string"
    or require("dev.peers").parse(path)
    or vim.fn.isdirectory(path) == 0
    or conn.home(path) ~= home
  then
    return
  end
  local context = require("dev.pr.context")
  local cwd = vim.fs.normalize(vim.uv.fs_realpath(vim.fn.getcwd(-1, -1)) or vim.fn.getcwd(-1, -1))
  -- Only from a directory of that workspace: elsewhere the user is at something else.
  if cwd == path or conn.home(cwd) ~= home then
    return
  end
  context.stay()
  vim.cmd.cd(vim.fn.fnameescape(path))
  vim.notify(("dev: working directory → %s"):format(vim.fn.fnamemodify(path, ":~")))
end

--- What the editor calls the tree at `path`: its directory's name, `safetensors`.
function M.tree_name(path)
  return vim.fs.basename(path)
end

--- What waits for review in the tree at `path`, as last listed: hunks, files; nil when unknown.
function M.tree_review(path)
  for _, w in ipairs(list or {}) do
    for _, t in ipairs(w.trees) do
      if t.path == path then
        return tonumber(t.review), tonumber(t.review_files)
      end
    end
  end
end

--- Takes the review counts of the trees of the workspace at `home` from its `dev/roots` entry:
--- `trees` (`{ path, review, review_files }[]`) for a workspace of several trees, else its
--- `review` and `review_files`; a workspace absent from `dev/roots` has 0 everywhere. Whether a
--- count changed.
function M.set_counts(home, trees, review, files)
  local w = by_home[home]
  if not w then
    return false
  end
  local by = {}
  for _, t in ipairs(trees or {}) do
    by[norm(val(t.path))] = t
  end
  local changed = false
  for _, t in ipairs(w.trees) do
    local c = by[t.path]
    local r, f = 0, 0
    if c then
      r, f = tonumber(val(c.review)) or 0, tonumber(val(c.review_files)) or 0
    elseif not trees and t.path == home then
      r, f = review or 0, files or 0
    end
    if r ~= tonumber(t.review) or f ~= tonumber(t.review_files) then
      t.review, t.review_files, changed = r, f, true
    end
  end
  return changed
end

--- Remembers the review checkout at `path` of PR `repo#number`, reviewed from `home`.
function M.add_checkout(path, home, repo, number)
  checkouts[path] = { home = home, repo = repo, number = number }
  publish()
end

function M.checkout_of(repo, number)
  for path, c in pairs(checkouts) do
    if c.repo:lower() == repo:lower() and c.number == number then
      return path
    end
  end
end

--- Releases the review checkouts of `home` but those in `keep` (a set of paths): they are no
--- longer shown.
function M.release_checkouts(home, keep)
  local any = false
  for path, c in pairs(checkouts) do
    if c.home == home and not keep[path] then
      any = true
      checkouts[path] = nil
      require("dev.pr.context").request("dev/pr/release", { path = path }, nil, true)
    end
  end
  if any then
    publish()
  end
end

--- The files left to review in the workspace at `home`, and whether it has a PR or branch.
function M.summary(home)
  local files, prs = 0, false
  for _, t in ipairs(M.trees(home)) do
    files = files + (tonumber(t.review_files) or 0)
    prs = prs or #(t.stack or {}) > 0
  end
  if not by_home[home] then
    local st = conn.states[home]
    files = st and st.files or 0
    prs = require("dev.pr.context").github(home) ~= nil
  end
  return files, prs
end

local function state_text(l)
  if l.state == "MERGED" then
    return "merged"
  elseif l.state == "CLOSED" then
    return "closed"
  elseif l.draft then
    return "draft"
  end
end
M.state_text = state_text

--- A short label of a link of a stack: `#412 draft`, or `branch → base` before its PR.
function M.link_label(l)
  if l.pr then
    local s = state_text(l)
    return ("#%d%s"):format(l.pr, s and " " .. s or "")
  end
  return ("%s → %s"):format(l.branch, l.base or "default branch")
end

--- What the branch `t` was cut from on another host did since, when it did something: `base
--- moved on home · 3 behind`.
function M.base_moved(t)
  local o = type(t.origin) == "table" and t.origin or nil
  if not o then
    return nil
  end
  local host = val(o.host)
  local on = host and " on " .. host or ""
  if val(o.gone) then
    return ("base %s gone%s"):format(o.branch, on)
  end
  local behind = tonumber(val(o.behind))
  if val(o.rewritten) then
    return ("base rewritten%s"):format(on)
  end
  if behind and behind > 0 then
    return ("base moved%s · %d behind"):format(on, behind)
  end
  return nil
end

--- Rebases the tree `t` onto the head of the branch it was cut from on another host.
function M.rebase(t)
  local util = require("dev.pr.util")
  local o = t.origin
  local host = val(o.host) or "its host"
  util.notify(("rebasing %s onto %s of %s…"):format(t.branch or M.tree_name(t.path), o.branch, host))
  require("dev.pr.context").request("dev/tree/rebase", { path = t.path }, function(err, res)
    if err then
      return util.notify(err.message or vim.inspect(err), vim.log.levels.WARN)
    end
    local n = tonumber(val(res.rebased)) or 0
    if n == 0 and val(res.head) == val(o.start) then
      return util.notify(("%s of %s has not moved"):format(o.branch, host))
    end
    util.notify(("%d commit%s now on top of %s of %s"):format(n, n == 1 and "" or "s", o.branch, host))
    vim.cmd("checktime")
    M.load()
  end, true)
end

--- The state of a work tree as marks: `[dirty] [↑2]`.
function M.marks(t)
  local marks = {}
  if t.error then
    marks[#marks + 1] = "[" .. require("dev.pr.util").first_line(t.error, 40) .. "]"
  end
  if t.missing then
    marks[#marks + 1] = "[missing]"
  end
  if t.dirty then
    marks[#marks + 1] = "[dirty]"
  end
  if (tonumber(t.ahead) or 0) > 0 then
    marks[#marks + 1] = ("[↑%d]"):format(t.ahead)
  end
  if (tonumber(t.behind) or 0) > 0 then
    marks[#marks + 1] = ("[↓%d]"):format(t.behind)
  end
  local base = M.base_moved(t)
  if base then
    marks[#marks + 1] = "[" .. base .. "]"
  end
  return marks
end

return M
