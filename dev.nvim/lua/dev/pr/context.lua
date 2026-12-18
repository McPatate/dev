local api = vim.api
local conn = require("dev.client")
local util = require("dev.pr.util")

local val = conn.val
local WARN = vim.log.levels.WARN

--- The contexts the daemon owns (a PR, or a branch whose PR does not exist yet, each a worktree of
--- the daemon's own clone) and the folders with a stored conversation. What is PR-related is
--- known by the daemon's list alone: never from the working directory or from a buffer's
--- repository.
local M = {}

--- The session options of a context's session: what is safe to restore in another directory.
M.SESSION_OPTIONS = "buffers,curdir,folds,tabpages,winsize"

--- The entries of the last `dev/contexts` or `dev/contexts/changed`, normalized, by path:
--- `{ kind = "pr"|"branch"|"local", path, repo?, branch?, number?, base?, state?, draft?, dirty?,
--- ahead?, behind?, error?, turns?, agent?, missing?, legacy? }`. `state` and `draft` are what the
--- daemon last saw of the PR, kept with the context.
local known = {}
--- The trees of named workspaces and the review checkouts, as entries of the same shape, by
--- path; set by `dev.workspace`, which the daemon lists them in.
local extra = {}
--- Those entries in the daemon's order; nil before the first answer.
local listed
--- Calls waiting for the `dev/contexts` in flight.
local loading

--- The last `dev/prs` answer (`{ prs, fetched, truncated? }`), its error, and whether one is asked.
local prs, prs_error, prs_asking
--- The id of the client whose connection the last `dev/prs` subscribed, once one was asked.
local prs_client
--- The callbacks of a `dev/prs` whose connection went before it was answered, for the next one.
local adrift = {}
--- The contexts the last `dev/contexts/changed` told, which every dev client carries.
local told

--- The directory the editor switched to last, and the one before.
local here, previous

--- Called with no argument when the PR list or the contexts change; set by the open picker.
M.on_list = nil

--- `owner/name#123` or a PR's URL as the daemon reads them; nil for anything else.
function M.reference(text)
  text = vim.trim(text or "")
  if text:match("^[%w%-]+/[%w%-_.]+#%d+$") or text:match("^%a+://[^/]+/[^/]+/[^/]+/pulls?/%d+") then
    return text
  end
  if text:match("^github%.com/[^/]+/[^/]+/pulls?/%d+") then
    return text
  end
end

--- The root that carries the requests the daemon answers whatever the root: the client of the
--- current context, else any running dev client, else one started for the current root.
local function transport()
  if here and conn.get(here) then
    return here
  end
  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    if not c:is_stopped() then
      return c.root_dir
    end
  end
  return here or conn.root()
end

--- Sends `method`, which ignores its root, through any dev client.
function M.request(method, params, cb, quiet)
  conn.request(transport(), method, params, cb, quiet)
end

--- The directory the editor is in: the one it switched to last, else its working directory.
function M.here()
  return here or vim.fs.normalize(vim.fn.getcwd(-1, -1))
end

--- The working directory is about to move within the workspace the editor is in (see
--- `dev.workspace.set_focus`): where the editor is, for its session and its pickers, stays.
function M.stay()
  here = M.here()
end

--- The working directory the editor moved to last: once it is deleted, nothing else tells
--- where it was.
local moved_to
api.nvim_create_autocmd("DirChanged", {
  group = api.nvim_create_augroup("dev.pr.context.cwd", { clear = true }),
  pattern = "global",
  callback = function()
    moved_to = vim.v.event.cwd
  end,
})

--- The nearest directory above `dir` that exists.
local function standing(dir)
  while dir ~= "" and not vim.uv.fs_stat(dir) do
    local up = vim.fs.dirname(dir)
    if up == dir then
      break
    end
    dir = up
  end
  return vim.uv.fs_stat(dir) and dir or vim.fs.normalize(vim.uv.os_homedir())
end

--- The trees `left` are no longer of a workspace. Of those whose directory is gone, the files
--- open without a change close, as do those under the directories `within` (the workspaces'
--- homes, the review checkouts) whose own directory is gone; and no working directory of the editor stays in a directory
--- that is gone, whoever removed it: each moves to the nearest one above that exists, which for
--- a tree dev made is its workspace's.
function M.settle(left, within)
  require("dev.review").trees_left(left)
  local gone = vim.tbl_filter(function(dir)
    return not vim.uv.fs_stat(dir)
  end, left)
  local function under(dirs, name)
    return vim.iter(dirs):any(function(dir)
      return conn.under(dir, name)
    end)
  end
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if
      conn.is_file_buf(buf)
      and not vim.bo[buf].modified
      and not require("dev.files").is(api.nvim_buf_get_name(buf))
    then
      local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
      -- Also what went without the workspaces saying so: a review checkout, a tree deleted by
      -- hand or by an agent. A file being made in a directory that is not there yet is told
      -- apart: its buffer is loaded and empty.
      local made = api.nvim_buf_is_loaded(buf)
        and api.nvim_buf_line_count(buf) == 1
        and api.nvim_buf_get_lines(buf, 0, 1, false)[1] == ""
      local orphan = within and not made and under(within, name) and not vim.uv.fs_stat(vim.fs.dirname(name))
      if under(gone, name) or orphan then
        pcall(api.nvim_buf_delete, buf, {})
      end
    end
  end
  local function dead(dir)
    return dir == "" or not vim.uv.fs_stat(dir)
  end
  for _, win in ipairs(api.nvim_list_wins()) do
    local dir = vim.fn.haslocaldir(win) == 1 and vim.fn.getcwd(win)
    if dir and dead(dir) then
      api.nvim_win_call(win, function()
        vim.cmd.lcd(vim.fn.fnameescape(standing(dir)))
      end)
    end
  end
  for _, tab in ipairs(api.nvim_list_tabpages()) do
    local nr = api.nvim_tabpage_get_number(tab)
    local dir = vim.fn.haslocaldir(-1, nr) == 1 and vim.fn.getcwd(-1, nr)
    if dir and dead(dir) then
      api.nvim_win_call(api.nvim_tabpage_get_win(tab), function()
        vim.cmd.tcd(vim.fn.fnameescape(standing(dir)))
      end)
    end
  end
  local dir = vim.fn.getcwd(-1, -1)
  if dead(dir) then
    local to = standing(dir ~= "" and dir or moved_to or here or "")
    api.nvim_set_current_dir(to)
    util.notify(("working directory → %s: the one the editor was in is gone"):format(util.tilde(to)))
  end
  if here and dead(here) then
    here = nil
  end
end

--- The entry of `path`, if the daemon listed it.
function M.get(path)
  return path and (known[path] or extra[path])
end

function M.set_extra(entries)
  extra = entries
end

--- The PR or branch context at `root`, if it is one.
function M.github(root)
  local c = M.get(root)
  return c and c.kind ~= "local" and c or nil
end

--- The PR number of the context at `root`, if it is one of a PR.
function M.number(root)
  local c = M.github(root)
  return c and c.number
end

--- The PR or branch context whose worktree holds the file `path`.
function M.of_file(path)
  for _, t in ipairs({ known, extra }) do
    for p, c in pairs(t) do
      if c.kind ~= "local" and path:sub(1, #p + 1) == p .. "/" then
        return c
      end
    end
  end
end

--- The context PR commands act on: the one the editor switched to, else that of the file of
--- the current buffer.
function M.current()
  local c = here and (M.github(require("dev.workspace").focus(conn.home(here))) or M.github(here))
  if c then
    return c
  end
  local buf = api.nvim_get_current_buf()
  if conn.is_file_buf(buf) then
    return M.of_file(vim.fs.normalize(api.nvim_buf_get_name(buf)))
  end
end

local function state_text(c)
  if c.state == "MERGED" then
    return "merged"
  elseif c.state == "CLOSED" then
    return "closed"
  elseif c.draft then
    return "draft"
  end
end

--- A short label of the context at `root`: `acme/widget#12` (with `draft`, `merged` or `closed`
--- when known), `acme/widget:branch` for a branch without a PR; nil for anything else.
function M.label(root)
  local c = M.github(root)
  if not c then
    return nil
  end
  if not c.number then
    return ("%s:%s"):format(c.repo, c.branch or "?")
  end
  local s = state_text(c)
  return ("%s#%d%s"):format(c.repo, c.number, s and " " .. s or "")
end

--- What the GitHub walk of the context at `root` is called: `PR #12`, or `branch → base`.
function M.walk_name(root)
  local c = M.github(root)
  if not c then
    return "PR"
  end
  if c.number then
    return ("PR #%d"):format(c.number)
  end
  return ("%s → %s"):format(c.branch or "?", c.base or "default branch")
end

local function describe(root)
  local label = M.label(root)
  return label and ("%s (%s)"):format(label, util.tilde(root)) or util.tilde(root)
end

local function same_repo(a, b)
  return a and b and a:lower() == b:lower()
end

--- The PR of the list that is context `c`'s.
function M.pr_of(c)
  for _, pr in ipairs(prs and val(prs.prs) or {}) do
    if pr.number == c.number and same_repo(pr.repo, c.repo) then
      return pr
    end
  end
end

local function redraw()
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
end

local function normalize(e)
  local c = {}
  for k, v in pairs(e) do
    c[k] = val(v)
  end
  c.path = vim.fs.normalize(c.path)
  return c
end

--- The state of a work tree, which `dev/contexts` alone carries.
local WORK_TREE = { "dirty", "ahead", "behind", "error" }

--- Takes in a context the daemon answered, keeping what it does not tell of what was known: the
--- PR's state, and the work tree's when `work_tree`.
local function take(e, work_tree)
  local c = normalize(e)
  local old = known[c.path]
  if old and old.number == c.number then
    if c.state == nil then
      c.state = old.state
    end
    if c.draft == nil then
      c.draft = old.draft
    end
    for _, k in ipairs(work_tree and WORK_TREE or {}) do
      if c[k] == nil then
        c[k] = old[k]
      end
    end
  end
  if c.number and c.draft == nil then
    local pr = M.pr_of(c)
    c.draft = pr and val(pr.draft) or nil
  end
  known[c.path] = c
  return c
end

local function list_changed()
  redraw()
  if M.on_list then
    M.on_list()
  end
end

--- Replaces the contexts with `entries`.
local function take_all(entries, work_tree)
  local fresh = {}
  listed = {}
  for _, e in ipairs(entries) do
    local c = take(e, work_tree)
    fresh[c.path] = c
    listed[#listed + 1] = c
  end
  known = fresh
  list_changed()
  require("dev.pr.threads").contexts_known()
end

--- Asks the daemon for its contexts (no network), then `cb(listed)`.
function M.load(cb)
  if loading then
    loading[#loading + 1] = cb
    return
  end
  loading = { cb }
  M.request("dev/contexts", vim.empty_dict(), function(err, r)
    local cbs = loading
    loading = nil
    if not err and r then
      take_all(val(r.contexts) or {}, false)
    end
    for _, f in ipairs(cbs) do
      f(listed)
    end
  end, true)
end

--- Loads the contexts once, for the labels; on the first dev client.
function M.ensure_loaded()
  if not listed and not loading then
    M.load()
  end
end

--- The last answers: the contexts (nil before any), the PR list (nil before any), its error.
function M.lists()
  return listed, prs, prs_error
end

local function take_prs(r)
  prs, prs_error = r, nil
  for _, c in pairs(known) do
    local pr = c.number and c.draft == nil and M.pr_of(c)
    if pr then
      c.draft = val(pr.draft)
    end
  end
end

--- Asks for the user's PRs across GitHub (the daemon's cache unless `refresh`), which also
--- subscribes to `dev/prs/changed`; then `cb()`. A call while one without `refresh` is in flight
--- waits for that one.
function M.fetch_prs(refresh, cb)
  if prs_asking and not refresh then
    prs_asking[#prs_asking + 1] = cb
    return
  end
  local waiting = { cb }
  prs_asking = waiting
  local root = transport()
  conn.request(root, "dev/prs", refresh and { refresh = true } or vim.empty_dict(), function(err, r)
    if waiting.adrift then
      return
    end
    if prs_asking == waiting then
      prs_asking = nil
    end
    if err then
      prs_error = err.message or vim.inspect(err)
    elseif r then
      take_prs(r)
    end
    list_changed()
    for _, f in ipairs(waiting) do
      f()
    end
  end, true)
  local carrier = conn.get(root)
  prs_client = carrier and carrier.id or prs_client
end

--- The id of the client whose connection carries the `dev/prs/changed` subscription, if any.
function M.prs_carrier()
  return prs_client
end

--- Whether a `dev/prs` is in flight.
function M.prs_asking()
  return prs_asking ~= nil
end

--- `dev/prs/changed`: the list as the poller fetched it.
function M.prs_changed(params)
  take_prs(params)
  list_changed()
end

--- `dev/contexts/changed`: the contexts as they are now (opened, removed, swept, become a PR, their
--- PR's state changed), from this editor or another. Their work trees' state is not told, a git
--- run each: it is kept from the last `dev/contexts`, which opening the picker asks for. Every dev
--- client carries it: the same list again is taken once.
function M.contexts_changed(params)
  local entries = val(params.contexts) or {}
  if vim.deep_equal(entries, told) then
    return
  end
  told = entries
  take_all(entries, true)
end

local function running(c)
  return c ~= nil and not c:is_stopped()
end

--- Asks for the PR list again, from the daemon's cache, when the connection that subscribed to
--- `dev/prs/changed` is gone and another client runs: the subscription lives with its connection.
local function resubscribe()
  if not prs_client or running(vim.lsp.get_client_by_id(prs_client)) then
    return
  end
  if not vim.iter(vim.lsp.get_clients({ name = "dev" })):any(running) then
    return
  end
  local waiting = adrift
  adrift = {}
  M.fetch_prs(false, function()
    for _, f in ipairs(waiting) do
      f()
    end
  end)
end

--- A dev client is initialized: the contexts are loaded unless they are, again when no other
--- client was connected (they may have changed meanwhile), and the PR list subscription renewed if
--- its connection is gone. `dev/contexts/changed` needs nothing: every client watches.
function M.client_ready(client)
  local others = vim.iter(vim.lsp.get_clients({ name = "dev" })):any(function(c)
    return c.id ~= client.id and running(c) and c.initialized
  end)
  if not listed or not others then
    if not loading then
      M.load()
    end
  end
  resubscribe()
end

--- A dev client exited: a `dev/prs` it carried is asked again, its callbacks with it.
function M.client_gone(id)
  if id ~= prs_client then
    return
  end
  if prs_asking then
    prs_asking.adrift = true
    vim.list_extend(adrift, prs_asking)
    prs_asking = nil
  end
  resubscribe()
end

local function has(list, x)
  return vim.tbl_contains(list or {}, x)
end

local unsaved

--- How long the PRs rewritten on GitHub are gathered before they are said, in one message: a
--- stack rebased there rewrites each of its PRs at once.
M.REWRITTEN_WITHIN = 1000
local rewrites, rewrites_due = {}, false

--- Says that the PR `label` was rewritten on GitHub, with the others rewritten with it.
local function rewritten(label)
  if not vim.tbl_contains(rewrites, label) then
    rewrites[#rewrites + 1] = label
  end
  if rewrites_due then
    return
  end
  rewrites_due = true
  vim.defer_fn(function()
    local labels = rewrites
    rewrites, rewrites_due = {}, false
    table.sort(labels)
    -- The repository is named once when it is the same.
    local repo = labels[1]:match("^(.-)#")
    for i = 2, #labels do
      if repo and labels[i]:sub(1, #repo + 1) == repo .. "#" then
        labels[i] = labels[i]:sub(#repo + 1)
      end
    end
    local text = #labels == 1
        and ("%s rewritten on GitHub, with commits here that were not pushed · P takes it"):format(labels[1])
      or ("%d PRs rewritten on GitHub, with commits here that were not pushed (%s) · P on each takes it"):format(
        #labels,
        table.concat(labels, ", ")
      )
    util.notify(text, WARN)
  end, M.REWRITTEN_WITHIN)
end

--- Takes the new commits of the PR checked out at `root` when they only add to the tree's and
--- nothing here is in their way: no unsaved buffer of the tree, no agent at work in it and,
--- which the daemon looks at, no uncommitted change nor commit of the tree's own. A head
--- rewritten on GitHub is taken too when all the tree has was pushed before, what it had kept
--- under a ref. Else `told()`, for the user to pull. The tree's line says it is behind either way.
local function follow(root, label, told)
  local checks = require("dev.pr.checks")
  -- An agent at work in the tree, or nobody knows where: its files are not moved under it.
  local home = conn.home(root)
  local at = require("dev.tree").sessions_at(home)
  local here = vim.iter(at[root] or {}):any(function(s)
    return s.working
  end)
  if #unsaved({ root }) > 0 or here or (next(at) == nil and require("dev.sessions").busy(home)) then
    checks.again(root)
    return told()
  end
  conn.request(root, "dev/pr/sync", { root = root }, function(err, res)
    local state = not err and res and val(res.state)
    checks.again(root)
    -- Rewritten there, with commits here that were never pushed: the user's to take.
    if state == "diverged" then
      return rewritten(label)
    end
    if state == "forwarded" then
      local n = val(res.commits) or 0
      util.notify(("%s: took %d new commit%s of the PR"):format(label, n, n == 1 and "" or "s"))
    elseif state == "reset" then
      util.notify(
        ("%s: follows its head on GitHub, rewritten there; what this tree had is kept at %s"):format(
          label,
          val(res.backup) or "?"
        )
      )
    elseif state ~= "current" and state ~= "ahead" then
      return told()
    end
    vim.cmd("checktime")
    -- The review is of what the PR is now: its files that changed are to view again.
    require("dev.review").context_changed(root)
  end, true)
end

--- `dev/context/changed`: what the poller saw of the PR of a context the editor is subscribed to.
--- A moved head is pulled when nothing here is in its way, else only told.
function M.changed(params)
  local root = vim.fs.normalize(params.root)
  local changes = val(params.changes) or {}
  local c = known[root]
  local before = c and M.label(root)
  if c then
    c.state = val(params.state) or c.state
    if val(params.draft) ~= nil then
      c.draft = val(params.draft)
    end
    if val(params.number) and c.number ~= val(params.number) then
      c.number, c.kind = val(params.number), "pr"
    end
  end
  if has(changes, "pr") then
    util.notify(("%s:%s is %s#%d now"):format(params.repo, c and c.branch or "?", params.repo, params.number or 0))
    require("dev.pr.threads").reset(root)
    M.load(function()
      require("dev.review").context_changed(root)
      redraw()
    end)
  end
  if has(changes, "head") then
    local head = val(params.head)
    local label = before or params.repo
    follow(root, label, function()
      util.notify(
        ("%s: new commits on the PR (head %s); pull them when you want them"):format(
          label,
          head and head:sub(1, 7) or "?"
        )
      )
    end)
  end
  if (has(changes, "state") or has(changes, "draft")) and c and M.label(root) ~= before then
    util.notify(("%s is %s now"):format(before, state_text(c) or "open"))
  end
  if has(changes, "threads") then
    require("dev.pr.threads").changed(root)
  end
  redraw()
end

--- `dev/clone/progress`: one progress message per repository, updated in place.
function M.clone_progress(params)
  local repo = params.repo or "?"
  local id = "dev.clone." .. repo
  if val(params.done) then
    local err = val(params.error)
    api.nvim_echo({ { err or ("cloned " .. repo) } }, err ~= nil, {
      id = id,
      kind = "progress",
      source = "dev",
      title = "dev clone",
      status = err and "failed" or "success",
      percent = 100,
      err = err ~= nil,
    })
    return
  end
  local percent = tonumber(val(params.percent)) or 0
  api.nvim_echo({ { ("cloning %s: %s %d%%"):format(repo, params.phase or "", percent) } }, false, {
    id = id,
    kind = "progress",
    source = "dev",
    title = "dev clone",
    status = "running",
    percent = percent,
  })
end

function M.session_file(root)
  return ("%s/dev/contexts/%s.vim"):format(vim.fn.stdpath("state"), (root:gsub("[/\\:]", "%%")))
end

--- The file buffers with unsaved changes, under one of `dirs` when given, as names to show.
function unsaved(dirs)
  local names = {}
  for _, buf in ipairs(api.nvim_list_bufs()) do
    local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
    if
      conn.is_file_buf(buf)
      and vim.bo[buf].modified
      and (not dirs or vim.iter(dirs):any(function(d)
        return conn.under(d, name)
      end))
    then
      names[#names + 1] = vim.fn.fnamemodify(name, ":~:.")
    end
  end
  return names
end

--- Says why nothing happens when file buffers (under `dirs`) have unsaved changes; true then.
local function refuse_unsaved(what, dirs)
  local names = unsaved(dirs)
  if #names == 0 then
    return false
  end
  util.notify(("%s: unsaved changes in %s; write or undo them first"):format(what, table.concat(names, ", ")), WARN)
  return true
end

local function save_session(root)
  local file = M.session_file(root)
  vim.fn.mkdir(vim.fs.dirname(file), "p")
  local options = vim.o.sessionoptions
  vim.o.sessionoptions = M.SESSION_OPTIONS
  -- With the files of the workspace's other trees, which are out of the buffer list meanwhile.
  local ok, err = pcall(require("dev.tabs").with_all, function()
    vim.cmd.mksession({ vim.fn.fnameescape(file), bang = true })
  end)
  vim.o.sessionoptions = options
  return ok, err
end

--- A session names every file that was open, those of other trees too: the ones whose directory
--- is gone since (a tree deleted) are closed, as `M.settle` does for an editor that was there.
local function drop_dead()
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if
      conn.is_file_buf(buf)
      and not vim.bo[buf].modified
      and not require("dev.files").is(api.nvim_buf_get_name(buf))
    then
      local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
      if not vim.uv.fs_stat(vim.fs.dirname(name)) then
        pcall(api.nvim_buf_delete, buf, {})
      end
    end
  end
end

--- Closes what a session must not keep: the panel, the review tree, the floats, the arguments.
local function bare()
  require("dev.panel").close()
  require("dev.tree").hide()
  for _, w in ipairs(api.nvim_list_wins()) do
    -- Closing one float can close others with it (a picker's preview).
    if api.nvim_win_is_valid(w) and api.nvim_win_get_config(w).relative ~= "" then
      pcall(api.nvim_win_close, w, false)
    end
  end
  -- Sessions keep the argument list, whose files would come back in every directory.
  vim.cmd("silent! %argdelete")
end

local function within(dir, root)
  return dir == root or conn.under(root, dir)
end

--- Stops the language servers rooted under `from` left without a buffer, but dev's own, which
--- carries the conversation, and those of `target` when it lies under `from`; returns how many.
local function stop_idle_servers(from, target)
  local n = 0
  for _, c in ipairs(vim.lsp.get_clients()) do
    local dir = c.root_dir and vim.fs.normalize(c.root_dir)
    if
      c.name ~= "dev"
      and dir
      and within(dir, from)
      and (within(from, target) or not within(dir, target))
      and next(c.attached_buffers) == nil
    then
      c:stop()
      n = n + 1
    end
  end
  return n
end

--- Switches the editor to `target` (a context, or a folder of a conversation) from the directory
--- it is in (`from` when given: that one's directory may be gone), as reopening a project where
--- it was left: refuses while a file buffer has unsaved changes; saves the session of the
--- directory left (the panel and floats closed first), makes `target` the working directory,
--- closes the file buffers left, restores the session of `target` if it has one (else an empty
--- window), and opens the panel again if it was open. False when refused.
function M.switch(target, from)
  -- One session per directory, however its path is spelled.
  target = vim.fs.normalize(vim.uv.fs_realpath(target) or target)
  from = from or M.here()
  if target == from then
    here = target
    -- The editor started there: what it left comes back when the workspace is picked; with
    -- nothing left, its conversation shows.
    if not M.resume() then
      if require("dev.landing").is_open() then
        local home = conn.home(target)
        conn.ensure(home)
        require("dev.panel").open(home)
      else
        util.notify("already in " .. describe(target))
      end
    end
    return true
  end
  if refuse_unsaved("not switching to " .. describe(target)) then
    return false
  end
  conn.pinned = nil
  local panel = require("dev.panel")
  local had_panel = panel.is_open()
  -- Within a workspace the conversation stays as it is: its view comes back where it was.
  local home = conn.home(target)
  local kept = had_panel and panel.root() == home and panel.key()
  if kept then
    require("dev.activity").leave(kept, panel.conv_of(panel.input_win()))
  end
  bare()
  -- A context removed under the editor has nothing left to come back to.
  local ok, err = true, nil
  if vim.uv.fs_stat(from) then
    ok, err = save_session(from)
  end
  if not ok then
    util.notify(
      ("not switching: the session of %s was not saved: %s"):format(describe(from), err),
      vim.log.levels.ERROR
    )
    if had_panel then
      panel.open(conn.root())
    end
    return false
  end
  vim.cmd("silent! tabonly")
  vim.cmd("silent! only")
  pcall(vim.cmd.enew)
  vim.cmd.cd(vim.fn.fnameescape(target))
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if conn.is_file_buf(buf) and conn.under(from, vim.fs.normalize(api.nvim_buf_get_name(buf))) then
      pcall(vim.cmd.bdelete, buf)
    end
  end
  here, previous = target, from
  require("dev.workspace").set_focus(home, target)
  local file = M.session_file(target)
  local restored = false
  if vim.uv.fs_stat(file) then
    local sourced, source_err = pcall(vim.cmd.source, vim.fn.fnameescape(file))
    if sourced then
      restored = true
    else
      util.notify("the session of " .. describe(target) .. " did not load fully: " .. source_err, WARN)
    end
    -- The session's own `cd` may have been an older path of the directory.
    vim.cmd.cd(vim.fn.fnameescape(target))
    drop_dead()
    require("dev.tabs").follow()
  end
  -- Nothing was open there: its page, as where the editor starts.
  if not restored and require("dev").opts.landing then
    require("dev.landing").show()
  end
  local threads = require("dev.pr.threads")
  threads.reset(target)
  if M.github(target) then
    -- Subscribed, the daemon polls the context's PR and tells what changes.
    conn.ensure(target)
    if M.number(target) then
      threads.fetch(target, false)
    end
  end
  if had_panel then
    conn.ensure(home)
    panel.open(home, kept and true)
  end
  require("dev.review").focus_changed(home)
  redraw()
  local message = ("now in %s · %s"):format(describe(target), restored and "session restored" or "new session")
  vim.schedule(function()
    local stopped = stop_idle_servers(from, target)
    if stopped > 0 then
      message = ("%s · stopped %d language server%s of %s"):format(
        message,
        stopped,
        stopped == 1 and "" or "s",
        M.label(from) or util.tilde(from)
      )
    end
    util.notify(message)
  end)
  return true
end

--- Marks the PR of context `c` (default: the current one) ready for review, or a draft again
--- when it is ready, once confirmed.
function M.ready(c)
  c = c or M.current()
  if not (c and c.number) then
    return util.notify(c and "this branch has no PR yet" or "not in a PR context: pick one with :DevPR")
  end
  local ready = c.draft ~= false
  local question = ready and ("dev: mark PR #%d ready for review? Its reviewers are told"):format(c.number)
    or ("dev: turn PR #%d back into a draft?"):format(c.number)
  util.confirm(question, ready and "mark ready" or "back to draft", function()
    conn.request(c.path, "dev/pr/ready", { root = c.path, ready = ready, confirm = true }, function(err)
      if err then
        local message = err.message or vim.inspect(err)
        if message:find("unknown method", 1, true) then
          message = "this daemon cannot mark a PR ready: update it and :DevRestart"
        end
        return util.notify(message, vim.log.levels.ERROR)
      end
      c.draft = not ready
      util.notify(("PR #%d is %s"):format(c.number, ready and "ready for review" or "a draft again"))
      require("dev.tree").refresh()
      redraw()
    end, true)
  end)
end

--- Marks the PR of the review tree's `node` ready for review, or a draft again, once
--- confirmed: its context's, or one of a stack the tree holds.
function M.ready_node(node)
  local number, root = node.link.pr, node.root or node.tree.path
  local ready = node.link.draft ~= false
  local question = ready and ("dev: mark PR #%d ready for review? Its reviewers are told"):format(number)
    or ("dev: turn PR #%d back into a draft?"):format(number)
  util.confirm(question, ready and "mark ready" or "back to draft", function()
    local params = { root = root, ready = ready, confirm = true, number = number, repo = node.repo }
    conn.request(root, "dev/pr/ready", params, function(err)
      if err then
        local message = err.message or vim.inspect(err)
        if message:find("unknown", 1, true) then
          message = "this daemon cannot mark this PR ready: update it and :DevRestart"
        end
        return util.notify(message, vim.log.levels.ERROR)
      end
      node.link.draft = not ready
      local c = M.github(root)
      if c and c.number == number then
        c.draft = not ready
      end
      util.notify(("PR #%d is %s"):format(number, ready and "ready for review" or "a draft again"))
      require("dev.pr.checks").fetch(node)
      require("dev.tree").refresh()
      redraw()
    end, true)
  end)
end

--- The tree the editor was in when it last exited with files open, by its workspace's home.
local function last_trees()
  local file = io.open(vim.fn.stdpath("state") .. "/dev/contexts/last.json", "r")
  if not file then
    return {}
  end
  local ok, trees = pcall(vim.json.decode, file:read("*a"))
  file:close()
  return ok and type(trees) == "table" and trees or {}
end

--- Keeps `dir` (nil for none) as the tree the editor left the workspace at `home` in.
local function keep_last(home, dir)
  local trees = last_trees()
  if trees[home] == dir then
    return
  end
  trees[home] = dir
  local path = vim.fn.stdpath("state") .. "/dev/contexts/last.json"
  vim.fn.mkdir(vim.fs.dirname(path), "p")
  local file = io.open(path, "w")
  if file then
    file:write(vim.json.encode(trees))
    file:close()
  end
end

--- As the editor exits in a workspace or a context: saves the session of its directory, with
--- whether the panel was open and which review was in use, for `M.resume` at the next start,
--- wherever in the workspace the editor starts then.
function M.keep()
  local dir = M.here()
  -- Killed by a signal, the buffers are gone already.
  if vim.v.dying > 0 or not ((conn.homes or {})[dir] or M.get(dir)) then
    return
  end
  -- Without a file open there is nothing to come back to: the next start shows its page.
  local files = vim.iter(api.nvim_list_bufs()):any(function(buf)
    return vim.bo[buf].buflisted and conn.is_file_buf(buf) and api.nvim_buf_get_name(buf) ~= ""
  end)
  local home = conn.home(dir)
  if not files then
    os.remove(M.session_file(dir))
    if last_trees()[home] == dir then
      keep_last(home, nil)
    end
    return
  end
  keep_last(home, dir)
  local left = {
    panel = require("dev.panel").is_open() or nil,
    review = require("dev.review").in_use(home),
  }
  bare()
  if save_session(dir) then
    local file = io.open(M.session_file(dir), "a")
    if file then
      file:write(("let g:dev_left = %s\n"):format(vim.fn.string(vim.json.encode(left))))
      file:close()
    end
  end
end

--- With nothing open yet (the landing page, or the empty buffer the editor started with), in a
--- directory `M.keep` saved the session of: restores it, the panel and the review in use with
--- it. The editor goes to the tree of the workspace it exited in, whichever of its trees it
--- started in: a workspace is opened in its own directory, left from the tree under review.
--- True when it did. Not to be called from an autocommand: the files it opens would be read
--- without theirs.
function M.resume()
  local dir = M.here()
  local buf = api.nvim_get_current_buf()
  local empty = vim.b[buf].dev_landing
    or (api.nvim_buf_get_name(buf) == "" and not vim.bo[buf].modified and api.nvim_buf_line_count(buf) == 1)
  if not empty then
    return false
  end
  local started = conn.home(dir)
  local last = last_trees()[started]
  if
    last
    and last ~= dir
    and conn.home(last) == started
    and vim.uv.fs_stat(last)
    and vim.uv.fs_stat(M.session_file(last))
  then
    dir, here = last, last
    vim.cmd.cd(vim.fn.fnameescape(dir))
    require("dev.workspace").set_focus(started, dir)
  end
  local file = M.session_file(dir)
  if not vim.uv.fs_stat(file) then
    return false
  end
  vim.g.dev_left = nil
  local sourced, err = pcall(vim.cmd.source, vim.fn.fnameescape(file))
  if not sourced then
    util.notify("the session of " .. util.tilde(dir) .. " did not load fully: " .. err, WARN)
  end
  vim.cmd.cd(vim.fn.fnameescape(dir))
  drop_dead()
  require("dev.tabs").follow()
  -- A session saved when the editor went to another tree says nothing of the panel: it shows.
  local decoded, left = pcall(vim.json.decode, vim.g.dev_left or '{"panel":true}')
  vim.g.dev_left = nil
  left = decoded and type(left) == "table" and left or {}
  local home = conn.home(dir)
  if type(left.review) == "table" then
    require("dev.review").set_in_use(home, left.review)
  end
  if left.panel then
    conn.ensure(home)
    require("dev.panel").open(home)
  end
  return true
end

--- What `spec` of `dev/context/open` names, for the messages.
local function spec_name(spec)
  if spec.ref then
    return spec.ref
  elseif spec.number then
    return ("%s#%d"):format(spec.repo, spec.number)
  end
  return ("%s:%s"):format(spec.repo, spec.branch)
end

--- Opens the context of `spec` (`{ ref }`, `{ repo, number }` or `{ repo, branch, base? }`),
--- which the daemon makes unless it exists (cloning the repository first if needed), then
--- switches to it; with `workspace` (a name), adds it to that workspace instead, as a tree or
--- to a tree's stack, and switches to that tree. `cb(context?)` after.
function M.open(spec, cb)
  cb = cb or function() end
  local name = spec_name(spec)
  if refuse_unsaved("not opening " .. name) then
    return cb()
  end
  util.notify(("opening %s…"):format(name))
  M.request("dev/context/open", spec, function(err, r)
    if err or not r then
      util.notify(("cannot open %s: %s"):format(name, err and err.message or "no answer"), vim.log.levels.ERROR)
      return cb()
    end
    if spec.workspace then
      -- A tree of the workspace, made or found: the list says what it is.
      local tree = vim.fs.normalize(r.tree)
      return require("dev.workspace").load(function()
        -- Where its files are: a tree made for it, or the one that had its branch already.
        util.notify(
          ("%s: %s tree %s of %s"):format(
            name,
            val(r.attached) and "in the" or "new",
            vim.fs.basename(tree),
            spec.workspace
          )
        )
        M.switch(tree)
        cb(M.get(tree))
      end)
    end
    local c = take(r)
    if listed and not vim.tbl_contains(listed, c) then
      listed[#listed + 1] = c
    end
    M.switch(c.path)
    -- Its state, for the picker.
    M.load()
    cb(c)
  end, true)
end

--- Stops the clients rooted under `dir`, which is gone.
local function stop_all_under(dir)
  for _, c in ipairs(vim.lsp.get_clients()) do
    local d = c.root_dir and vim.fs.normalize(c.root_dir)
    if d and within(d, dir) then
      c:stop()
    end
  end
end

local function removed(path)
  os.remove(M.session_file(path))
  require("dev.pr.threads").reset(path)
  stop_all_under(path)
  known[path] = nil
  if listed then
    listed = vim.tbl_filter(function(c)
      return c.path ~= path
    end, listed)
  end
end

--- Where the editor goes when the directory it is in is removed.
local function elsewhere(gone)
  if previous and previous ~= gone and not within(previous, gone) and vim.uv.fs_stat(previous) then
    return previous
  end
  return vim.fs.normalize(vim.uv.os_homedir())
end

--- What the messages call the context `c`.
local function name_of(c)
  return M.label(c.path) or util.tilde(c.path)
end

--- Removes the context `c` once confirmed; a refusal (uncommitted or unpushed work, a running
--- turn, an unsent review) is shown and can be overridden with two more confirmations. The
--- editor leaves the context once it is removed.
local function remove(c)
  local path, name = c.path, name_of(c)
  local function send(force)
    -- Leaving the context checks every buffer.
    local inside = within(M.here(), path)
    if refuse_unsaved("not removing " .. name, not inside and { path } or nil) then
      return
    end
    M.request("dev/context/remove", { root = path, force = force or nil }, function(err)
      if not err then
        if inside then
          M.switch(elsewhere(path), path)
        end
        removed(path)
        list_changed()
        return util.notify("removed the context of " .. name)
      end
      local message = err.message or vim.inspect(err)
      if force or not message:find("force", 1, true) then
        return util.notify(message, vim.log.levels.ERROR)
      end
      util.notify(message, WARN)
      local why = message:gsub("; remove it with force.*$", "")
      util.confirm(("dev: %s. Remove it anyway?"):format(why), "remove anyway", function()
        util.confirm(
          ("dev: really remove the context of %s and lose that? It cannot be undone"):format(name),
          "yes, lose it",
          function()
            send(true)
          end
        )
      end)
    end, true)
  end
  util.confirm(("dev: remove the context of %s (%s)?"):format(name, util.tilde(path)), "remove", function()
    send(false)
  end)
end

--- Whether the entry `c` can be removed with `dev/context/remove`.
local function removable(c)
  return c.kind ~= "local" or c.legacy
end

--- Removes the context named by `arg` (its path, or `owner/name#123`), else the current one,
--- else one picked.
function M.remove(arg)
  M.load(function(list)
    list = vim.tbl_filter(removable, list or {})
    local c
    if arg and arg ~= "" then
      local path = vim.fs.normalize(vim.fn.fnamemodify(arg, ":p")):gsub("/$", "")
      c = vim.iter(list):find(function(x)
        return x.path == path or (x.number and ("%s#%d"):format(x.repo, x.number):lower() == arg:lower())
      end)
      if not c then
        return util.notify(("there is no context %s"):format(arg), WARN)
      end
      return remove(c)
    end
    c = M.current() or (known[M.here()] and known[M.here()].legacy and known[M.here()])
    if c then
      return remove(c)
    end
    if #list == 0 then
      return util.notify("there is no context to remove")
    end
    require("dev.permission").select(list, {
      prompt = "dev context to remove> ",
      kind = "dev.pr.remove",
      format_item = function(x)
        return ("%s  %s"):format(x.legacy and "legacy" or name_of(x), util.tilde(x.path))
      end,
    }, function(x)
      if x then
        remove(x)
      end
    end)
  end)
end

--- Removes the contexts of merged or closed PRs that hold no work, and says what was kept.
function M.sweep()
  M.load(function(list)
    local dirs = vim.tbl_map(
      function(c)
        return c.path
      end,
      vim.tbl_filter(function(c)
        return c.kind == "pr"
      end, list or {})
    )
    if refuse_unsaved("not sweeping the PR contexts", dirs) then
      return
    end
    -- The directory of the current context may be gone after the sweep.
    local at = M.here()
    M.request("dev/context/sweep", vim.empty_dict(), function(err, s)
      if err or not s then
        return util.notify("sweep: " .. (err and err.message or "no answer"), vim.log.levels.ERROR)
      end
      local gone = val(s.removed) or {}
      local function ref(x)
        return ("%s#%d"):format(x.repo, x.number)
      end
      for _, x in ipairs(gone) do
        local path = vim.fs.normalize(x.path)
        if within(at, path) then
          M.switch(elsewhere(path), at)
        end
        removed(path)
      end
      list_changed()
      local lines = {
        #gone == 0 and "no context removed" or "removed the contexts of " .. table.concat(vim.tbl_map(ref, gone), ", "),
      }
      for _, k in ipairs(val(s.kept) or {}) do
        lines[#lines + 1] = ("kept %s: %s"):format(ref(k), k.reason)
      end
      util.notify(table.concat(lines, "\n"))
    end, true)
  end)
end

--- Fetches everything PR-related anew: the PR list from GitHub, the contexts, and the threads
--- of the current context.
function M.refresh()
  M.fetch_prs(true, function()
    if prs_error then
      util.notify("PRs: " .. prs_error, WARN)
    end
  end)
  M.load()
  local c = M.current()
  if c and c.number then
    require("dev.pr.threads").refresh(c.path)
  end
end

return M
