-- PR handlers of the fake dev-ls, for tests/pr_test.lua. GitHub and the daemon's contexts are a
-- JSON file at $DEV_FAKE_PR that the test writes and the fake of every root reads and updates:
-- `{ clone, worktrees, contexts, locals, prs, prs_error?, fetched, closed = { [ref] = pr },
-- cloned = { [repo] = true }, number, url, viewer, threads, pending, body?, next, next_pr,
-- diff = { [path] = { first, last } }, remove_refusal?, sweep?, submit_error?, create_error? }`.
-- A context is `{ path, repo, branch, number?, base, state?, draft?, dirty?, ahead?, behind? }`.
-- `clone` is a real repository whose branches the contexts check out as worktrees under
-- `worktrees`. Without the file, there is no context and no PR.

local function load()
  local f = vim.env.DEV_FAKE_PR and io.open(vim.env.DEV_FAKE_PR, "r")
  if not f then
    return nil
  end
  local s = vim.json.decode(f:read("*a"))
  f:close()
  return s
end

-- Atomic: the fakes of other roots read it meanwhile.
local function save(s)
  local tmp = vim.env.DEV_FAKE_PR .. "." .. vim.uv.os_getpid()
  local f = assert(io.open(tmp, "w"))
  f:write(vim.json.encode(s))
  f:close()
  assert(os.rename(tmp, vim.env.DEV_FAKE_PR))
end

-- The fake of each root is a process of its own, and the test writes the file too: what reads
-- it to write it back holds this lock meanwhile, or a change made in between would be lost.
local function lock()
  local dir = vim.env.DEV_FAKE_PR .. ".lock"
  for _ = 1, 5000 do
    if vim.uv.fs_mkdir(dir, 448) then
      return
    end
    vim.uv.sleep(1)
  end
  -- Left by a fake that was killed: taken over.
end

local function unlock()
  vim.uv.fs_rmdir(vim.env.DEV_FAKE_PR .. ".lock")
end

local function find(list, fn)
  for i, x in ipairs(list or {}) do
    if fn(x) then
      return x, i
    end
  end
end

local function by_path(path)
  return function(c)
    return c.path == path
  end
end

local function pr_ref(repo, number)
  return function(x)
    return x.repo:lower() == repo:lower() and x.number == number
  end
end

local function entry(c)
  return {
    kind = c.number and "pr" or "branch",
    path = c.path,
    repo = c.repo,
    branch = c.branch,
    number = c.number,
    base = c.base,
    state = c.number and c.state or nil,
    draft = c.number and c.draft,
  }
end

local handlers = {}

local function decorated(s)
  for _, pr in ipairs(s.prs) do
    local c = find(s.contexts, pr_ref(pr.repo, pr.number))
    pr.context = c and c.path or nil
  end
  return { prs = s.prs, fetched = s.fetched }
end

handlers["dev/prs"] = function(s, p, notify)
  if s.prs_error then
    return nil, s.prs_error
  end
  if p.refresh and s.refreshed then
    s.prs = s.refreshed
    s.refreshed = nil
    notify("dev/prs/changed", decorated(s))
  end
  return decorated(s)
end

handlers["dev/contexts"] = function(s)
  local out = {}
  for _, c in ipairs(s.contexts) do
    local e = entry(c)
    e.dirty, e.ahead, e.behind = c.dirty or false, c.ahead or 0, c.behind or 0
    out[#out + 1] = e
  end
  vim.list_extend(out, s.locals or {})
  return { contexts = out }
end

local function add_worktree(s, path, branch, base)
  local cmd = { "git", "-C", s.clone, "worktree", "add", "-q" }
  if base then
    vim.list_extend(cmd, { "-b", branch, path, base })
  else
    vim.list_extend(cmd, { path, branch })
  end
  local r = vim.system(cmd, { text = true }):wait()
  return r.code == 0, r.stderr
end

local function clone(s, repo, notify)
  s.cloned = s.cloned or {}
  if s.cloned[repo] then
    return
  end
  s.cloned[repo] = true
  notify("dev/clone/progress", { repo = repo, phase = "Receiving objects", percent = 40 })
  notify("dev/clone/progress", { repo = repo, phase = "Receiving objects", percent = 100 })
  notify("dev/clone/progress", { repo = repo, done = true })
end

-- The workspaces (`s.workspaces`, the entries `dev/workspaces` answers): without them the fake is
-- a daemon of before workspaces. `s.add_tree` is what adding a PR or branch to one answers
-- (`{ tree, attached }`), `s.checkout` what `dev/pr/checkout` does (`{ path, checkout }`).
local function workspaces_changed(s, notify)
  notify("dev/workspaces/changed", { workspaces = s.workspaces })
end

local function workspace(s, key)
  return find(s.workspaces, function(w)
    return w.name == key or w.home == key
  end)
end

handlers["dev/workspaces"] = function(s)
  if not s.workspaces then
    return nil, "unknown method dev/workspaces"
  end
  return { workspaces = s.workspaces }
end

handlers["dev/workspace/satellite"] = function()
  return vim.empty_dict()
end

handlers["dev/workspace/create"] = function(s, p, notify)
  if workspace(s, p.name) then
    return nil, ("a workspace is named %s already"):format(p.name)
  end
  local home = s.homes .. "/" .. p.name
  vim.fn.mkdir(home, "p")
  local w = { name = p.name, home = home, kind = "made", cwd = home, sessions = { count = 0 }, trees = {} }
  table.insert(s.workspaces, 1, w)
  workspaces_changed(s, notify)
  if p.adopt_children then
    return vim.tbl_extend(
      "force",
      w,
      { skipped = { { path = p.adopt .. "/notes", reason = "not a git working tree" } } }
    )
  end
  return w
end

handlers["dev/workspace/addTree"] = function(s, p, notify)
  local w = workspace(s, p.workspace)
  if not w then
    return nil, "there is no workspace " .. p.workspace
  end
  w.trees[#w.trees + 1] = { path = p.path, kind = "clone", linked = true, review = 0, review_files = 0, stack = {} }
  workspaces_changed(s, notify)
  return { workspace = w.home, tree = p.path, attached = true }
end

handlers["dev/workspace/rename"] = function(s, p, notify)
  local w = workspace(s, p.workspace)
  w.name, w.kind = p.name, w.kind == "made" and "made" or "adopted"
  workspaces_changed(s, notify)
  return w
end

handlers["dev/workspace/delete"] = function(s, p, notify)
  if not p.confirm then
    return nil, "deleting the workspace loses its sessions: ask the user, then send confirm: true"
  end
  local _, i = workspace(s, p.workspace)
  if s.delete_refusal and not p.force then
    return nil, s.delete_refusal
  end
  table.remove(s.workspaces, i)
  workspaces_changed(s, notify)
  return vim.empty_dict()
end

handlers["dev/workspace/removeTree"] = function(s, p, notify)
  for _, w in ipairs(s.workspaces) do
    local _, i = find(w.trees, by_path(p.path))
    if i then
      table.remove(w.trees, i)
      workspaces_changed(s, notify)
      return vim.empty_dict()
    end
  end
  return nil, p.path .. " is no tree of a named workspace"
end

handlers["dev/pr/checkout"] = function(s)
  return s.checkout
end

handlers["dev/pr/release"] = function()
  return vim.empty_dict()
end

handlers["dev/context/open"] = function(s, p, notify)
  if p.workspace then
    local w = workspace(s, p.workspace)
    if not w then
      return nil, "there is no workspace " .. p.workspace
    end
    return { workspace = w.home, tree = s.add_tree.tree, attached = s.add_tree.attached }
  end
  local repo, number = p.repo, p.number
  if p.ref then
    repo, number = p.ref:match("^([^#]+)#(%d+)$")
    if not repo then
      repo, number = p.ref:match("^https://github%.com/([^/]+/[^/]+)/pull/(%d+)")
    end
    if not repo then
      return nil, p.ref .. " is no PR reference: give owner/name#123 or the PR's URL"
    end
    number = tonumber(number)
  end
  if number then
    local c = find(s.contexts, pr_ref(repo, number))
    if c then
      return entry(c)
    end
    local pr = find(s.prs, pr_ref(repo, number)) or (s.closed or {})[("%s#%d"):format(repo, number)]
    if not pr then
      return nil, ("GraphQL: Could not resolve to a PullRequest with the number of %d."):format(number)
    end
    clone(s, repo, notify)
    local path = ("%s/%s/pr-%d"):format(s.worktrees, repo, number)
    local ok, err = add_worktree(s, path, pr.branch)
    if not ok then
      return nil, err
    end
    c = {
      path = path,
      repo = repo,
      branch = pr.branch,
      number = number,
      base = pr.base,
      state = pr.state or "OPEN",
      draft = pr.draft,
    }
    table.insert(s.contexts, c)
    return entry(c)
  end
  local c = find(s.contexts, function(x)
    return x.repo == repo and x.branch == p.branch
  end)
  if c then
    return entry(c)
  end
  clone(s, repo, notify)
  local path = ("%s/%s/%s"):format(s.worktrees, repo, p.branch)
  local ok, err = add_worktree(s, path, p.branch, p.base or "main")
  if not ok then
    return nil, err
  end
  c = { path = path, repo = repo, branch = p.branch, base = p.base or "main" }
  table.insert(s.contexts, c)
  return entry(c)
end

handlers["dev/context/createPr"] = function(s, p)
  if p.confirm ~= true then
    return nil,
      "creating the PR pushes the branch and opens a draft PR on GitHub: ask the user, then send confirm: true"
  end
  local c = find(s.contexts, by_path(p.root))
  if not c then
    return nil, p.root .. " is not a context"
  end
  if c.number then
    return nil, ("this context is PR #%d already"):format(c.number)
  end
  if s.create_error then
    return nil, s.create_error
  end
  c.number, c.state, c.draft = s.next_pr, "OPEN", true
  s.next_pr = s.next_pr + 1
  s.created = { title = p.title, body = p.body }
  return { number = c.number, url = ("https://github.com/%s/pull/%d"):format(c.repo, c.number), path = c.path }
end

handlers["dev/context/remove"] = function(s, p)
  local c, i = find(s.contexts, by_path(p.root))
  if not c then
    local l, j = find(s.locals, by_path(p.root))
    if l and l.legacy then
      table.remove(s.locals, j)
      return vim.empty_dict()
    end
    return nil, ("there is no context at %s"):format(p.root)
  end
  if s.remove_refusal and not p.force then
    return nil, s.remove_refusal
  end
  vim.system({ "git", "-C", s.clone, "worktree", "remove", "--force", c.path }):wait()
  table.remove(s.contexts, i)
  return vim.empty_dict()
end

handlers["dev/context/sweep"] = function(s)
  for _, x in ipairs(s.sweep.removed) do
    local c, i = find(s.contexts, by_path(x.path))
    if i then
      vim.system({ "git", "-C", s.clone, "worktree", "remove", "--force", c.path }):wait()
      table.remove(s.contexts, i)
    end
  end
  return s.sweep
end

--- The PR context at `root`, or why GitHub has nothing for it.
local function pr_at(s, root)
  local c = find(s.contexts, by_path(root))
  if not c then
    return nil, "not a context"
  end
  if not c.number then
    return nil, "this context has no PR yet: create it with dev/context/createPr"
  end
  return c
end

handlers["dev/pr/threads"] = function(s, p)
  local c, err = pr_at(s, p.root)
  if not c then
    return nil, err
  end
  return { number = c.number, url = s.url, viewer = s.viewer, threads = s.threads, reviews = {} }
end

-- The checks of PR 12 alone, and the job of one of them: running, then done and failed.
handlers["dev/pr/checks"] = function(s, p)
  if p.number ~= 12 then
    return { number = p.number, draft = p.number == 40, checks = {} }
  end
  local merge = { ready = false, why = "a review is required, checks: 1 failed, 1 running" }
  if s.mergeable12 then
    merge = { ready = true, why = "" }
  end
  -- Only where the test gave it checks: the others assert the lines without them.
  merge = s.checks and merge or nil
  return {
    number = 12,
    draft = s.draft12 or false,
    review = "REVIEW_REQUIRED",
    stack = s.stack,
    checks = s.checks or {},
    merge = merge,
    awaiting = s.awaiting or {},
  }
end

handlers["dev/pr/sync"] = function(s, p)
  if s.sync_state then
    return { state = s.sync_state, commits = 2, head = "abc" }
  end
  if p.force then
    return { state = "reset", mine = 2, backup = "refs/dev/backup/pr-12", head = "abc" }
  end
  return { state = "diverged", mine = 2, head = "abc" }
end

handlers["dev/pr/approveRuns"] = function(s, p)
  if not p.confirm then
    return nil, "send confirm: true"
  end
  local runs = #(s.awaiting or {})
  s.awaiting = nil
  return { runs = runs }
end

handlers["dev/pr/merge"] = function(s, p)
  if not p.confirm then
    return nil, "send confirm: true"
  end
  s.mergeable12 = true
  return { merged = true, method = "squash" }
end

handlers["dev/open"] = function(_, p)
  return { opened = p.url:find("nobody", 1, true) and 0 or 1 }
end

handlers["dev/pr/resign"] = function(_, p)
  local branches = { { number = 12, branch = "feature" }, { number = 40, branch = "top" } }
  if not p.confirm then
    return { state = "plan", commits = 3, branches = branches }
  end
  return {
    state = "resigned",
    commits = 3,
    branches = branches,
    trees = { { path = "/tmp/elsewhere", branch = "top", state = "diverged" } },
  }
end

handlers["dev/pr/describe"] = function(_, p)
  return {
    number = p.number,
    title = "Add the widget",
    body = "Why it is needed.\r\n\r\n- one\n- two",
    author = "me",
    url = "https://github.com/acme/widget/pull/" .. p.number,
    base = "main",
    branch = "feature",
    state = "OPEN",
    draft = false,
    additions = 12,
    deletions = 3,
    truncated = false,
    entries = {
      {
        kind = "review",
        author = "bob",
        at = "2026-01-02T10:00:00Z",
        state = "CHANGES_REQUESTED",
        body = "",
        threads = {
          {
            kind = "thread",
            id = "T-gone",
            path = "src/lib.rs",
            line = 5,
            start_line = 3,
            resolved = true,
            outdated = false,
            author = "bob",
            at = "2026-01-02T10:00:00Z",
            hunk = { " c", "-d", "+e" },
            comments = {
              { author = "bob", at = "2026-01-02T10:00:00Z", body = "why?" },
              { author = "me", at = "2026-01-03T10:00:00Z", body = "because" },
            },
          },
        },
      },
      { kind = "comment", author = "carol", at = "2026-01-04T10:00:00Z", body = "nice" },
    },
  }
end

handlers["dev/pr/say"] = function(_, p)
  if p.confirm ~= true then
    return nil, "a comment is posted on GitHub: ask the user, then send confirm: true"
  end
  return { url = "https://github.com/acme/widget/pull/" .. p.number .. "#issuecomment-1" }
end

handlers["dev/pr/close"] = function(_, p)
  if not p.confirm then
    return nil, "send confirm: true"
  end
  return { closed = true }
end

handlers["dev/pr/rerequest"] = function()
  return { reviewers = { "alice", "bob" } }
end

handlers["dev/pr/rerun"] = function(s)
  s.rerun = (s.rerun or 0) + 1
  return { runs = 1 }
end

handlers["dev/pr/checkLog"] = function(s, p)
  s.job_asked = (s.job_asked or 0) + 1
  local steps = { { name = "Set up job", state = "passed" }, { name = "cargo test", state = "running" } }
  if s.job_asked == 1 then
    return {
      name = "test",
      url = "https://github.com/acme/widget/actions/runs/9/job/" .. p.job,
      done = false,
      steps = steps,
    }
  end
  steps[2].state = "failed"
  return {
    name = "test",
    url = "https://github.com/acme/widget/actions/runs/9/job/" .. p.job,
    done = true,
    failed = true,
    steps = steps,
    log = {
      failed_only = true,
      cut = false,
      lines = {
        "cargo test\t2026-12-09T20:00:00Z ##[group]Run cargo test",
        "cargo test\t2026-12-09T20:00:00Z \27[36;1mcargo test --workspace\27[0m",
        "cargo test\t2026-12-09T20:00:00Z ##[endgroup]",
        "cargo test\t2026-12-09T20:00:00Z ^[[0m^[[0m^[[1m^[[31merror[E0308]:^[[0m mismatched types",
        "cargo test\t2026-12-09T20:00:01Z ##[error]Process completed with exit code 101.",
      },
    },
  }
end

handlers["dev/pr/pending"] = function(s)
  return { comments = s.pending, body = s.body, number = s.number }
end

local function add(s, c)
  s.next = s.next + 1
  c.id = "p" .. s.next
  table.insert(s.pending, c)
  return { id = c.id }
end

handlers["dev/pr/comment"] = function(s, p)
  local range = s.diff[p.path]
  local first = p.start_line ~= vim.NIL and p.start_line or p.line
  if not (range and first >= range[1] and p.line <= range[2]) then
    return nil,
      ("%s:%d (head side) is not in the PR's diff: GitHub takes comments on the lines its diff shows"):format(
        p.path,
        p.line
      )
  end
  return add(s, { path = p.path, line = p.line, start_line = p.start_line, side = p.side, body = p.body })
end

handlers["dev/pr/reply"] = function(s, p)
  local t = find(s.threads, function(x)
    return x.id == p.thread
  end)
  return add(s, { path = t.path, line = t.line, side = t.side, body = p.body, in_reply_to = t.id })
end

local function pending(s, id)
  return find(s.pending, function(x)
    return x.id == id
  end)
end

handlers["dev/pr/edit"] = function(s, p)
  pending(s, p.id).body = p.body
  return vim.empty_dict()
end

handlers["dev/pr/discard"] = function(s, p)
  local _, i = pending(s, p.id)
  table.remove(s.pending, i)
  return vim.empty_dict()
end

handlers["dev/pr/send"] = function(s, p)
  if p.confirm ~= true then
    return nil, "sending posts the comment on GitHub: ask the user, then send confirm: true"
  end
  local _, i = pending(s, p.id)
  if not i then
    return nil, "there is no pending comment " .. p.id
  end
  table.remove(s.pending, i)
  return { url = s.url .. "#discussion_r1" }
end

handlers["dev/pr/body"] = function(s, p)
  s.body = p.body ~= "" and p.body or nil
  return vim.empty_dict()
end

handlers["dev/pr/submit"] = function(s, p)
  if p.confirm ~= true then
    return nil, "submitting posts the review on GitHub: ask the user, then send confirm: true"
  end
  if s.submit_error then
    return nil, s.submit_error
  end
  s.pending, s.body = {}, nil
  return { url = s.url .. "#pullrequestreview-1" }
end

handlers["dev/pr/ready"] = function(_, p)
  if p.confirm ~= true then
    return nil,
      "marking a PR ready for review, or a draft again, changes it on GitHub: ask the user, then send confirm: true"
  end
  return { draft = not p.ready }
end

handlers["dev/pr/resolve"] = function(s, p)
  if p.confirm ~= true then
    return nil, "resolving a thread changes it on GitHub: ask the user, then send confirm: true"
  end
  find(s.threads, function(x)
    return x.id == p.thread
  end).resolved = p.resolved
  return vim.empty_dict()
end

return function(requests, notify)
  -- The named workspaces by host (`here` for this one) once `test/workspaces` set them, with
  -- no fake GitHub: a workspace or a tree made is under `/srv`.
  local spaces
  requests["test/workspaces"] = function(params)
    spaces = not params.off and params or nil
    return vim.empty_dict()
  end
  local placed = {
    ["dev/workspaces"] = function(params)
      return { workspaces = spaces[params.host or "here"] or {} }
    end,
    ["dev/workspace/create"] = function(params)
      return { name = params.name, home = "/srv/" .. params.name }
    end,
    ["dev/workspace/satellite"] = function()
      return vim.empty_dict()
    end,
    ["dev/workspace/addTree"] = function(params)
      local home = "/srv/" .. params.workspace
      return { workspace = home, tree = home .. "/r", attached = false }
    end,
  }
  for method, fn in pairs(handlers) do
    requests[method] = function(params)
      if spaces and placed[method] then
        return placed[method](params)
      end
      -- A workspace made on a peer: its own path comes back.
      if method == "dev/workspace/create" and params.host then
        if not params.adopt then
          return { name = params.name, kind = "made", home = "/home/me/.local/share/dev/workspaces/" .. params.name }
        end
        return { name = params.name, kind = "adopted", home = "/home/me" .. params.adopt:sub(2) }
      end
      -- A workspace of a peer deleted: one is kept until forced.
      if method == "dev/workspace/delete" and params.host then
        if params.workspace == "/srv/proj" and not params.force then
          return nil, "the workspace proj is kept: it has a stored conversation; delete it with force to lose that"
        end
        return vim.empty_dict()
      end
      if not vim.env.DEV_FAKE_PR then
        if method == "dev/contexts" then
          return { contexts = {} }
        elseif method == "dev/workspaces" then
          return nil, "unknown method dev/workspaces"
        end
        return nil, "no fake GitHub here"
      end
      lock()
      local s = load()
      if not s then
        unlock()
        if method == "dev/contexts" then
          return { contexts = {} }
        elseif method == "dev/workspaces" then
          return nil, "unknown method dev/workspaces"
        end
        return nil, "no fake GitHub here"
      end
      local ran, result, err = pcall(fn, s, params, notify)
      if ran then
        save(s)
      end
      unlock()
      if not ran then
        error(result, 0)
      end
      return result, err
    end
  end
  -- Sends `dev/contexts/changed` with the contexts as they are, as the daemon does to every editor.
  requests["test/contextsChanged"] = function()
    local s = load()
    local out = {}
    for _, c in ipairs(s.contexts) do
      out[#out + 1] = entry(c)
    end
    vim.list_extend(out, s.locals or {})
    notify("dev/contexts/changed", { contexts = out })
    return vim.empty_dict()
  end
  -- As the daemon's, the roots told first are the workspaces that hold something to review, with
  -- the counts their list gives: an editor takes a workspace left out as one with nothing left.
  requests["dev/watch"] = function()
    local roots = {}
    for _, w in ipairs((load() or {}).workspaces or {}) do
      local trees, hunks, files = {}, 0, 0
      for _, t in ipairs(w.trees or {}) do
        local r, f = tonumber(t.review) or 0, tonumber(t.review_files) or 0
        if r > 0 then
          trees[#trees + 1] = { path = t.path, review = r, review_files = f }
          hunks, files = hunks + r, files + f
        end
      end
      if hunks > 0 then
        roots[#roots + 1] = { root = w.home, state = "idle", review = hunks, review_files = files, trees = trees }
      end
    end
    return { roots = roots }
  end
  -- PR 12 is in the stack `{ number, position, size }` from then on; in none without a number.
  requests["test/stack"] = function(params)
    lock()
    local s = load()
    s.stack = params.number and params or nil
    save(s)
    unlock()
    return vim.empty_dict()
  end
  -- The whole stack, when `test/stack` gave its `prs`.
  requests["dev/pr/stack"] = function()
    local stack = load().stack
    if not (stack and stack.prs) then
      return vim.empty_dict()
    end
    return { number = stack.number, base = "main", prs = stack.prs }
  end
  -- Sends `{ method, params }` to the editor, as the daemon's poller would.
  requests["test/notify"] = function(params)
    notify(params.method, params.params)
    return vim.empty_dict()
  end
end
