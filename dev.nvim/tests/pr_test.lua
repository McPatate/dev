-- Run from the dev.nvim directory:
--   nvim --headless -u NONE -l tests/pr_test.lua
-- Drives PR mode against tests/fake_server.lua with tests/fake_pr.lua, on real git repositories
-- (HEAD is read locally). Exits non-zero on failure.

local plugin = vim.fs.dirname(vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, "S").source:sub(2), ":p")))
vim.opt.runtimepath:prepend(plugin)
vim.cmd("filetype on")

local api = vim.api

local base = vim.fn.tempname()
vim.fn.mkdir(base, "p")
base = assert(vim.uv.fs_realpath(base))
vim.env.XDG_STATE_HOME = base .. "/state"
vim.env.DEV_FAKE_PR = base .. "/pr.json"

local failures, passed = {}, 0

local function fail(msg)
  error({ msg = msg }, 2)
end

local function eq(expected, actual, what)
  if not vim.deep_equal(expected, actual) then
    fail(
      ("%s:\nexpected: %s\nactual:   %s"):format(what or "values differ", vim.inspect(expected), vim.inspect(actual))
    )
  end
end

local function ok(cond, what)
  if not cond then
    fail(what)
  end
end

local function wait(cond, what, timeout)
  if not vim.wait(timeout or 5000, cond, 10) then
    fail("timed out waiting for " .. what)
  end
end

local function test(name, fn)
  local success, err = xpcall(fn, function(e)
    return type(e) == "table" and e.msg or (tostring(e) .. "\n" .. debug.traceback())
  end)
  if success then
    passed = passed + 1
    io.stdout:write("ok   " .. name .. "\n")
  else
    failures[#failures + 1] = name
    io.stdout:write("FAIL " .. name .. "\n" .. err .. "\n")
  end
end

local notifications = {}
vim.notify = function(msg, level)
  notifications[#notifications + 1] = { msg = msg, level = level }
end

local function notified(pattern)
  return vim.iter(notifications):any(function(n)
    return n.msg:find(pattern, 1, true) ~= nil
  end)
end

-- Every question asked: `{ kind, prompt, items }`, items as shown. `answers[kind]` holds the
-- answers to give, in order: the text of an item or its index; none dismisses.
local asked, answers = {}, {}
vim.ui.select = function(items, opts, cb)
  local shown = vim.tbl_map(opts.format_item or tostring, items)
  asked[#asked + 1] = { kind = opts.kind, prompt = opts.prompt, items = shown }
  local a = answers[opts.kind] and table.remove(answers[opts.kind], 1)
  -- A workspace is made on this host unless a test says where.
  if a == nil and opts.kind == "dev.workspace.host" then
    a = 1
  end
  local choice
  for i, s in ipairs(shown) do
    if a == s or a == i then
      choice = items[i]
    end
  end
  vim.schedule(function()
    cb(choice)
  end)
end

local function last_asked(kind)
  for i = #asked, 1, -1 do
    if asked[i].kind == kind then
      return asked[i]
    end
  end
end

local function git(dir, ...)
  local r = vim.system({ "git", "-C", dir, ... }, { text = true }):wait()
  assert(r.code == 0, table.concat({ ... }, " ") .. ": " .. (r.stderr or ""))
  return r.stdout
end

-- Every input asked: `{ prompt, default }`; `inputs` holds the answers, in order.
local inputs, input_asked = {}, {}
vim.ui.input = function(opts, cb)
  input_asked[#input_asked + 1] = { prompt = opts.prompt, default = opts.default }
  local a = table.remove(inputs, 1)
  vim.schedule(function()
    cb(a)
  end)
end

-- Every progress message, as the `Progress` event tells it: `{ id, text, status, percent }`.
local progress = {}
api.nvim_create_autocmd("Progress", {
  callback = function(ev)
    local d = ev.data
    progress[#progress + 1] = { id = d.id, text = d.text[1], status = d.status, percent = d.percent, source = d.source }
  end,
})

-- dev's clone of acme/widget: `main` with src/a.lua (a1..a20); `feature` (PR #12) changes line
-- 5, adds two lines after line 10 and removes a18; `other` (PR #7) has a context already; `old`
-- is closed PR #1's.
local clone = base .. "/data/repos/acme/widget"
local worktrees = base .. "/data/worktrees"
local root = clone
vim.fn.mkdir(root .. "/src", "p")
git(root, "init", "-q", "-b", "main")
git(root, "config", "user.email", "t@example.com")
git(root, "config", "user.name", "t")
-- The user's own signing setup has no place in a test, nor its prompts.
git(root, "config", "commit.gpgsign", "false")
local a = {}
for i = 1, 20 do
  a[i] = "a" .. i
end
vim.fn.writefile(a, root .. "/src/a.lua")
git(root, "add", ".")
git(root, "commit", "-q", "-m", "base")
git(root, "update-ref", "refs/remotes/origin/main", "main")
git(root, "checkout", "-q", "-b", "feature")
local head = vim.list_slice(a, 1, 4)
vim.list_extend(head, { "A5" })
vim.list_extend(head, vim.list_slice(a, 6, 10))
vim.list_extend(head, { "new1", "new2" })
vim.list_extend(head, vim.list_slice(a, 11, 17))
vim.list_extend(head, { "a19", "a20" })
vim.fn.writefile(head, root .. "/src/a.lua")
git(root, "commit", "-q", "-am", "feature")
git(root, "config", "branch.feature.gh-merge-base", "main")
git(root, "checkout", "-q", "main")
git(root, "branch", "-q", "other")
git(root, "branch", "-q", "old")
git(root, "branch", "-q", "gadget")
local ctx7 = worktrees .. "/acme/widget/pr-7"
local ctx12 = worktrees .. "/acme/widget/pr-12"
local ctx1 = worktrees .. "/acme/widget/pr-1"
local gadget3 = worktrees .. "/acme/gadget/pr-3"
local feat = worktrees .. "/acme/widget/feat-x"
git(root, "worktree", "add", "-q", ctx7, "other")
-- A folder with a conversation, where the editor starts; and a context of old, in a clone of the user's.
local proj = base .. "/proj"
vim.fn.mkdir(proj, "p")
local legacy = base .. "/mine/.dev/pr-3"
vim.fn.mkdir(legacy, "p")

local URL = "https://github.com/acme/widget/pull/12"
local function comment(id, author, body)
  return { id = id, author = author, body = body, created = "2026-12-01T10:00:00Z", url = URL .. "#discussion_" .. id }
end

local fake = {
  clone = clone,
  worktrees = worktrees,
  cloned = { ["acme/widget"] = true },
  contexts = {
    {
      number = 7,
      path = ctx7,
      repo = "acme/widget",
      branch = "other",
      base = "main",
      dirty = true,
      ahead = 2,
      behind = 0,
    },
  },
  locals = {
    { kind = "local", path = proj, turns = 3, agent = "claude" },
    { kind = "local", path = legacy, turns = 1, legacy = true },
  },
  prs = {
    {
      repo = "acme/widget",
      number = 12,
      title = "Add the feature",
      author = "alice",
      branch = "feature",
      base = "main",
      draft = false,
      roles = { "review_requested" },
      updated = "2026-12-02T00:00:00Z",
      url = URL,
    },
    {
      repo = "acme/widget",
      number = 7,
      title = "Other work",
      author = "me",
      branch = "other",
      base = "main",
      draft = false,
      roles = { "authored" },
      updated = "2026-12-01T00:00:00Z",
      url = "https://github.com/acme/widget/pull/7",
    },
    {
      repo = "acme/gadget",
      number = 15,
      title = "Draft thing",
      author = "me",
      branch = "draft",
      base = "main",
      draft = true,
      roles = { "authored", "assigned" },
      updated = "2026-11-01T00:00:00Z",
      url = "https://github.com/acme/gadget/pull/15",
    },
  },
  fetched = 1765000000,
  closed = {
    ["acme/widget#1"] = { repo = "acme/widget", number = 1, branch = "old", base = "main", state = "CLOSED" },
    ["acme/gadget#3"] = { repo = "acme/gadget", number = 3, branch = "gadget", base = "main", state = "MERGED" },
  },
  number = 12,
  url = URL,
  viewer = "me",
  checks = {
    { name = "build", workflow = "CI", state = "failed", url = "https://ci/13", job = 13 },
    { name = "test", workflow = "CI", state = "running", url = "https://ci/12", job = 12 },
    { name = "lint", workflow = "CI", state = "passed", url = "https://ci/11", job = 11 },
    { name = "docs", state = "skipped", url = "" },
  },
  threads = {
    {
      id = "T1",
      path = "src/a.lua",
      line = 5,
      side = "RIGHT",
      resolved = false,
      outdated = false,
      comments = { comment("C1", "bob", "Why change this?\nSecond line") },
    },
    {
      id = "T2",
      path = "src/a.lua",
      line = 12,
      side = "RIGHT",
      resolved = true,
      outdated = false,
      comments = { comment("C2", "carol", "Fine now") },
    },
    {
      id = "T3",
      path = "src/a.lua",
      line = vim.NIL,
      side = "RIGHT",
      resolved = false,
      outdated = true,
      comments = { comment("C3", "bob", "Gone line") },
    },
    {
      id = "T4",
      path = "src/a.lua",
      line = 18,
      side = "LEFT",
      resolved = false,
      outdated = false,
      comments = { comment("C4", "bob", "Why remove a18?") },
    },
  },
  pending = { { id = "p1", path = "src/a.lua", line = 15, side = "RIGHT", body = "my pending note" } },
  next = 1,
  next_pr = 40,
  diff = { ["src/a.lua"] = { 2, 14 } },
  remove_refusal = "the context at "
    .. ctx7
    .. " is kept: it has uncommitted changes; remove it with force to lose that",
  sweep = { removed = {}, kept = {} },
}

-- The lock of tests/fake_pr.lua: the fakes write the file too.
local function lock_fake()
  for _ = 1, 5000 do
    if vim.uv.fs_mkdir(vim.env.DEV_FAKE_PR .. ".lock", 448) then
      return
    end
    vim.uv.sleep(1)
  end
end

local function unlock_fake()
  vim.uv.fs_rmdir(vim.env.DEV_FAKE_PR .. ".lock")
end

local function write_fake()
  lock_fake()
  local tmp = vim.env.DEV_FAKE_PR .. ".test"
  local f = assert(io.open(tmp, "w"))
  f:write(vim.json.encode(fake))
  f:close()
  assert(os.rename(tmp, vim.env.DEV_FAKE_PR))
  unlock_fake()
end

local function read_fake()
  local f = assert(io.open(vim.env.DEV_FAKE_PR, "r"))
  local s = vim.json.decode(f:read("*a"))
  f:close()
  return s
end

write_fake()
-- Where the editor runs says nothing of PRs: a folder of a conversation, no repository.
vim.cmd.cd(proj)

local dev = require("dev")
local conn = require("dev.client")
local panel = require("dev.panel")
local pr = require("dev.pr")
local context = require("dev.pr.context")
local picker = require("dev.pr.picker")
local threads = require("dev.pr.threads")

dev.setup({ cmd = { vim.v.progpath, "--clean", "-l", plugin .. "/tests/fake_server.lua" }, statusline = false })

local function received(r, method)
  local c = assert(conn.get(r), "no dev client for " .. r)
  local res = assert(c:request_sync("test/received", {}, 2000))
  return vim.tbl_map(
    function(m)
      return m.params
    end,
    vim.tbl_filter(function(m)
      return m.method == method
    end, res.result)
  )
end

--- The params of every `method` that any dev client carried.
local function received_any(method)
  local out = {}
  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    local res = c:request_sync("test/received", {}, 2000)
    for _, m in ipairs(res and res.result or {}) do
      if m.method == method then
        out[#out + 1] = m.params
      end
    end
  end
  return out
end

--- Sends `method` to the editor as the daemon would.
local function daemon_says(method, params)
  local c = vim.lsp.get_clients({ name = "dev" })[1]
  assert(c:request_sync("test/notify", { method = method, params = params }, 2000))
end

--- Goes to the top editor window: the review tree may be on its left.
local function to_editor()
  api.nvim_set_current_win(panel.editor_win(api.nvim_tabpage_list_wins(0)[1]) or panel.new_editor_win())
end

local function edit(path)
  vim.cmd.edit(vim.fn.fnameescape(path))
  return api.nvim_get_current_buf()
end

local ns = api.nvim_create_namespace("dev.pr")

--- The dots of `buf`: `{ [row] = { hl, old_side } }`.
local function dots(buf)
  local out = {}
  for _, m in ipairs(api.nvim_buf_get_extmarks(buf, ns, 0, -1, { details = true })) do
    out[m[2] + 1] = { vim.trim(m[4].sign_hl_group or ""), m[4].virt_text ~= nil }
  end
  return out
end

--- The sign of the dot on line `row` of `buf`, if any.
local function sign(buf, row)
  for _, m in ipairs(api.nvim_buf_get_extmarks(buf, ns, { row - 1, 0 }, { row - 1, -1 }, { details = true })) do
    return vim.trim(m[4].sign_text or "")
  end
end

local function float_lines()
  for _, w in ipairs(api.nvim_list_wins()) do
    if api.nvim_win_get_config(w).relative ~= "" then
      return api.nvim_buf_get_lines(api.nvim_win_get_buf(w), 0, -1, false), w
    end
  end
end

local function close_floats()
  for _, w in ipairs(api.nvim_list_wins()) do
    if api.nvim_win_get_config(w).relative ~= "" then
      api.nvim_win_close(w, true)
    end
  end
end

local function tilde(p)
  return vim.fn.fnamemodify(p, ":~")
end

local function got_any(method, params)
  return vim.iter(received_any(method)):any(function(p)
    return vim.deep_equal(p, params)
  end)
end

local function loaded()
  local done = false
  context.load(function()
    done = true
  end)
  wait(function()
    return done
  end, "the contexts")
end

test("the label names the context, from the daemon's list alone", function()
  loaded()
  eq("acme/widget#7", pr.label(ctx7))
  eq(nil, pr.label(proj), "a folder of a conversation")
  eq(nil, pr.label(clone), "the clone itself")
  local input = require("dev.input")
  ok(vim.startswith(input.idle(ctx7), "acme/widget#7 · "), "the idle bar after the context: " .. input.idle(ctx7))
  ok(vim.startswith(input.idle(proj), "welcome · "), "none elsewhere: " .. input.idle(proj))
end)

local items = {
  "  acme/widget#7  other  Other work  [dirty]  [↑2]",
  "  acme/widget#12  Add the feature  alice  [review requested]",
  "  acme/gadget#15  Draft thing  me  [yours]  [assigned]  [draft]",
  "● " .. tilde(proj) .. "  local · 3 turns  claude",
  "  " .. tilde(legacy) .. "  local · 1 turn  [legacy]",
  picker.REF,
  picker.NEW,
}

test("the picker lists the contexts, the PRs across GitHub, then the conversations", function()
  vim.cmd("DevPR")
  wait(function()
    return last_asked("dev.pr") ~= nil
  end, "the picker")
  local q = last_asked("dev.pr")
  eq("dev PR> ", q.prompt)
  eq(items, q.items)
  eq({ vim.empty_dict() }, received_any("dev/prs"), "the daemon's cache, which subscribes")
  eq(proj, vim.fn.getcwd(), "nothing chosen, nothing changes")
end)

test("the PR list is fetched once, while the picker shows at once what is known", function()
  local listed = context.lists()
  local shown = picker.entries(listed, nil, nil, proj)
  eq(picker.LOADING, shown[2].text, "a line while the PRs come")
  shown = picker.entries(listed, nil, "gh: not logged in", proj)
  eq("  PRs: gh: not logged in", shown[2].text, "the error in its place")
  vim.cmd("DevPR")
  wait(function()
    return #asked >= 2
  end, "the picker again")
  eq(1, #received_any("dev/prs"), "from the cache already fetched")
end)

test("dev/prs/changed updates the list, and an open fzf-lua picker reloads in place", function()
  local fzf_opts, fzf_lines
  package.loaded["fzf-lua"] = {
    fzf_exec = function(lines, o)
      fzf_lines, fzf_opts = lines, o
    end,
    actions = {
      act = function(selected, o)
        fzf_opts.actions.default(selected, o)
      end,
    },
  }
  vim.cmd("DevPR")
  wait(function()
    return fzf_opts ~= nil
  end, "fzf")
  eq(items, fzf_lines, "the same entries")
  local sock = fzf_opts.fzf_opts["--listen"]
  ok(sock and sock:match("%.sock$"), "fzf listens on a socket: " .. tostring(sock))
  local got = ""
  local server = assert(vim.uv.new_pipe(false))
  assert(server:bind(sock))
  server:listen(8, function()
    local c = assert(vim.uv.new_pipe(false))
    server:accept(c)
    c:read_start(function(_, data)
      if data then
        got = got .. data
      else
        c:close()
      end
    end)
  end)
  local f = read_fake()
  local newer = vim.deepcopy(f.prs[1])
  newer.number, newer.title, newer.roles = 21, "Brand new", { "assigned" }
  table.insert(f.prs, 1, newer)
  daemon_says("dev/prs/changed", { prs = f.prs, fetched = 1765000300 })
  wait(function()
    return got:find("reload(cat ", 1, true) ~= nil
  end, "the reload sent to fzf")
  ok(got:find("^POST / HTTP/1.1\r\n"), "an HTTP request: " .. got)
  local file = got:match("reload%(cat '([^']+)'%)")
  local lines = vim.fn.readfile(file)
  eq("  acme/widget#21  Brand new  alice  [assigned]", lines[2], "the new PR in place")
  server:close()
  -- A reference typed opens that PR, listed or not.
  fzf_opts.fn_selected({}, { last_query = "acme/widget#1" })
  wait(function()
    return vim.fn.getcwd() == ctx1
  end, "the switch to the closed PR #1")
  ok(got_any("dev/context/open", { ref = "acme/widget#1" }), "opened by its reference")
  package.loaded["fzf-lua"] = nil
end)

test("choosing a PR opens its context and switches to it, the panel with it", function()
  ok(context.switch(proj), "back in the folder")
  -- As if the editor was started on a file.
  vim.fn.writefile({ "notes" }, proj .. "/notes.md")
  vim.cmd.argadd(vim.fn.fnameescape(proj .. "/notes.md"))
  local buf = edit(proj .. "/notes.md")
  dev.toggle()
  ok(panel.is_open(proj), "the panel is open on the folder")
  to_editor()
  answers["dev.pr"] = { "  acme/widget#12  Add the feature  alice  [review requested]" }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == ctx12
  end, "the switch to PR #12")
  ok(notified("opening acme/widget#12…"), "says it opens it")
  ok(got_any("dev/context/open", { repo = "acme/widget", number = 12 }), "opened by its number")
  ok(vim.uv.fs_stat(context.session_file(proj)), "the session of the folder is saved")
  ok(not api.nvim_buf_is_loaded(buf), "the folder's buffers are closed")
  ok(panel.is_open(ctx12), "the panel is open again, on the context")
  wait(function()
    return notified("now in acme/widget#12")
  end, "the switch message")
  eq("acme/widget#12", pr.label())
  wait(function()
    return conn.get(ctx12) ~= nil
  end, "the context's client: subscribed, the daemon polls its PR")
end)

test("switching back restores each session where it was left", function()
  close_floats()
  to_editor()
  edit(ctx12 .. "/src/a.lua")
  api.nvim_win_set_cursor(0, { 7, 0 })
  answers["dev.pr"] = { "  " .. tilde(proj) .. "  local · 3 turns  claude" }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == proj
  end, "the switch to the folder")
  eq(proj .. "/notes.md", api.nvim_buf_get_name(0))
  ok(panel.is_open(proj), "the panel follows")
  to_editor()
  answers["dev.pr"] = { "  acme/widget#12  feature  Add the feature" }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == ctx12
  end, "the switch back to PR #12")
  eq(ctx12 .. "/src/a.lua", api.nvim_buf_get_name(0))
  eq(7, api.nvim_win_get_cursor(0)[1])
  local listed = vim.tbl_filter(function(b)
    return vim.bo[b].buflisted and api.nvim_buf_get_name(b) ~= ""
  end, api.nvim_list_bufs())
  eq({ ctx12 .. "/src/a.lua" }, vim.tbl_map(api.nvim_buf_get_name, listed), "no file of the folder came along")
  local f = assert(io.open(context.session_file(proj)))
  local session = f:read("*a")
  f:close()
  ok(not session:find("dev://", 1, true), "no panel buffer in the session")
end)

test("the layout is kept as the editor exits and comes back when its workspace is picked, the panel with it", function()
  to_editor()
  edit(ctx12 .. "/src/a.lua")
  api.nvim_win_set_cursor(0, { 7, 0 })
  ok(panel.is_open(), "the panel is open")
  -- A file of another tree, open from the review tree, that is deleted before the editor is back.
  local dead = vim.uv.fs_realpath(base) .. "/dead-tree"
  vim.fn.mkdir(dead, "p")
  vim.fn.writefile({ "x" }, dead .. "/gone.lua")
  local other = vim.fn.bufadd(dead .. "/gone.lua")
  vim.fn.bufload(other)
  vim.bo[other].buflisted = true
  context.keep()
  ok(not panel.is_open(), "closed for the session")
  vim.fn.delete(dead, "rf")
  local f = assert(io.open(context.session_file(ctx12)))
  local session = f:read("*a")
  f:close()
  ok(not session:find("dev://", 1, true) and session:find("let g:dev_left", 1, true), "the session, and what was left")
  -- A new editor: one empty buffer.
  vim.cmd("silent! %bwipeout!")
  eq("", api.nvim_buf_get_name(0))
  -- Picking the workspace the editor is in brings back what it left.
  context.switch(ctx12)
  eq(ctx12 .. "/src/a.lua", api.nvim_buf_get_name(0))
  ok(vim.bo.filetype == "lua", "read as any file: its filetype is set")
  ok(session:find("dead-tree/gone.lua", 1, true), "the session named the file of the other tree")
  eq(0, vim.fn.buflisted(dead .. "/gone.lua"), "a file whose tree is gone does not come back")
  eq(7, api.nvim_win_get_cursor(0)[1])
  wait(function()
    return panel.is_open()
  end, "the panel is back")
  -- With a file to open, or a buffer in use, nothing is restored.
  to_editor()
  ok(not context.resume(), "not over a file")
end)

test("a switch is refused while a file buffer has unsaved changes", function()
  to_editor()
  local buf = edit(ctx12 .. "/src/a.lua")
  api.nvim_buf_set_lines(buf, 0, 0, false, { "unsaved" })
  local before = vim.uv.fs_stat(context.session_file(ctx12)).mtime.sec
  context.switch(proj)
  eq(ctx12, vim.fn.getcwd())
  ok(notified("unsaved changes in src/a.lua"), "lists them")
  eq("unsaved", api.nvim_buf_get_lines(buf, 0, 1, false)[1], "the change is kept")
  eq(before, vim.uv.fs_stat(context.session_file(ctx12)).mtime.sec, "no session written")
  vim.cmd("silent edit!")
end)

local abuf, fetches

test("dots on the lines with threads and pending comments, the old side mapped", function()
  to_editor()
  -- Each switch to the context fetched its threads.
  fetches = #received(ctx12, "dev/pr/threads")
  abuf = edit(ctx12 .. "/src/a.lua")
  wait(function()
    return dots(abuf)[20] ~= nil
  end, "the dots")
  eq({
    [5] = { "DevThread", false },
    [12] = { "DevThreadResolved", false },
    [15] = { "DevThreadPending", false },
    -- a18 is removed on the PR: its thread goes on the next line that is left, a19.
    [20] = { "DevThread", true },
  }, dots(abuf))
  eq(fetches, #received(ctx12, "dev/pr/threads"), "no fetch for a buffer")
  -- The review tree counts them: on the PR's line, and on each file's once listed.
  eq({ open = 3, pending = 1, by_path = { ["src/a.lua"] = { open = 3, pending = 1 } } }, threads.counts(ctx12))
  local tree = require("dev.tree")
  -- The fake has no GitHub diff for the PR: its files were asked for and refused before. The
  -- context changing, they are asked for again, and the tree is not left waiting for them.
  require("dev.review").context_changed(ctx12)
  tree.open()
  local tbuf = vim.fn.bufnr("dev://review-tree")
  wait(function()
    return api.nvim_buf_get_lines(tbuf, 0, -1, false)[2] == " ▸ #12 ● 3 ●+ 1 ✗ 1 ◌ 1"
  end, "the threads and the checks on the PR's line: " .. vim.inspect(api.nvim_buf_get_lines(tbuf, 0, -1, false)))
  -- The mark of the checks that run turns.
  local spin = api.nvim_create_namespace("dev.tree.spin")
  local function frame()
    local m = api.nvim_buf_get_extmarks(tbuf, spin, 0, -1, { details = true })[1]
    return m and m[4].virt_text[1][1]
  end
  local first = frame()
  ok(vim.tbl_contains(tree.SPIN, first), "over the mark: " .. tostring(first))
  wait(function()
    return frame() ~= first
  end, "the next frame")
  -- Open, the PR lists its checks: those that failed or run, the others behind one line.
  local twin = vim.fn.win_findbuf(tbuf)[1]
  api.nvim_set_current_win(twin)
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  local function tree_lines()
    return api.nvim_buf_get_lines(tbuf, 0, -1, false)
  end
  local function line_of(text)
    for i, l in ipairs(tree_lines()) do
      if l == text then
        return i
      end
    end
  end
  wait(function()
    return line_of("   ▸ 2 passed or skipped") ~= nil
  end, "its checks: " .. vim.inspect(tree_lines()))
  ok(line_of("     ✗ CI / build") < line_of("     ◌ CI / test"), "failed first: " .. vim.inspect(tree_lines()))
  eq(nil, line_of("     ✓ CI / lint"), "the passed ones are not listed")
  -- Those that did not pass fold too.
  api.nvim_win_set_cursor(twin, { line_of("   ▾ 1 failed, 1 running"), 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  ok(line_of("   ▸ 1 failed, 1 running"), "folded: " .. vim.inspect(tree_lines()))
  eq(nil, line_of("     ✗ CI / build"))
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  ok(line_of("     ✗ CI / build"), "and back")
  -- R runs the failed jobs of the PR again.
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys("R", "x", false)
  wait(function()
    return #received_any("dev/pr/rerun") == 1
  end, "run again")
  eq(12, received_any("dev/pr/rerun")[1].number)
  -- The workflows of a fork's PR that wait are told on a line, and A lets them run once confirmed.
  fake = read_fake()
  fake.awaiting = { "CI", "Lint" }
  write_fake()
  api.nvim_feedkeys("R", "x", false)
  wait(function()
    return line_of("   ◷ 2 workflows awaiting approval · A approves") ~= nil
  end, "those that wait: " .. vim.inspect(tree_lines()))
  ok(tree_lines()[2]:find(" ◷ 2", 1, true), "counted on the PR's line")
  answers["dev.confirm"] = { "approve and run" }
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys("A", "x", false)
  wait(function()
    return #received_any("dev/pr/approveRuns") == 1
  end, "approved")
  eq("dev: let 2 workflows of PR #12 run (CI, Lint)?", last_asked("dev.confirm").prompt)
  eq(true, received_any("dev/pr/approveRuns")[1].confirm)
  wait(function()
    return line_of("   ◷ 2 workflows awaiting approval · A approves") == nil
  end, "gone once they run")
  fake.awaiting = nil
  -- P brings the PR's tree to its head on GitHub; commits of the tree alone are asked about.
  answers["dev.confirm"] = { "take GitHub's" }
  notifications = {}
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys("P", "x", false)
  wait(function()
    return #received_any("dev/pr/sync") == 2
  end, "synced, then forced")
  eq(
    "dev: 2 commits of this tree are not in PR #12 as GitHub has it. Take GitHub's and leave them behind?",
    last_asked("dev.confirm").prompt
  )
  eq(true, received_any("dev/pr/sync")[2].force)
  wait(function()
    return notified(
      "PR #12 follows its head on GitHub, rewritten there; what this tree had is kept at refs/dev/backup/pr-12"
    )
  end, "said")
  -- K shows what the PR says of itself, gr asks its reviewers again, X closes it once confirmed.
  local shown_before = {}
  for _, w in ipairs(api.nvim_tabpage_list_wins(0)) do
    shown_before[w] = api.nvim_win_get_buf(w)
  end
  api.nvim_feedkeys("K", "x", false)
  wait(function()
    return vim.fn.bufnr("dev://pr/acme/widget#12") > 0
  end, "its description")
  local dbuf = vim.fn.bufnr("dev://pr/acme/widget#12")
  local function shown()
    return api.nvim_buf_get_lines(dbuf, 0, -1, false)
  end
  local head = {
    "# Add the widget",
    "",
    "#12 · open · me · feature into main · +12/-3",
    "https://github.com/acme/widget/pull/12",
    "",
    "Why it is needed.",
    "",
    "- one",
    "- two",
    "",
    "## review · bob · changes requested · 2026-01-02",
    "",
  }
  local tail = { "", "## comment · carol · 2026-01-04", "nice" }
  -- In a float with the cursor in it; the resolved thread is its line alone.
  local dwin = api.nvim_get_current_win()
  eq(dbuf, api.nvim_win_get_buf(dwin))
  ok(api.nvim_win_get_config(dwin).relative ~= "", "a float")
  local folded = vim.list_extend(vim.deepcopy(head), { "### thread · src/lib.rs:L3-5 · bob · resolved, 2 comments" })
  eq(vim.list_extend(folded, tail), shown())
  local stat = vim.tbl_map(function(m)
    return { api.nvim_buf_get_text(dbuf, m[2], m[3], m[2], m[4].end_col, {})[1], m[4].hl_group }
  end, api.nvim_buf_get_extmarks(dbuf, api.nvim_create_namespace("dev.pr.describe"), 0, -1, { details = true }))
  eq({ { "+12", "DevCheckPassed" }, { "-3", "DevCheckFailed" } }, stat, "added in green, deleted in red")
  api.nvim_win_set_cursor(dwin, { 13, 0 })
  api.nvim_feedkeys(vim.keycode("<Tab>"), "x", false)
  local open = vim.list_extend(vim.deepcopy(head), {
    "### thread · src/lib.rs:L3-5 · bob · resolved",
    "```diff",
    " c",
    "-d",
    "+e",
    "```",
    "**bob** · 2026-01-02",
    "why?",
    "",
    "**me** · 2026-01-03",
    "because",
  })
  eq(vim.list_extend(open, tail), shown())
  -- A thread the checkout does not know stays where it is read.
  notifications = {}
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return notified("this PR is not the one checked out here")
  end, "said")
  api.nvim_feedkeys("q", "x", false)
  ok(not api.nvim_win_is_valid(dwin), "closed")
  for w, b in pairs(shown_before) do
    if api.nvim_win_is_valid(w) and api.nvim_win_get_buf(w) ~= b then
      api.nvim_win_set_buf(w, b)
    end
  end
  api.nvim_set_current_win(twin)
  -- c writes a comment on the PR's conversation: posted once confirmed, kept when it is not.
  api.nvim_feedkeys("c", "x", false)
  local cwin = api.nvim_get_current_win()
  ok(cwin ~= twin and api.nvim_win_get_config(cwin).relative ~= "", "the comment editor")
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Thanks for the report!" })
  answers["dev.confirm"] = { "cancel" }
  vim.cmd.write()
  vim.wait(100)
  eq("dev: post this comment on PR #12?", last_asked("dev.confirm").prompt)
  eq(0, #received_any("dev/pr/say"), "nothing without a yes")
  ok(api.nvim_win_is_valid(cwin), "the text stays in its editor")
  answers["dev.confirm"] = { "post" }
  vim.cmd.write()
  wait(function()
    return #received_any("dev/pr/say") == 1
  end, "posted")
  local said = received_any("dev/pr/say")[1]
  eq({ 12, "Thanks for the report!", true }, { said.number, said.body, said.confirm })
  wait(function()
    return notified("commented on PR #12") and not api.nvim_win_is_valid(cwin)
  end, "said, and the editor closed")
  api.nvim_set_current_win(twin)
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys("gr", "x", false)
  wait(function()
    return #received_any("dev/pr/rerequest") == 1
  end, "asked again")
  answers["dev.confirm"] = { "close" }
  api.nvim_feedkeys("X", "x", false)
  wait(function()
    return vim.iter(received_any("dev/pr/close")):any(function(p)
      return p.number == 12 and p.confirm == true
    end)
  end, "closed once confirmed")
  api.nvim_win_set_cursor(twin, { line_of("   ▸ 2 passed or skipped"), 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  ok(line_of("     ✓ CI / lint") and line_of("     – docs"), "until asked: " .. vim.inspect(tree_lines()))
  -- Not ready to merge, it says why; merged anyway, it is as an admin and once confirmed.
  local checks = require("dev.pr.checks")
  local why = "   ◇ not ready to merge: a review is required, checks: 1 failed, 1 running"
  ok(line_of(why), "why it does not merge: " .. vim.inspect(tree_lines()))
  api.nvim_win_set_cursor(twin, { 2, 0 })
  answers["dev.confirm"] = { "merge as admin" }
  api.nvim_feedkeys("m", "x", false)
  wait(function()
    return vim.iter(received_any("dev/pr/merge")):any(function(p)
      return p.number == 12 and p.confirm == true and p.admin == true and p.repo == "acme/widget"
    end)
  end, "merged as an admin")
  -- A PR of a stack says where it is in it, and that its merge takes those under it.
  local in_stack = {
    counts = { failed = 0, cancelled = 0, running = 0, passed = 3, skipped = 0 },
    merge = { ready = true, why = "" },
    stack = { number = 38, position = 2, size = 5 },
  }
  eq(
    { " ⧉ 2/5", " ✓ 3", " ◆ merge" },
    vim.tbl_map(function(p)
      return p[1]
    end, checks.summary(in_stack)),
    "on the PR's line"
  )
  -- What its reviewers decided is said; that it cannot merge yet is not.
  local function marks(review, ready)
    local s = vim.tbl_extend("force", in_stack, { stack = false, review = review, merge = { ready = ready, why = "" } })
    return vim.tbl_map(function(p)
      return p[1]
    end, checks.summary(s))
  end
  eq({ " ✓ 3", " approved", " ◆ merge" }, marks("APPROVED", true))
  eq({ " ✓ 3", " changes requested" }, marks("CHANGES_REQUESTED", false))
  eq({ " ✓ 3" }, marks("REVIEW_REQUIRED", false))
  eq("◆ ready to merge", (checks.merge_line(in_stack)))
  eq("dev: merge PR #12 and the PRs under it in stack #38, 2 of 5?", checks.merge_question(12, in_stack))
  eq(
    "dev: merge PR #12 and the 2 open PRs under it in stack #38, 2 of 5 (#4, #5 draft)?",
    checks.merge_question(12, in_stack, { { number = 4, draft = false }, { number = 5, draft = true } }),
    "named when GitHub listed them"
  )
  eq("dev: merge PR #12?", checks.merge_question(12, in_stack, {}), "those under it are merged already")
  in_stack.stack.position = 1
  eq("dev: merge PR #12?", checks.merge_question(12, in_stack))
  in_stack.stack, in_stack.merge = nil, { ready = false, why = "a review is required" }
  eq(
    "dev: PR #12 is not ready: a review is required. Merge it anyway, as an admin?",
    checks.merge_question(12, in_stack)
  )
  -- What GitHub rewrote in a stack is signed again once confirmed, and what did not follow is said.
  answers["dev.confirm"] = { "sign and push" }
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys("gs", "x", false)
  wait(function()
    return vim.iter(received_any("dev/pr/resign")):any(function(p)
      return p.number == 12 and p.confirm == true
    end)
  end, "signed again once confirmed")
  eq(
    "dev: GitHub rewrote 3 commits of the stack (feature, top). Sign them again and push over GitHub's?",
    last_asked("dev.confirm").prompt
  )
  wait(function()
    return notified("signed 3 commits again on 2 branches\n/tmp/elsewhere: has commits of its own: pull it (P)")
  end, "said, with the tree that did not follow")
  -- Its tree is the workspace's own folder: nothing to delete. A worktree of its own is asked
  -- about, and goes when that is the answer.
  eq(nil, last_asked("dev.tree.delete"), "not asked for the home")
  local wt = base .. "/merged-wt"
  -- The tree still says the PR is open: the daemon has not asked GitHub since the merge.
  local stale = { path = wt, stack = { { pr = 12, state = "OPEN" } } }
  local merged = { root = wt, home = base .. "/merged-home", tree = stale, link = { pr = 12 } }
  checks.offer_removal(merged)
  wait(function()
    return last_asked("dev.tree.delete") ~= nil
  end, "asked about the worktree of the merged PR")
  eq({ "delete worktree", "keep" }, last_asked("dev.tree.delete").items)
  ok(last_asked("dev.tree.delete").prompt:find("^dev: PR #12 is merged%. Delete its worktree "), "the question")
  eq(0, #received_any("dev/workspace/removeTree"), "kept unless asked for")
  checks.offer_removal(vim.tbl_extend("force", merged, { tree = { path = wt, session = { id = "1" } } }))
  checks.offer_removal(vim.tbl_extend("force", merged, { tree = { path = wt, linked = true } }))
  local holds = { path = wt, stack = { { pr = 12, state = "MERGED" }, { pr = 13, state = "OPEN" } } }
  checks.offer_removal(vim.tbl_extend("force", merged, { tree = holds }))
  answers["dev.tree.delete"] = { "delete worktree" }
  checks.offer_removal(merged)
  wait(function()
    return got_any("dev/workspace/removeTree", { path = wt })
  end, "deleted once confirmed")
  eq(
    1,
    #received_any("dev/workspace/removeTree"),
    "a session's worktree, a linked folder and a tree with a PR still open are left alone"
  )
  wait(function()
    return line_of("   ◆ ready to merge") ~= nil
  end, "the light, once GitHub would merge: " .. vim.inspect(tree_lines()))
  -- A job is followed: its steps while it runs, then the log of what failed.
  checks.FOLLOW = 50
  api.nvim_win_set_cursor(twin, { line_of("     ◌ CI / test"), 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  local jbuf
  wait(function()
    jbuf = vim.fn.bufnr("dev://checks/acme/widget/12")
    return jbuf > 0 and api.nvim_buf_get_lines(jbuf, 0, 1, false)[1] == "◌ test · running"
  end, "the job that runs")
  eq(jbuf, api.nvim_get_current_buf(), "in the editor window")
  wait(function()
    return api.nvim_buf_get_lines(jbuf, 0, 1, false)[1] == "✗ test · failed"
  end, "followed until it is done")
  eq({
    "✗ test · failed",
    "https://github.com/acme/widget/actions/runs/9/job/12",
    "",
    "  ✓ Set up job",
    "  ✗ cargo test",
    "",
    "── log of the failed steps",
    "",
    "▸ cargo test",
    "  ▾ Run cargo test",
    "cargo test --workspace",
    "error[E0308]: mismatched types",
    "✗ Process completed with exit code 101.",
  }, api.nvim_buf_get_lines(jbuf, 0, -1, false))
  -- Hidden, the job's buffer is gone.
  api.nvim_win_set_buf(0, abuf)
  ok(not api.nvim_buf_is_valid(jbuf), "wiped once hidden")
  api.nvim_set_current_win(twin)
  api.nvim_win_set_cursor(twin, { 2, 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  tree.close()
  to_editor()
end)

test("the dots follow edits, and are mapped through uncommitted changes", function()
  api.nvim_buf_set_lines(abuf, 0, 0, false, { "x1", "x2" })
  eq({ 7, 14, 17, 22 }, vim.tbl_keys(dots(abuf)) and vim.fn.sort(vim.tbl_keys(dots(abuf)), "n"))
  -- Placed anew from HEAD, through the diff of the buffer.
  vim.cmd("DevPRRefresh")
  wait(function()
    return #received(ctx12, "dev/pr/threads") == fetches + 1 and dots(abuf)[22] ~= nil
  end, "the refresh")
  eq(true, received(ctx12, "dev/pr/threads")[fetches + 1].refresh)
  eq({ 7, 14, 17, 22 }, vim.fn.sort(vim.tbl_keys(dots(abuf)), "n"))
end)

test("next and previous thread", function()
  api.nvim_win_set_cursor(0, { 1, 0 })
  threads.jump(1)
  eq(7, api.nvim_win_get_cursor(0)[1])
  threads.jump(1)
  eq(14, api.nvim_win_get_cursor(0)[1])
  threads.jump(-1)
  eq(7, api.nvim_win_get_cursor(0)[1])
end)

test("the conversation float, and a reply", function()
  api.nvim_win_set_cursor(0, { 7, 0 })
  threads.open_at_cursor()
  local lines = float_lines()
  eq("## src/a.lua:5 · unresolved", lines[1])
  ok(vim.tbl_contains(lines, "**bob** · " .. require("dev.pr.util").ago("2026-12-01T10:00:00Z")), "author and time")
  ok(vim.tbl_contains(lines, "Why change this?") and vim.tbl_contains(lines, "Second line"), "the body")
  ok(not vim.iter(lines):any(function(l)
    return l:find("https://", 1, true) ~= nil
  end), "no link: gx opens it")
  vim.api.nvim_feedkeys("r", "x", false)
  local editor_lines, win = float_lines()
  ok(win ~= nil and api.nvim_get_current_win() == win, "the editor is focused")
  eq(false, vim.b.completion, "no completion menu over a comment")
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Because the spec says so." })
  vim.cmd.write()
  wait(function()
    return #received(ctx12, "dev/pr/reply") == 1
  end, "the reply")
  eq({ root = ctx12, thread = "T1", body = "Because the spec says so." }, received(ctx12, "dev/pr/reply")[1])
  wait(function()
    return notified("comment saved in the pending review (2 waiting)")
  end, "said where it went")
  wait(function()
    return sign(abuf, 7) == "●+"
  end, "a sign of its own on the thread's line")
  eq("●", sign(abuf, 14), "a thread alone")
  wait(function()
    local l = float_lines()
    return l and vim.tbl_contains(l, "**me** · pending · e edit · d discard · S send now")
  end, "the pending reply in the conversation")
  ok(editor_lines ~= nil, "editor was shown")
end)

test("resolving asks first, then sends confirm", function()
  local _, win = float_lines()
  api.nvim_set_current_win(win)
  api.nvim_win_set_cursor(win, { 1, 0 })
  answers["dev.confirm"] = { "cancel" }
  vim.api.nvim_feedkeys("R", "x", false)
  wait(function()
    return last_asked("dev.confirm") and #answers["dev.confirm"] == 0
  end, "the question")
  vim.wait(50)
  eq(0, #received(ctx12, "dev/pr/resolve"), "nothing sent when cancelled")
  eq("dev: resolve this thread on GitHub (src/a.lua:5)?", last_asked("dev.confirm").prompt)
  eq(
    " r reply · R resolve · i ask the agent · gx open · q close ",
    api.nvim_win_get_config(win).footer[1][1],
    "the keys"
  )
  answers["dev.confirm"] = { "resolve" }
  vim.api.nvim_feedkeys("R", "x", false)
  wait(function()
    return #received(ctx12, "dev/pr/resolve") == 1
  end, "the resolve")
  eq({ root = ctx12, thread = "T1", resolved = true, confirm = true }, received(ctx12, "dev/pr/resolve")[1])
  wait(function()
    return (float_lines() or {})[1] == "## src/a.lua:5 · resolved"
  end, "the resolved state")
  eq(
    " r reply · R unresolve · i ask the agent · gx open · q close ",
    api.nvim_win_get_config(win).footer[1][1],
    "R unresolves now"
  )
  close_floats()
end)

test("a PR is marked ready for review, then a draft again, each once confirmed", function()
  to_editor()
  local c = context.current()
  eq(12, c and c.number, "in the PR's context")
  local was = c.draft
  c.draft = true
  answers["dev.confirm"] = { "cancel" }
  vim.cmd("DevPRReady")
  wait(function()
    return last_asked("dev.confirm").prompt == "dev: mark PR #12 ready for review? Its reviewers are told"
  end, "asked first")
  vim.wait(50)
  eq(0, #received(ctx12, "dev/pr/ready"), "nothing sent when cancelled")
  answers["dev.confirm"] = { "mark ready" }
  vim.cmd("DevPRReady")
  wait(function()
    return notified("PR #12 is ready for review")
  end, "said")
  eq({ root = ctx12, ready = true, confirm = true }, received(ctx12, "dev/pr/ready")[1])
  answers["dev.confirm"] = { "back to draft" }
  vim.cmd("DevPRReady")
  wait(function()
    return notified("PR #12 is a draft again")
  end, "and back")
  eq("dev: turn PR #12 back into a draft?", last_asked("dev.confirm").prompt)
  eq({ root = ctx12, ready = false, confirm = true }, received(ctx12, "dev/pr/ready")[2])
  c.draft = was
end)

test("a pending reply is edited and discarded from the conversation", function()
  to_editor()
  api.nvim_set_current_buf(abuf)
  api.nvim_win_set_cursor(0, { 7, 0 })
  threads.open_at_cursor()
  local lines, win = float_lines()
  local row = vim.fn.index(lines, "**me** · pending · e edit · d discard · S send now") + 1
  ok(row > 0, "the pending reply is shown")
  api.nvim_win_set_cursor(win, { row + 2, 0 })
  vim.api.nvim_feedkeys("e", "x", false)
  local text = float_lines()
  eq({ "Because the spec says so." }, text, "the editor starts from the reply")
  api.nvim_buf_set_lines(0, 0, -1, false, { "Because the spec says so (section 2)." })
  vim.cmd.write()
  wait(function()
    return #received(ctx12, "dev/pr/edit") == 1
  end, "the edit")
  eq({ root = ctx12, id = "p2", body = "Because the spec says so (section 2)." }, received(ctx12, "dev/pr/edit")[1])
  wait(function()
    return vim.tbl_contains(float_lines() or {}, "Because the spec says so (section 2).")
  end, "the edited reply")
  _, win = float_lines()
  api.nvim_set_current_win(win)
  api.nvim_win_set_cursor(win, { row + 2, 0 })
  answers["dev.confirm"] = { "discard" }
  vim.api.nvim_feedkeys("d", "x", false)
  wait(function()
    return #received(ctx12, "dev/pr/discard") == 1
  end, "the discard")
  eq("dev: discard your pending comment on src/a.lua:5?", last_asked("dev.confirm").prompt)
  wait(function()
    return not vim.tbl_contains(float_lines() or {}, "**me** · pending · e edit · d discard · S send now")
  end, "the reply gone")
  close_floats()
  -- Replied again, for the submit.
  fake = read_fake()
  table.insert(fake.pending, {
    id = "p3",
    path = "src/a.lua",
    line = 5,
    side = "RIGHT",
    body = "Because the spec says so.",
    in_reply_to = "T1",
  })
  fake.next = 3
  write_fake()
  threads.reload_pending(ctx12)
end)

test("S in the comment editor sends the reply at once, outside the review, once confirmed", function()
  to_editor()
  api.nvim_set_current_buf(abuf)
  api.nvim_win_set_cursor(0, { 7, 0 })
  threads.open_at_cursor()
  local replies = #received(ctx12, "dev/pr/reply")
  vim.api.nvim_feedkeys("r", "x", false)
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Sent now." })
  answers["dev.confirm"] = { "cancel" }
  vim.api.nvim_feedkeys("S", "x", false)
  vim.wait(50)
  eq("dev: post this reply on GitHub now, on its own?", last_asked("dev.confirm").prompt)
  eq(replies, #received(ctx12, "dev/pr/reply"), "nothing without a yes")
  answers["dev.confirm"] = { "send now" }
  vim.api.nvim_feedkeys("S", "x", false)
  wait(function()
    return #received(ctx12, "dev/pr/send") == 1
  end, "sent")
  eq("Sent now.", received(ctx12, "dev/pr/reply")[replies + 1].body, "saved first")
  local sent = received(ctx12, "dev/pr/send")[1]
  eq({ ctx12, true }, { sent.root, sent.confirm })
  wait(function()
    return notified("comment sent")
  end, "said")
  close_floats()
end)

test("a thread goes to the prompt from its conversation; picked in the list, it is shown where it is", function()
  to_editor()
  api.nvim_set_current_buf(abuf)
  api.nvim_win_set_cursor(0, { 7, 0 })
  threads.open_at_cursor()
  local _, win = float_lines()
  api.nvim_set_current_win(win)
  vim.api.nvim_feedkeys("i", "x", false)
  local input = api.nvim_win_get_buf(panel.input_win())
  local typed = api.nvim_buf_get_lines(input, 0, -1, false)
  ok(vim.tbl_contains(typed, "Review thread on `src/a.lua:5` of PR #12:"), "where it is: " .. vim.inspect(typed))
  ok(vim.tbl_contains(typed, "> **bob**: Why change this?"), "what was said: " .. vim.inspect(typed))
  eq(panel.input_win(), api.nvim_get_current_win(), "ready to type")
  ok(float_lines() == nil, "the conversation is closed")
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(input, 0, -1, false, {})

  to_editor()
  api.nvim_win_set_cursor(0, { 1, 0 })
  answers["dev.pr.threads"] = { "● src/a.lua:18  Why remove a18?  [unresolved]" }
  threads.list()
  wait(function()
    local lines = float_lines()
    return lines ~= nil and lines[1] == "## src/a.lua:18 · unresolved · on the old side"
  end, "the conversation of the thread picked")
  local row = api.nvim_win_get_cursor(vim.fn.bufwinid(abuf))[1]
  eq("●", sign(abuf, row), "the cursor on its line")
  close_floats()
  to_editor()
end)

test("a comment on lines mapped back to HEAD", function()
  to_editor()
  api.nvim_set_current_buf(abuf)
  threads.comment(1, 1)
  wait(function()
    return notified("line 1 has uncommitted changes")
  end, "the refusal of an uncommitted line")
  -- Buffer lines 7-8 are HEAD lines 5-6.
  threads.comment(7, 8)
  wait(function()
    return float_lines() ~= nil
  end, "the editor")
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Two lines here." })
  vim.cmd.write()
  wait(function()
    return #received(ctx12, "dev/pr/comment") == 1
  end, "the comment")
  eq(
    { root = ctx12, path = "src/a.lua", line = 6, start_line = 5, side = "RIGHT", body = "Two lines here." },
    received(ctx12, "dev/pr/comment")[1]
  )
  wait(function()
    return notified("comment saved in the pending review (3 waiting)")
  end, "said on every save")
  wait(function()
    return float_lines() == nil
  end, "the editor closing once saved")
end)

test("a suggestion holds the HEAD lines its comment spans, the cursor in it", function()
  api.nvim_set_current_buf(abuf)
  -- Buffer lines 7-8 are HEAD lines 5-6; then a7 deleted in the buffer, lines 8-9 span HEAD 6-8.
  threads.comment(7, 8, true)
  wait(function()
    return float_lines() ~= nil
  end, "the editor")
  local lines, win = float_lines()
  eq({ "```suggestion", "A5", "a6", "```" }, lines, "the lines in a block")
  eq({ 2, 0 }, api.nvim_win_get_cursor(win), "the cursor on its first line")
  eq(win, api.nvim_get_current_win(), "in the editor")
  eq("n", api.nvim_get_mode().mode, "to edit the lines")
  eq(" suggestion on src/a.lua:5-6 ", api.nvim_win_get_config(win).title[1][1], "titled")
  close_floats()
  local kept, modified = api.nvim_buf_get_lines(abuf, 0, -1, false), vim.bo[abuf].modified
  eq("a7", kept[9], "a7 at buffer line 9")
  api.nvim_buf_set_lines(abuf, 8, 9, false, {})
  threads.comment(8, 9, true)
  wait(function()
    return (float_lines() or {})[1] == "```suggestion"
  end, "the editor on a range with a deleted line")
  lines = float_lines()
  eq({ "```suggestion", "a6", "a7", "a8", "```" }, lines, "every HEAD line the range spans")
  api.nvim_buf_set_lines(0, 1, 4, false, { "a6", "a7 = 7", "a8" })
  vim.cmd.write()
  wait(function()
    return #received(ctx12, "dev/pr/comment") == 2
  end, "the suggestion")
  eq({
    root = ctx12,
    path = "src/a.lua",
    line = 8,
    start_line = 6,
    side = "RIGHT",
    body = "```suggestion\na6\na7 = 7\na8\n```",
  }, received(ctx12, "dev/pr/comment")[2], "the comment spans exactly the lines of the block")
  wait(function()
    return float_lines() == nil
  end, "the editor closing once saved")
  api.nvim_buf_set_lines(abuf, 0, -1, false, kept)
  vim.bo[abuf].modified = modified
  -- Out of the pending review again, for the tests after.
  fake = read_fake()
  table.remove(fake.pending)
  write_fake()
  threads.reload_pending(ctx12)
end)

test("a comment on lines the PR deleted, read in a float of their own", function()
  to_editor()
  api.nvim_set_current_buf(abuf)
  api.nvim_win_set_cursor(0, { 1, 0 })
  threads.old()
  wait(function()
    return notified("the PR deletes no line here")
  end, "said where nothing was deleted")
  -- Buffer line 7 is HEAD line 5, which replaced a5.
  api.nvim_win_set_cursor(0, { 7, 0 })
  threads.old()
  wait(function()
    return float_lines() ~= nil
  end, "the deleted lines")
  local lines, win = float_lines()
  eq({ "a5" }, lines)
  eq(win, api.nvim_get_current_win(), "the cursor in them")
  eq(" deleted · src/a.lua:5 ", api.nvim_win_get_config(win).title[1][1], "titled")
  api.nvim_feedkeys("c", "x", false)
  wait(function()
    local _, w = float_lines()
    return w ~= nil and w ~= win
  end, "the editor")
  eq(" comment on src/a.lua:5, deleted ", api.nvim_win_get_config(select(2, float_lines())).title[1][1])
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Why not keep it?" })
  vim.cmd.write()
  local function sent()
    return vim.iter(received(ctx12, "dev/pr/comment")):find(function(p)
      return p.side == "LEFT"
    end)
  end
  wait(sent, "the comment")
  eq({ root = ctx12, path = "src/a.lua", line = 5, side = "LEFT", body = "Why not keep it?" }, sent())
  wait(function()
    return float_lines() == nil
  end, "the editor closing once saved")
  fake = read_fake()
  table.remove(fake.pending)
  write_fake()
  threads.reload_pending(ctx12)
end)

local draft_key = "comment:src/a.lua:18"

test("a refused comment keeps its text, across a close and a restart", function()
  api.nvim_set_current_buf(abuf)
  -- Buffer line 20 is HEAD line 18, out of the PR's diff.
  threads.comment(20, 20)
  wait(function()
    return float_lines() ~= nil
  end, "the editor")
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Out of the diff." })
  vim.cmd.write()
  wait(function()
    return notified("is not in the PR's diff")
  end, "the refusal")
  local lines, win = float_lines()
  eq({ "Out of the diff." }, lines, "the text stays")
  ok(api.nvim_win_get_config(win).footer[1][1]:find("not in the PR's diff", 1, true), "the message in the editor")
  vim.api.nvim_feedkeys("q", "x", false)
  eq(nil, float_lines(), "closed")
  api.nvim_set_current_buf(abuf)
  threads.comment(20, 20)
  wait(function()
    return float_lines() ~= nil
  end, "the editor again")
  eq({ "Out of the diff." }, (float_lines()), "the text is back")
  close_floats()
  local f = assert(io.open(vim.fn.stdpath("state") .. "/dev/pr-drafts.json"))
  local drafts = vim.json.decode(f:read("*a"))
  f:close()
  eq("Out of the diff.", drafts[ctx12][draft_key].text, "on disk")
  -- A fresh editor module, as after a restart, reads it back.
  vim.cmd("bwipeout! " .. vim.fn.fnameescape(("dev://pr/%s/%s"):format(ctx12, draft_key)))
  package.loaded["dev.pr.editor"] = nil
  local fresh = require("dev.pr.editor")
  local e = fresh.open({ root = ctx12, key = draft_key, title = "t", send = function() end })
  eq({ "Out of the diff." }, api.nvim_buf_get_lines(e.buf, 0, -1, false))
  close_floats()
end)

test("submit: what is posted, the summary, the kind, then one confirmation naming the PR", function()
  local before = #received(ctx12, "dev/pr/submit")
  local asked = #received_any("dev/pr/checks")
  -- Dismissed at the first step.
  answers["dev.pr.submit"] = { "cancel" }
  vim.cmd("DevPRSubmit")
  wait(function()
    return last_asked("dev.pr.submit") ~= nil and #answers["dev.pr.submit"] == 0
  end, "the first step")
  ok(notified("review of acme/widget#12: 2 new comments, 1 reply"), "the counts")
  ok(notified("  src/a.lua:15  my pending note"), "each comment")
  ok(notified("  src/a.lua:5-6  Two lines here."), "a range")
  ok(notified("  src/a.lua:5  ↳ Because the spec says so."), "a reply")
  -- Cancelled at the kind.
  answers["dev.pr.submit"] = { "continue" }
  answers["dev.pr.event"] = { "cancel" }
  vim.cmd("DevPRSubmit")
  wait(function()
    return #answers["dev.pr.event"] == 0
  end, "the kind")
  eq({ "Comment", "Approve", "Request changes", "cancel" }, last_asked("dev.pr.event").items)
  -- Cancelled at the confirmation.
  answers["dev.pr.submit"] = { "continue" }
  answers["dev.pr.event"] = { "Request changes" }
  answers["dev.confirm"] = { "cancel" }
  vim.cmd("DevPRSubmit")
  wait(function()
    return #answers["dev.confirm"] == 0
  end, "the confirmation")
  eq("Post this review on acme/widget#12?", last_asked("dev.confirm").prompt)
  eq({ "post", "cancel" }, last_asked("dev.confirm").items)
  vim.wait(50)
  eq(before, #received(ctx12, "dev/pr/submit"), "nothing sent before the confirmation")
  -- The summary, edited on the way.
  answers["dev.pr.submit"] = { "edit the summary", "continue" }
  answers["dev.pr.event"] = { "Comment" }
  answers["dev.confirm"] = { "post" }
  vim.cmd("DevPRSubmit")
  wait(function()
    return float_lines() ~= nil
  end, "the summary editor")
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Looks good overall." })
  vim.cmd.write()
  wait(function()
    return #received(ctx12, "dev/pr/submit") == before + 1
  end, "the submit")
  eq({ { root = ctx12, body = "Looks good overall." } }, received(ctx12, "dev/pr/body"))
  eq({ root = ctx12, event = "COMMENT", confirm = true }, received(ctx12, "dev/pr/submit")[before + 1])
  wait(function()
    return notified("review posted: " .. URL .. "#pullrequestreview-1")
  end, "the URL")
  eq({}, read_fake().pending)
  wait(function()
    return #received_any("dev/pr/checks") > asked
  end, "the PR's line in the review tree is asked for again")
  -- Nothing pending, after a review that was posted: an approval is offered at once.
  answers["dev.pr.submit"] = { "approve" }
  answers["dev.confirm"] = { "approve" }
  vim.cmd("DevPRSubmit")
  wait(function()
    return #received(ctx12, "dev/pr/submit") == before + 2
  end, "the approval")
  eq({ "approve", "edit the summary", "cancel" }, last_asked("dev.pr.submit").items)
  eq("Approve acme/widget#12?", last_asked("dev.confirm").prompt)
  eq({ root = ctx12, event = "APPROVE", confirm = true }, received(ctx12, "dev/pr/submit")[before + 2])
end)

test("a failed submit says nothing local is lost", function()
  fake = read_fake()
  fake.pending = { { id = "p9", path = "src/a.lua", line = 3, side = "RIGHT", body = "again" } }
  fake.submit_error = "nothing was posted: HTTP 502"
  write_fake()
  answers["dev.pr.submit"] = { "continue" }
  answers["dev.pr.event"] = { "Approve" }
  answers["dev.confirm"] = { "post" }
  vim.cmd("DevPRSubmit")
  wait(function()
    return notified("nothing was posted: HTTP 502 · nothing local is lost")
  end, "the failure")
  for _, p in ipairs(received(ctx12, "dev/pr/submit")) do
    eq(true, p.confirm, "never without confirm")
  end
end)

test("the poller's news: threads drawn anew, a moved head told, the label follows the PR's state", function()
  to_editor()
  ok(context.switch(ctx12), "in PR #12")
  local buf = abuf
  api.nvim_buf_call(buf, function()
    vim.cmd("silent edit!")
  end)
  api.nvim_set_current_buf(buf)
  wait(function()
    return dots(buf)[5] ~= nil
  end, "the dots")
  local before = #received(ctx12, "dev/pr/threads")
  fake = read_fake()
  table.insert(fake.threads, {
    id = "T5",
    path = "src/a.lua",
    line = 3,
    side = "RIGHT",
    resolved = false,
    outdated = false,
    comments = { comment("C5", "dan", "New here") },
  })
  write_fake()
  local head = git(ctx12, "rev-parse", "HEAD")
  daemon_says("dev/context/changed", { root = ctx12, repo = "acme/widget", number = 12, changes = { "threads" } })
  wait(function()
    return dots(buf)[3] ~= nil
  end, "the new thread's dot")
  eq({ root = ctx12 }, received(ctx12, "dev/pr/threads")[before + 1], "the daemon's cache, fresh already")
  daemon_says(
    "dev/context/changed",
    { root = ctx12, repo = "acme/widget", number = 12, changes = { "head" }, head = "abcdef1234567" }
  )
  wait(function()
    return notified("acme/widget#12 rewritten on GitHub, with commits here that were not pushed · P takes it")
  end, "the head told: the tree has commits of its own")
  eq(head, git(ctx12, "rev-parse", "HEAD"), "nothing pulled")
  -- Nothing in their way, the new commits are taken; with an unsaved buffer of the tree, told.
  local function moved(to)
    daemon_says(
      "dev/context/changed",
      { root = ctx12, repo = "acme/widget", number = 12, changes = { "head" }, head = to }
    )
  end
  fake = read_fake()
  fake.sync_state = "forwarded"
  write_fake()
  local synced = #received(ctx12, "dev/pr/sync")
  moved("1111111aaaaaaa")
  wait(function()
    return notified("acme/widget#12: took 2 new commits of the PR")
  end, "taken")
  eq(synced + 1, #received(ctx12, "dev/pr/sync"))
  vim.cmd.edit(vim.fn.fnameescape(ctx12 .. "/src/a.lua"))
  api.nvim_buf_set_lines(0, 0, 0, false, { "-- not written" })
  moved("2222222bbbbbbb")
  wait(function()
    return notified("acme/widget#12: new commits on the PR (head 2222222); pull them when you want them")
  end, "told, for the buffer that is not written")
  eq(synced + 1, #received(ctx12, "dev/pr/sync"), "not asked for")
  vim.cmd("edit!")
  -- A head rewritten there is taken as well, unless the tree has commits never pushed: told then.
  eq(nil, received(ctx12, "dev/pr/sync")[synced + 1].forward, "a rewrite may be taken")
  fake = read_fake()
  fake.sync_state = "diverged"
  write_fake()
  moved("3333333ccccccc")
  wait(function()
    return notified("acme/widget#12 rewritten on GitHub, with commits here that were not pushed · P takes it")
  end, "a rewrite over commits of the tree's own is told, not taken")
  -- The line of a PR says its tree is behind, and how.
  local function behind(b)
    local counts = { failed = 0, cancelled = 0, running = 0, passed = 0, skipped = 0 }
    return vim.tbl_map(function(part)
      return part[1]
    end, require("dev.pr.checks").summary({ counts = counts, behind = b }))
  end
  eq({ " ↓2" }, behind({ kind = "forward", commits = 2 }))
  eq({ " ↓ rewritten" }, behind({ kind = "rewritten" }))
  eq({ " ↓" }, behind({ kind = "moved" }))
  eq({}, behind(nil))
  fake = read_fake()
  fake.sync_state = nil
  write_fake()
  daemon_says(
    "dev/context/changed",
    { root = ctx12, repo = "acme/widget", number = 12, changes = { "draft" }, draft = true }
  )
  wait(function()
    return pr.label() == "acme/widget#12 draft"
  end, "the label: draft")
  ok(notified("acme/widget#12 is draft now"), "told once")
  daemon_says(
    "dev/context/changed",
    { root = ctx12, repo = "acme/widget", number = 12, changes = { "state", "draft" }, state = "MERGED", draft = false }
  )
  wait(function()
    return pr.label() == "acme/widget#12 merged"
  end, "the label: merged")
  daemon_says(
    "dev/context/changed",
    { root = ctx12, repo = "acme/widget", number = 12, changes = { "state" }, state = "OPEN" }
  )
  wait(function()
    return pr.label() == "acme/widget#12"
  end, "open again")
  fake = read_fake()
  table.remove(fake.threads)
  write_fake()
  threads.fetch(ctx12, false)
end)

test("a branch context: started from the picker, no thread, then its draft PR once confirmed", function()
  answers["dev.pr"] = { picker.NEW }
  inputs = { "acme/widget", "feat-x", "" }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == feat
  end, "the switch to the branch")
  eq("acme/widget", input_asked[1].default, "the repository of the context the editor was in")
  eq("dev new branch: branch name> ", input_asked[2].prompt)
  ok(got_any("dev/context/open", { repo = "acme/widget", branch = "feat-x" }), "opened as a branch")
  eq("acme/widget:feat-x", pr.label())
  eq("feat-x → main", context.walk_name(feat), "its GitHub walk: the branch against its base")
  vim.cmd("DevPRThreads")
  ok(notified("this branch has no PR yet: no thread"), "no thread without a PR")
  vim.cmd("DevPRCreate")
  local _, win = float_lines()
  ok(win, "the editor")
  eq(" draft PR of acme/widget:feat-x → main · first line: title ", api.nvim_win_get_config(win).title[1][1])
  vim.cmd.stopinsert()
  api.nvim_buf_set_lines(0, 0, -1, false, { "Add feat-x", "", "Why it matters." })
  answers["dev.confirm"] = { "cancel" }
  vim.cmd.write()
  wait(function()
    return #answers["dev.confirm"] == 0
  end, "the confirmation")
  eq("dev: push feat-x to acme/widget and open a draft PR feat-x → main?", last_asked("dev.confirm").prompt)
  eq({ "push and open the draft PR", "cancel" }, last_asked("dev.confirm").items)
  wait(function()
    return (api.nvim_win_get_config(win).footer or { {} })[1][1]:find("not created", 1, true) ~= nil
  end, "said in the editor")
  eq({}, received_any("dev/context/createPr"), "nothing sent without the answer")
  eq({ "Add feat-x", "", "Why it matters." }, (float_lines()), "the text kept")
  answers["dev.confirm"] = { "push and open the draft PR" }
  api.nvim_set_current_win(win)
  vim.cmd.write()
  wait(function()
    return #received_any("dev/context/createPr") == 1
  end, "the creation")
  eq(
    { root = feat, title = "Add feat-x", body = "Why it matters.", confirm = true },
    received_any("dev/context/createPr")[1]
  )
  wait(function()
    return pr.label() == "acme/widget#40 draft"
  end, "the context is the PR now")
  ok(notified("opened the draft PR acme/widget#40: https://github.com/acme/widget/pull/40"), "told")
  eq("PR #40", context.walk_name(feat))
  eq(nil, float_lines(), "the editor gone")
  vim.cmd.stopinsert()
end)

test("a branch context whose PR was opened elsewhere becomes that PR", function()
  local featy = worktrees .. "/acme/widget/feat-y"
  local opened = false
  context.open({ repo = "acme/widget", branch = "feat-y" }, function()
    opened = true
  end)
  wait(function()
    return opened and vim.fn.getcwd() == featy
  end, "the branch context")
  fake = read_fake()
  for _, c in ipairs(fake.contexts) do
    if c.path == featy then
      c.number = 41
    end
  end
  write_fake()
  daemon_says("dev/context/changed", { root = featy, repo = "acme/widget", number = 41, changes = { "pr" } })
  wait(function()
    return pr.label() == "acme/widget#41"
  end, "the label")
  ok(notified("acme/widget:feat-y is acme/widget#41 now"), "told")
end)

test("a PR by reference: its repository cloned first, the progress in one message", function()
  progress = {}
  vim.cmd("DevPR acme/gadget#3")
  wait(function()
    return vim.fn.getcwd() == gadget3
  end, "the switch to acme/gadget#3")
  eq({
    {
      id = "dev.clone.acme/gadget",
      text = "cloning acme/gadget: Receiving objects 40%",
      status = "running",
      percent = 40,
      source = "dev",
    },
    {
      id = "dev.clone.acme/gadget",
      text = "cloning acme/gadget: Receiving objects 100%",
      status = "running",
      percent = 100,
      source = "dev",
    },
    { id = "dev.clone.acme/gadget", text = "cloned acme/gadget", status = "success", percent = 100, source = "dev" },
  }, progress)
  vim.cmd("DevPR https://github.com/acme/widget/pull/1")
  wait(function()
    return vim.fn.getcwd() == ctx1
  end, "a URL")
  vim.cmd("DevPR acme/widget#nope")
  wait(function()
    return notified("cannot open acme/widget#nope: acme/widget#nope is no PR reference")
  end, "a bad reference")
  eq(ctx1, vim.fn.getcwd(), "nothing changed")
end)

test("nothing PR-related depends on the working directory or a buffer's repository", function()
  local listed, prs, err = context.lists()
  local before = picker.entries(listed, prs, err, context.here())
  local label = pr.label()
  -- The clone is acme/widget's, on main: what it is says nothing.
  vim.cmd.cd(clone)
  local buf = edit(clone .. "/src/a.lua")
  eq(
    vim.tbl_map(function(e)
      return e.text
    end, before),
    vim.tbl_map(function(e)
      return e.text
    end, picker.entries(listed, prs, err, context.here())),
    "the same picker"
  )
  eq(label, pr.label(), "the same label")
  eq({}, dots(buf), "no thread")
  threads.comment(3, 3)
  ok(notified("comments go on lines of a file of a PR context"), "no comment")
  vim.cmd.cd(ctx1)
  vim.cmd("bwipeout")
end)

test("removing a context asks, shows a refusal, and forces only after two more answers", function()
  answers["dev.confirm"] = { "remove", "remove anyway", "cancel" }
  vim.cmd("DevPRRemove acme/widget#7")
  wait(function()
    return #answers["dev.confirm"] == 0
  end, "the questions")
  vim.wait(50)
  eq("dev: remove the context of acme/widget#7 (" .. tilde(ctx7) .. ")?", asked[#asked - 2].prompt)
  eq(
    "dev: the context at " .. ctx7 .. " is kept: it has uncommitted changes. Remove it anyway?",
    asked[#asked - 1].prompt
  )
  eq({ { root = ctx7 } }, received_any("dev/context/remove"))
  answers["dev.confirm"] = { "remove", "remove anyway", "yes, lose it" }
  vim.cmd("DevPRRemove acme/widget#7")
  wait(function()
    return got_any("dev/context/remove", { root = ctx7, force = true })
  end, "the forced removal")
  wait(function()
    return notified("removed the context of acme/widget#7")
  end, "the removal")
  ok(not vim.uv.fs_stat(ctx7), "gone")
end)

test("a context of old is listed as legacy, and removed the same way", function()
  answers["dev.confirm"] = { "remove" }
  vim.cmd("DevPRRemove " .. vim.fn.fnameescape(legacy))
  wait(function()
    return notified("removed the context of " .. tilde(legacy))
  end, "the removal")
  ok(got_any("dev/context/remove", { root = legacy }), "by its path")
  eq("dev: remove the context of " .. tilde(legacy) .. " (" .. tilde(legacy) .. ")?", last_asked("dev.confirm").prompt)
end)

test("sweep refuses with unsaved changes in a PR context, then says what went and what stayed", function()
  ok(context.switch(ctx12), "in PR #12")
  local buf = edit(ctx12 .. "/src/a.lua")
  api.nvim_buf_set_lines(buf, 0, 0, false, { "unsaved" })
  vim.cmd("DevPRSweep")
  wait(function()
    return notified("not sweeping the PR contexts: unsaved changes in")
  end, "the refusal")
  vim.cmd("silent edit!")
  fake = read_fake()
  fake.sweep = { removed = {}, kept = { { repo = "acme/widget", number = 12, path = ctx12, reason = "open" } } }
  write_fake()
  vim.cmd("DevPRSweep")
  wait(function()
    return notified("no context removed\nkept acme/widget#12: open")
  end, "the sweep report")
end)

test("leaving a context stops its language servers left without a buffer, not dev's", function()
  local id = assert(vim.lsp.start({
    name = "other-ls",
    cmd = { vim.v.progpath, "--clean", "-l", plugin .. "/tests/fake_server.lua" },
    root_dir = ctx12,
  }, { attach = false }))
  wait(function()
    return vim.lsp.get_client_by_id(id).initialized
  end, "the server")
  ok(context.switch(proj), "switched")
  wait(function()
    return notified("stopped 1 language server of acme/widget#12")
  end, "the message")
  wait(function()
    return vim.lsp.get_client_by_id(id) == nil or vim.lsp.get_client_by_id(id):is_stopped()
  end, "the server stopping")
  ok(conn.get(ctx12) ~= nil, "dev's client of the context runs on")
end)

test("a sweep that removes the current context goes back where the editor was before", function()
  ok(context.switch(ctx12), "in PR #12")
  fake = read_fake()
  fake.sweep = { removed = { { repo = "acme/widget", number = 12, path = ctx12 } }, kept = {} }
  write_fake()
  local function errors()
    return #vim.tbl_filter(function(n)
      return n.level == vim.log.levels.ERROR
    end, notifications)
  end
  local before = errors()
  vim.cmd("DevPRSweep")
  wait(function()
    return notified("removed the contexts of acme/widget#12")
  end, "the sweep report")
  eq(proj, vim.fn.getcwd())
  ok(not vim.uv.fs_stat(ctx12), "the context is gone")
  ok(not vim.uv.fs_stat(context.session_file(ctx12)), "and its session")
  eq(before, errors(), "no error")
end)

test("removing the current context leaves it only once it is removed", function()
  vim.cmd("DevPR acme/widget#1")
  wait(function()
    return vim.fn.getcwd() == ctx1
  end, "in PR #1")
  fake = read_fake()
  fake.remove_refusal = "the context at "
    .. ctx1
    .. " is kept: it has uncommitted changes; remove it with force to lose that"
  write_fake()
  answers["dev.confirm"] = { "remove", "cancel" }
  vim.cmd("DevPRRemove")
  wait(function()
    return #answers["dev.confirm"] == 0
  end, "the questions")
  vim.wait(50)
  ok(got_any("dev/context/remove", { root = ctx1 }), "asked the daemon")
  eq(ctx1, vim.fn.getcwd(), "refused, then cancelled: still where he was")
  ok(vim.uv.fs_stat(ctx1), "the context is there")
  answers["dev.confirm"] = { "remove", "remove anyway", "yes, lose it" }
  vim.cmd("DevPRRemove")
  wait(function()
    return notified("removed the context of acme/widget#1")
  end, "the removal")
  eq(proj, vim.fn.getcwd(), "back where the editor was before")
  ok(not vim.uv.fs_stat(ctx1), "the context is gone")
end)

test("a context is labelled from the PR state the daemon keeps with it, the PR list aside", function()
  local opened
  context.open({ ref = "acme/widget#1" }, function(c)
    opened = c
  end)
  wait(function()
    return opened ~= nil and vim.fn.getcwd() == ctx1
  end, "the context of the closed PR")
  eq("CLOSED", opened.state, "in the open answer")
  eq("acme/widget#1 closed", pr.label(ctx1), "closed from the start, with no poll")
  -- The load after the switch, done.
  loaded()
  fake = read_fake()
  for _, c in ipairs(fake.contexts) do
    if c.path == ctx1 then
      c.state, c.draft, c.dirty, c.ahead = "OPEN", true, true, 1
    end
  end
  write_fake()
  loaded()
  eq("acme/widget#1 draft", pr.label(ctx1), "what the daemon says wins; a draft not in the PR list")
end)

test("dev/contexts/changed: the labels and an open picker follow, the work trees' state kept", function()
  local hits = 0
  context.on_list = function()
    hits = hits + 1
  end
  local ctx30 = worktrees .. "/acme/widget/pr-30"
  fake = read_fake()
  table.insert(fake.contexts, {
    path = ctx30,
    repo = "acme/widget",
    branch = "thirty",
    number = 30,
    base = "main",
    state = "OPEN",
    draft = true,
  })
  write_fake()
  local function contexts_changed()
    local c = vim.lsp.get_clients({ name = "dev" })[1]
    assert(c:request_sync("test/contextsChanged", {}, 2000))
  end
  contexts_changed()
  wait(function()
    return pr.label(ctx30) == "acme/widget#30 draft"
  end, "the new context")
  eq(1, hits, "the picker told")
  eq(true, context.get(ctx1).dirty, "its work tree's state kept")
  eq(1, context.get(ctx1).ahead)
  ok(
    vim.iter(context.lists()):any(function(c)
      return c.path == ctx30
    end),
    "listed"
  )
  contexts_changed()
  vim.wait(50)
  eq(1, hits, "the same list from another client: taken once")
  fake = read_fake()
  table.remove(fake.contexts)
  write_fake()
  contexts_changed()
  wait(function()
    return context.get(ctx30) == nil
  end, "the context gone")
  eq(2, hits)
  context.on_list = nil
end)

test("a folder reached through a link is one root, resolved as the daemon lists it", function()
  local real, link = base .. "/real", base .. "/link"
  vim.fn.mkdir(real, "p")
  git(real, "init", "-q")
  vim.fn.writefile({ "x" }, real .. "/x.txt")
  assert(vim.uv.fs_symlink(real, link))
  local buf = edit(link .. "/x.txt")
  eq(real, conn.root(buf))
  vim.cmd("bwipeout!")
end)

test(":DevPRRefresh fetches the list from GitHub, the contexts, and the threads", function()
  local function forced()
    return #vim.tbl_filter(function(p)
      return p.refresh == true
    end, received_any("dev/prs"))
  end
  vim.cmd("DevPRRefresh")
  wait(function()
    return forced() > 0
  end, "a forced fetch")
  vim.wait(50)
  eq(1, forced(), "once")
end)

test("the PR list subscription follows its connection to another, and to the next one started", function()
  conn.ensure(proj)
  conn.ensure(ctx1)
  wait(function()
    return conn.get(proj).initialized and conn.get(ctx1).initialized
  end, "two clients")
  wait(function()
    return not context.prs_asking()
  end, "no dev/prs in flight")
  eq(ctx1, context.here())
  local carrier = conn.get(ctx1)
  assert(carrier:request_sync("test/hold", { methods = { "dev/prs" } }, 2000))
  local answered = 0
  context.fetch_prs(false, function()
    answered = answered + 1
  end)
  wait(function()
    return #received(ctx1, "dev/prs") > 0 and context.prs_carrier() == carrier.id
  end, "a dev/prs in flight on the client of the context")
  local elsewhere = #received_any("dev/prs") - #received(ctx1, "dev/prs")
  carrier:stop(true)
  wait(function()
    return #received_any("dev/prs") > elsewhere and answered > 0
  end, "the subscription asked again on another client, and answered")
  vim.wait(50)
  eq(1, answered, "its callback called once")
  ok(context.prs_carrier() ~= carrier.id, "carried by another")

  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    c:stop(true)
  end
  wait(function()
    return #vim.lsp.get_clients({ name = "dev" }) == 0
  end, "no client left")
  local c = conn.ensure(proj)
  wait(function()
    return c.initialized and #received(proj, "dev/prs") == 1 and #received(proj, "dev/contexts") == 1
  end, "subscribed again, the contexts loaded again")
end)

local ws = require("dev.workspace")

--- Changes the fake's state as the daemon keeps it, with `fn`.
local function update_fake(fn)
  lock_fake()
  local f = read_fake()
  fn(f)
  local tmp = vim.env.DEV_FAKE_PR .. ".test"
  local h = assert(io.open(tmp, "w"))
  h:write(vim.json.encode(f))
  h:close()
  assert(os.rename(tmp, vim.env.DEV_FAKE_PR))
  unlock_fake()
end

local function ws_loaded()
  local done = false
  ws.load(function()
    done = true
  end)
  wait(function()
    return done
  end, "the workspaces")
end

test("an older daemon without workspaces: the picker of contexts, one line for a workspace action", function()
  ws_loaded()
  eq(false, ws.supported(), "none")
  notifications = {}
  picker.new_workspace()
  ok(notified("this daemon has no workspaces: update it and :DevRestart"), "one line")
  eq(0, #input_asked > 0 and #vim.tbl_filter(function(q)
    return q.prompt:find("new workspace", 1, true) ~= nil
  end, input_asked) or 0, "nothing asked")
end)

-- A workspace of two trees: a worktree of acme/widget whose stack has PR #12 (checked out) and
-- PR #40 above it, and a clone of acme/gadget.
local homes = base .. "/data/workspaces"
local home = homes .. "/demo"
local tree_a, tree_b = home .. "/widget", home .. "/gadget"
local checkout40 = base .. "/data/checkouts/widget/pr-40"
vim.fn.mkdir(home, "p")
vim.fn.mkdir(checkout40, "p")
git(clone, "branch", "-q", "stack1", "feature")
git(clone, "worktree", "add", "-q", tree_a, "stack1")
vim.fn.mkdir(tree_b, "p")
git(tree_b, "init", "-q", "-b", "main")
vim.fn.writefile({ "g" }, tree_b .. "/g.lua")
local demo = {
  name = "demo",
  home = home,
  kind = "made",
  cwd = tree_a,
  sessions = { count = 1, working = 0, stored = 1 },
  trees = {
    {
      path = tree_a,
      kind = "worktree",
      repo = "acme/widget",
      cwd = true,
      review = 2,
      review_files = 1,
      branch = "stack1",
      dirty = true,
      ahead = 1,
      behind = 0,
      stack = {
        { branch = "stack1", base = "main", pr = 12, state = "OPEN" },
        { branch = "stack2", base = "stack1", pr = 40, state = "OPEN", draft = true },
      },
    },
    {
      path = tree_b,
      kind = "clone",
      repo = "acme/gadget",
      review = 0,
      review_files = 0,
      branch = "main",
      dirty = false,
      ahead = 0,
      behind = 0,
      stack = {},
    },
  },
}

test("the picker by workspace: its trees and their PRs nested, the PRs attached nowhere, the entries", function()
  update_fake(function(f)
    f.workspaces, f.homes = { demo }, homes
    f.add_tree = { tree = tree_b, attached = false }
    f.checkout = { path = checkout40, checkout = true }
  end)
  ws_loaded()
  eq(true, ws.supported())
  eq(home, conn.home(tree_a), "a tree's conversation is its workspace's")
  asked = {}
  vim.cmd("DevPR")
  wait(function()
    return last_asked("dev.pr") ~= nil
  end, "the picker")
  local q = last_asked("dev.pr")
  eq("dev workspace> ", q.prompt)
  local function at(text)
    for i, t in ipairs(q.items) do
      if t == text then
        return i
      end
    end
    fail(("no %q in %s"):format(text, vim.inspect(q.items)))
  end
  local w = at("  demo  2 trees  1 file to review")
  local a = at(("    acme/widget  stack1  %s  [dirty]  [↑1]  1 file to review"):format(tilde(tree_a)))
  local pr12 = at("      #12  stack1  Add the feature")
  local pr40 = at("      #40 draft  stack2")
  local b = at(("    acme/gadget  main  %s"):format(tilde(tree_b)))
  local free = at("  acme/gadget#15  Draft thing  me  [yours]  [assigned]  [draft]")
  local new = at("+ new workspace…")
  ok(w < a and a < pr12 and pr12 < pr40 and pr40 < b and b < free and free < new, "in order")
  ok(not vim.iter(q.items):any(function(t)
    return t:find("acme/widget#12", 1, true) ~= nil
  end), "#12 is in the workspace, not among the free PRs")
  ok(vim.tbl_contains(q.items, picker.MANAGE), "the manage entry")
end)

local conv_buf, subscribes

test("in a workspace the conversation is the home's; another tree swaps the files, not the conversation", function()
  answers["dev.pr"] = { ("    acme/widget  stack1  %s  [dirty]  [↑1]  1 file to review"):format(tilde(tree_a)) }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == tree_a
  end, "in tree A")
  to_editor()
  local buf = edit(tree_a .. "/src/a.lua")
  eq(home, conn.root(buf), "its conversation: the workspace's")
  eq(tree_a, conn.tree(buf), "its tree")
  if not panel.is_open(home) then
    dev.toggle()
  end
  ok(panel.is_open(home), "the panel on the workspace")
  conv_buf = api.nvim_win_get_buf(panel.conv_of(panel.input_win()))
  wait(function()
    return #vim.tbl_filter(function(p)
      return p.root == home
    end, received_any("dev/subscribe")) > 0
  end, "subscribed")
  vim.wait(50)
  subscribes = #received_any("dev/subscribe")
  to_editor()
  answers["dev.pr"] = { ("    acme/gadget  main  %s"):format(tilde(tree_b)) }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == tree_b
  end, "in tree B")
  ok(not api.nvim_buf_is_loaded(buf), "tree A's files closed")
  ok(panel.is_open(home), "the panel still on the workspace")
  eq(home, panel.key(), "the same session")
  eq(conv_buf, api.nvim_win_get_buf(panel.conv_of(panel.input_win())), "the same conversation")
  vim.wait(50)
  eq(subscribes, #received_any("dev/subscribe"), "nothing subscribed again")
  eq(tree_b, ws.focus(home), "looking at tree B")
end)

test("a PR not in the workspace: asked once whether it joins it", function()
  to_editor()
  answers["dev.pr"] = { "  acme/gadget#15  Draft thing  me  [yours]  [assigned]  [draft]" }
  answers["dev.pr.add"] = { "add to demo" }
  vim.cmd("DevPR")
  wait(function()
    return got_any("dev/context/open", { repo = "acme/gadget", number = 15, workspace = "demo" })
  end, "added to the workspace")
  eq("dev: open acme/gadget#15 where?", last_asked("dev.pr.add").prompt)
  eq({ "add to demo", "new workspace…", "cancel" }, last_asked("dev.pr.add").items)
  wait(function()
    return notified("acme/gadget#15: new tree gadget of demo")
  end, "said, with the tree it is in")
  eq(home, panel.root(), "the conversation stays")
end)

test("the worktrees of merged PRs are offered for deletion together, and not again once kept", function()
  local ws = require("dev.workspace")
  local checks = require("dev.pr.checks")
  local before = vim.deepcopy(ws.list())
  local h = base .. "/cleanup"
  local function tree(name, pr, state, more)
    local branch = "b" .. pr
    return vim.tbl_extend("force", {
      path = h .. "/" .. name,
      repo = "acme/widget",
      branch = branch,
      stack = { { branch = branch, pr = pr, state = state } },
    }, more or {})
  end
  local entry = {
    name = "cleanup",
    home = h,
    kind = "made",
    sessions = { count = 0 },
    trees = {
      { path = h, stack = {} },
      tree("one", 71, "MERGED"),
      tree("two", 72, "OPEN"),
      tree("three", 73, "CLOSED"),
      tree("linked", 74, "MERGED", { linked = true }),
    },
  }
  ws.changed({ workspaces = vim.list_extend(vim.deepcopy(before), { entry }) })
  local function removed()
    return vim.tbl_filter(function(p)
      return vim.startswith(p.path, h)
    end, received_any("dev/workspace/removeTree"))
  end
  checks.offer_cleanup(h)
  wait(function()
    local q = last_asked("dev.tree.delete")
    return q and q.prompt:find("#71", 1, true) ~= nil
  end, "asked")
  eq(
    "dev: PRs #71, #73 are merged or closed. Delete their worktrees (one, three)?",
    last_asked("dev.tree.delete").prompt
  )
  eq({ "delete worktrees", "keep" }, last_asked("dev.tree.delete").items)
  vim.wait(50)
  eq(0, #removed(), "kept: no answer")
  local asked_before = #asked
  checks.offer_cleanup(h)
  vim.wait(50)
  eq(asked_before, #asked, "not asked again about those kept")
  -- One merged since is asked about, alone, and goes on a yes.
  entry.trees[3] = tree("two", 72, "MERGED")
  ws.changed({ workspaces = vim.list_extend(vim.deepcopy(before), { entry }) })
  answers["dev.tree.delete"] = { "delete worktree" }
  checks.offer_cleanup(h)
  wait(function()
    return #removed() == 1
  end, "deleted once confirmed")
  eq(h .. "/two", removed()[1].path)
  ok(last_asked("dev.tree.delete").prompt:find("^dev: PR #72 is merged%. Delete its worktree "), "the one")
  -- Any worktree goes when asked for, as `D` on its line in the review tree does.
  answers["dev.confirm"] = { "remove" }
  require("dev.pr.picker").remove_tree(entry, entry.trees[2])
  wait(function()
    return vim.iter(removed()):any(function(p)
      return p.path == h .. "/one"
    end)
  end, "removed once confirmed")
  ok(last_asked("dev.confirm").prompt:find("^dev: remove the tree .*one from cleanup%?"), "the question")
  ws.changed({ workspaces = before })
end)

test("a tree that is gone takes its unchanged buffers with it and the editor out of its directory", function()
  local ws = require("dev.workspace")
  local before = vim.deepcopy(ws.list())
  local was = vim.fn.getcwd(-1, -1)
  local h = vim.uv.fs_realpath(base) .. "/settle"
  local gone, kept = h .. "/gone", h .. "/kept"
  for _, dir in ipairs({ gone, kept }) do
    vim.fn.mkdir(dir, "p")
    vim.fn.writefile({ "x" }, dir .. "/a.txt")
  end
  vim.fn.writefile({ "x" }, gone .. "/b.txt")
  local function tree(path)
    return { path = path, repo = "acme/widget", branch = vim.fs.basename(path), stack = {} }
  end
  local entry =
    { name = "settle", home = h, kind = "made", sessions = { count = 0 }, trees = { tree(gone), tree(kept) } }
  ws.changed({ workspaces = vim.list_extend(vim.deepcopy(before), { entry }) })
  local a, b, k = vim.fn.bufadd(gone .. "/a.txt"), vim.fn.bufadd(gone .. "/b.txt"), vim.fn.bufadd(kept .. "/a.txt")
  for _, buf in ipairs({ a, b, k }) do
    vim.fn.bufload(buf)
    vim.bo[buf].buflisted = true
  end
  api.nvim_buf_set_lines(b, 0, -1, false, { "typed" })
  -- A directory of the workspace that is no tree of it, as a checkout made for a review.
  local aside = h .. "/aside"
  vim.fn.mkdir(aside, "p")
  vim.fn.writefile({ "x" }, aside .. "/c.txt")
  local c = vim.fn.bufadd(aside .. "/c.txt")
  vim.fn.bufload(c)
  -- A file being made in a directory that is not there yet is no such file.
  local fresh = vim.fn.bufadd(kept .. "/new/d.txt")
  vim.fn.bufload(fresh)
  vim.fn.delete(aside, "rf")
  api.nvim_set_current_dir(gone)
  vim.fn.delete(gone, "rf")
  entry.trees = { tree(kept) }
  ws.changed({ workspaces = vim.list_extend(vim.deepcopy(before), { entry }) })
  eq(h, vim.uv.cwd(), "in the nearest directory that stands")
  ok(notified("working directory → "), "said")
  ok(not api.nvim_buf_is_valid(a), "the unchanged file of the tree is closed")
  ok(api.nvim_buf_is_valid(b), "what was typed is kept")
  ok(api.nvim_buf_is_valid(k), "another tree's file stays")
  ok(not api.nvim_buf_is_valid(c) or not vim.bo[c].buflisted, "a file whose directory went with no tree closes too")
  ok(api.nvim_buf_is_valid(fresh), "a file being made stays")
  api.nvim_buf_delete(fresh, { force = true })
  api.nvim_buf_delete(b, { force = true })
  api.nvim_buf_delete(k, { force = true })
  api.nvim_set_current_dir(was)
  ws.changed({ workspaces = before })
end)

test("the next PR of a stack to add: the first open one above that is not there, else one under", function()
  local next_of = require("dev.pr.checks").next_of
  local function pr(number, state)
    return { number = number, state = state or "open" }
  end
  local prs = { pr(1, "merged"), pr(2), pr(3), pr(4), pr(5, "closed"), pr(6) }
  eq(4, next_of(prs, 3, { [3] = true }).number, "the one above")
  eq(6, next_of(prs, 3, { [3] = true, [4] = true }).number, "past one closed")
  eq(2, next_of(prs, 3, { [3] = true, [4] = true, [6] = true }).number, "then under it")
  eq(nil, next_of(prs, 3, { [2] = true, [3] = true, [4] = true, [6] = true }), "all there")
  eq(nil, next_of(prs, 9, {}), "a PR that is not of the stack")
end)

test("the trees of one stack of GitHub's stand together in the review tree, from its bottom", function()
  local tree = require("dev.tree")
  local function node(path, source, pr)
    return { key = path .. source, source = source, tree = { path = path }, link = pr and { pr = pr } }
  end
  local a, b, c, d = node("/a", "pr", 3), node("/b", "pr", 9), node("/c", "pr", 1), node("/d", "pr", 2)
  local changes = node("/c", "changes")
  local stacks = {
    [a] = { number = 38, position = 3, size = 5 },
    [c] = { number = 38, position = 1, size = 5 },
    [d] = { number = 50, position = 2, size = 2 },
  }
  local nodes, heads, inside = tree.by_stack({ a, b, changes, c, d }, function(n)
    return { stack = stacks[n] }
  end)
  eq({ changes, c, a, b, d }, nodes, "the stack where its first tree stood, the lowest PR first")
  eq({ number = 38, size = 5, here = 2 }, heads[changes], "said before its first tree")
  eq({ number = 50, size = 2, here = 1 }, heads[d])
  eq(nil, heads[b], "a PR of no stack")
  eq({ true, true, true, true }, { inside[changes], inside[c], inside[a], inside[d] }, "stand in under it")
  eq(nil, inside[b])
end)

test("the review tree lists every review of the workspace; a PR's files are fetched once opened", function()
  local tree = require("dev.tree")
  if not tree.is_open() then
    tree.open()
  end
  local buf = vim.fn.bufnr("dev://review-tree")
  local function shown()
    return api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  wait(function()
    return #shown() >= 4
  end, "the reviews: " .. vim.inspect(shown()))
  -- Tree A has a file left and tree B none: its review is the one in use, shown open. Closed
  -- here, each review is one line.
  ok(shown()[1]:match("^ ▾ ● widget · %d files? left$"), "tree A's changes, in use: " .. shown()[1])
  api.nvim_set_current_win(vim.fn.win_findbuf(buf)[1])
  api.nvim_win_set_cursor(0, { 1, 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  ok(shown()[1]:match("^ ▸ ● widget · %d files? left$"), "closed: " .. shown()[1])
  ok(shown()[2]:find("^ ▸ #12 ✗ 1 ◌ 1 .+ merge$"), "its PR, with its checks: " .. shown()[2])
  eq(" ▸ #40 draft · not checked out", shown()[3], "the PR above it")
  ok(shown()[4]:find("gadget", 1, true), "tree B: " .. shown()[4])
  -- gx on a PR's line: the PR on GitHub.
  local opened, open = {}, vim.ui.open
  vim.ui.open = function(url)
    opened[#opened + 1] = url
  end
  api.nvim_set_current_win(vim.fn.win_findbuf(buf)[1])
  api.nvim_win_set_cursor(0, { 2, 0 })
  api.nvim_feedkeys("gx", "x", false)
  vim.ui.open = open
  eq({ "https://github.com/acme/widget/pull/12" }, opened, "the PR of the line")
  -- A PR of a stack of GitHub's: its tree stands in under the stack's line.
  local dev = vim.lsp.get_clients({ name = "dev" })[1]
  local pr12 = vim.iter(require("dev.review").nodes(home)):find(function(n)
    return n.link and n.link.pr == 12
  end)
  assert(dev:request_sync("test/stack", { number = 38, position = 2, size = 5 }, 2000))
  require("dev.pr.checks").fetch(pr12)
  -- Together: the tree is drawn again as each answer comes.
  local function wait_shown(what, cond)
    local ok_ = vim.wait(5000, function()
      return cond(shown())
    end, 10)
    assert(ok_, { msg = ("timed out waiting for %s: %s"):format(what, vim.inspect(shown())) })
  end
  wait_shown("the stack's line, its tree under it", function(l)
    return l[1] == " ⧉ stack #38 · 1 of 5 here"
      and (l[2] or ""):match("^   ▸ ● widget · %d files? left$") ~= nil
  end)
  ok(shown()[3]:find("^   ▸ #12 ⧉ 2/5 ✗ 1 ◌ 1 .+ merge$"), "its PR, with its place: " .. shown()[3])
  ok(shown()[5]:find("^ ▸ .*gadget"), "tree B, of no stack, stays out: " .. shown()[5])
  -- K on the stack's line: every PR of the stack, those of the workspace marked.
  assert(dev:request_sync("test/stack", {
    number = 38,
    position = 2,
    size = 3,
    prs = {
      { number = 11, title = "Lay the ground", branch = "ground", state = "merged", draft = false },
      { number = 12, title = "Build on it", branch = "feature", state = "open", draft = false },
      { number = 40, title = "Finish", branch = "finish", state = "open", draft = true },
    },
  }, 2000))
  local tree_win = vim.fn.win_findbuf(buf)[1]
  api.nvim_set_current_win(tree_win)
  api.nvim_win_set_cursor(tree_win, { 1, 0 })
  api.nvim_feedkeys("K", "x", false)
  wait(function()
    return api.nvim_win_get_config(0).relative ~= ""
  end, "the stack shown")
  eq({
    "Stack #38 · 3 PRs · on main",
    "",
    "  1  #11  Lay the ground  · merged",
    "          ground",
    "● 2  #12  Build on it",
    "          feature",
    "● 3  #40  Finish  · draft",
    "          finish",
  }, api.nvim_buf_get_lines(0, 0, -1, false), "from the bottom, with titles and branches")
  eq(5, api.nvim_win_get_cursor(0)[1], "on the PR it was asked from")
  local opened_from_stack, open_ = {}, vim.ui.open
  vim.ui.open = function(url)
    opened_from_stack[#opened_from_stack + 1] = url
  end
  api.nvim_feedkeys("gx", "x", false)
  vim.ui.open = open_
  eq({ "https://github.com/acme/widget/pull/12" }, opened_from_stack, "gx opens the PR of the line")
  api.nvim_feedkeys("q", "x", false)
  eq(tree_win, api.nvim_get_current_win(), "q closes it")
  assert(dev:request_sync("test/stack", { none = true }, 2000))
  require("dev.pr.checks").fetch(pr12)
  wait_shown("as it was without the stack", function(l)
    return l[1]:match("^ ▸ ● widget") ~= nil and (l[2] or ""):find("#12", 1, true) ~= nil
  end)
  local function pr_reviews(root)
    return #vim.tbl_filter(function(p)
      return p.root == root
    end, received_any("dev/pr/review"))
  end
  eq(0, pr_reviews(checkout40), "nothing fetched for #40")
  eq(0, #received_any("dev/pr/checkout"), "nor checked out")
  api.nvim_set_current_win(vim.fn.win_findbuf(buf)[1])
  -- By its text: a late answer about the checks may still redraw the tree.
  local at40
  wait(function()
    for i, line in ipairs(shown()) do
      if line:find("#40", 1, true) then
        at40 = i
      end
    end
    return at40 ~= nil
  end, "the line of #40: " .. vim.inspect(shown()))
  api.nvim_win_set_cursor(0, { at40, 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return got_any("dev/pr/checkout", { repo = "acme/widget", number = 40 })
  end, "checked out for its review: " .. vim.inspect(shown()))
  wait(function()
    return pr_reviews(checkout40) > 0
  end, "its files asked for, at the checkout")
  eq(home, conn.home(checkout40), "the checkout's conversation: the workspace's")
  -- The tree under review is the working directory, for what goes by it (pickers, git tools):
  -- where the editor is, for its session, stays.
  local ws_mod = require("dev.workspace")
  local was_cwd, was_here, was_focus = vim.fn.getcwd(), context.here(), ws_mod.focused(home)
  local function real(p)
    return vim.fs.normalize(vim.uv.fs_realpath(p) or p)
  end
  vim.fn.mkdir(checkout40, "p")
  ws_mod.set_focus(home, was_cwd)
  eq(real(was_cwd), real(vim.fn.getcwd()), "the tree the editor is in already")
  ws_mod.set_focus(home, checkout40)
  eq(real(checkout40), real(vim.fn.getcwd()), "in the PR's checkout")
  eq(was_here, context.here(), "the editor is where it was")
  ws_mod.set_focus(home, was_cwd)
  eq(real(was_cwd), real(vim.fn.getcwd()), "and back")
  -- From outside the workspace, the directory is the user's business.
  vim.cmd.cd(vim.fn.fnameescape(vim.uv.os_tmpdir()))
  ws_mod.set_focus(home, checkout40)
  eq(real(vim.uv.os_tmpdir()), real(vim.fn.getcwd()), "left alone")
  vim.cmd.cd(vim.fn.fnameescape(was_cwd))
  ws_mod.set_focus(home, was_focus)
  tree.close()
end)

test("<C-r> in the review tree asks GitHub again, and not at every press", function()
  local tree = require("dev.tree")
  if not tree.is_open() then
    tree.open()
  end
  local buf = vim.fn.bufnr("dev://review-tree")
  local function first()
    return api.nvim_buf_get_lines(buf, 0, 1, false)[1]
  end
  local dev = vim.lsp.get_clients({ name = "dev" })[1]
  local function press()
    api.nvim_buf_call(buf, function()
      vim.cmd.normal(vim.keycode("<C-r>"))
    end)
  end
  local every = tree.RELOAD
  assert(dev:request_sync("test/stack", { number = 38, position = 2, size = 5 }, 2000))
  press()
  wait(function()
    return first() == " ⧉ stack #38 · 1 of 5 here"
  end, "the checks asked again: " .. first())
  -- The fake daemon's state is a file its requests each read and write: those of the reload
  -- are let through before it is changed again.
  vim.wait(400)
  assert(dev:request_sync("test/stack", { none = true }, 2000))
  press()
  vim.wait(200)
  eq(" ⧉ stack #38 · 1 of 5 here", first(), "a press right after asks nothing")
  tree.RELOAD = 0
  press()
  wait(function()
    return first():match("^ ▸ ● widget") ~= nil
  end, "asked again once the while has passed: " .. first())
  tree.RELOAD = every
  tree.close()
end)

test("the session at work in a tree is named on the tree's line, lit while it works", function()
  local tree = require("dev.tree")
  eq({}, tree.sessions_at(home), "nobody yet")
  -- With what waits for review in the workspace, as its list has it.
  local function roots(state, at)
    local entry = { root = home, state = state, turns = 1, queued = 0, tree = at, review = 2, review_files = 1 }
    entry.trees = { { path = tree_a, review = 2, review_files = 1 } }
    daemon_says("dev/roots", { roots = { entry } })
  end
  roots("working", tree_b)
  wait(function()
    return tree.sessions_at(home)[tree_b] ~= nil
  end, "told")
  eq({ [tree_b] = { { name = "main", working = true } } }, tree.sessions_at(home), "main, in the gadget tree")
  tree.open()
  local buf = vim.fn.bufnr("dev://review-tree")
  local function lines_with(mark)
    return vim.tbl_filter(function(l)
      return l:find(mark, 1, true) ~= nil
    end, api.nvim_buf_get_lines(buf, 0, -1, false))
  end
  wait(function()
    return #lines_with("✎ main") == 1
  end, "named once: " .. vim.inspect(api.nvim_buf_get_lines(buf, 0, -1, false)))
  ok(lines_with("✎ main")[1]:find("gadget", 1, true), "on its tree's line: " .. lines_with("✎ main")[1])
  roots("idle", tree_a)
  wait(function()
    local l = lines_with("✎ main")[1]
    return l and l:find("widget", 1, true) ~= nil
  end, "it follows the agent, to the first line of the widget tree")
  eq(false, tree.sessions_at(home)[tree_a][1].working, "dimmed once idle")
  roots("idle", nil)
  wait(function()
    return #lines_with("✎") == 0
  end, "gone with the session")
  tree.close()
end)

test("a workspace opened in one tree comes back in the tree the editor exited in", function()
  vim.fn.mkdir(tree_b .. "/src", "p")
  vim.fn.writefile({ "b1", "b2", "b3" }, tree_b .. "/src/b.lua")
  context.switch(tree_b)
  edit(tree_b .. "/src/b.lua")
  api.nvim_win_set_cursor(0, { 3, 0 })
  if not panel.is_open() then
    panel.open(home)
  end
  context.keep()
  -- A new editor, started in the workspace's other tree.
  vim.cmd("silent! %bwipeout!")
  vim.cmd.cd(vim.fn.fnameescape(tree_a))
  context.switch(tree_a, tree_a)
  eq(tree_b .. "/src/b.lua", api.nvim_buf_get_name(0), "the file it left")
  eq(3, api.nvim_win_get_cursor(0)[1])
  eq(tree_b, context.here(), "in the tree it left")
  wait(function()
    return panel.is_open()
  end, "the panel is back")
  to_editor()
  vim.cmd("silent! %bwipeout!")
  context.keep()
  context.switch(tree_a)
end)

test("the files listed are those of the tree the editor is in; the others come back with their tree", function()
  local tabs = require("dev.tabs")
  local was = vim.fn.getcwd(-1, -1)
  vim.fn.mkdir(tree_a .. "/src", "p")
  vim.fn.mkdir(tree_b .. "/src", "p")
  local files = { tree_a .. "/src/one.lua", tree_a .. "/src/kept.lua", tree_b .. "/src/two.lua", home .. "/notes.md" }
  local bufs = {}
  for i, file in ipairs(files) do
    vim.fn.writefile({ "x" }, file)
    bufs[i] = vim.fn.bufadd(file)
    vim.bo[bufs[i]].buflisted = true
  end
  local one, kept, two, notes = unpack(bufs)
  local function listed()
    return vim.tbl_map(function(buf)
      return vim.bo[buf].buflisted
    end, bufs)
  end
  -- A file with unsaved changes stays in sight wherever the editor is.
  vim.fn.bufload(kept)
  api.nvim_buf_set_lines(kept, 0, -1, false, { "typed" })
  vim.cmd.cd(vim.fn.fnameescape(tree_b))
  wait(function()
    return not vim.bo[one].buflisted
  end, "the other tree's file out of the list")
  eq({ false, true, true, true }, listed(), "tree B's, what is unsaved, and what is of no tree")
  ok(api.nvim_buf_is_valid(one), "still open")
  -- A session keeps them all.
  local seen
  tabs.with_all(function()
    seen = listed()
  end)
  eq({ true, true, true, true }, seen, "all listed for a session to keep")
  eq({ false, true, true, true }, listed(), "and out again after")
  vim.cmd.cd(vim.fn.fnameescape(tree_a))
  wait(function()
    return vim.bo[one].buflisted and not vim.bo[two].buflisted
  end, "back with its tree, the other's out: " .. vim.inspect(listed()))
  -- In no tree, every file is listed.
  vim.cmd.cd(vim.fn.fnameescape(home))
  wait(function()
    return vim.bo[two].buflisted
  end, "all listed at the workspace's home")
  eq({ true, true, true, true }, listed())
  for i, buf in ipairs(bufs) do
    api.nvim_buf_delete(buf, { force = true })
    vim.fn.delete(files[i])
  end
  vim.cmd.cd(vim.fn.fnameescape(was))
end)

test("the trees a workspace has on another host are listed under it, and say how to get there", function()
  local hosts = require("dev.hosts")
  -- The fake lists one set of workspaces for every host: the workspace's trees there are its own.
  update_fake(function(f)
    f.workspaces[1].satellites = { { host = "c0ffee", home = home } }
  end)
  ws_loaded()
  local tree = require("dev.tree")
  tree.open()
  local buf = vim.fn.bufnr("dev://review-tree")
  local function shown()
    return api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  local at
  wait(function()
    at = nil
    for i, line in ipairs(shown()) do
      if line == " ⇄ home" then
        at = i
      end
    end
    return at ~= nil
  end, "the host: " .. vim.inspect(shown()))
  eq({ "   #12 · stack1", "   gadget · main" }, { shown()[at + 1], shown()[at + 2] }, "its trees, by PR or by name")
  local group = hosts.of(home)[1]
  eq({ "home", "c0ffee", "demo", home }, { group.host, group.id, group.workspace, group.home })
  -- From an editor of this host; from one run here over ssh by the machine the trees are on; and
  -- from a machine this host does not know.
  local ssh = vim.env.SSH_CONNECTION
  local function way(from)
    vim.env.SSH_CONNECTION = from
    local got
    hosts.way(group, function(why, command)
      got = { why, command }
    end)
    wait(function()
      return got ~= nil
    end, "the way")
    return got
  end
  eq({ "it is on home: from a terminal of this host, run", "dev peer open home demo" }, way(nil))
  eq({
    "it is on home, the machine you are on: leave this editor, then run there",
    ("cd '%s' && nvim"):format(home),
  }, way("home 50022 10.0.0.1 22"))
  eq("dev peer open home demo", way("10.9.9.9 50022 10.0.0.1 22")[2], "as this host names it")
  vim.env.SSH_CONNECTION = ssh
  -- <CR> on a tree of another host: the command in a float, `c` copies it.
  api.nvim_set_current_win(vim.fn.win_findbuf(buf)[1])
  api.nvim_win_set_cursor(0, { at + 1, 0 })
  api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return api.nvim_win_get_config(0).relative ~= ""
  end, "the float")
  local float = api.nvim_buf_get_lines(0, 0, -1, false)
  eq("#12 is not on this host", float[1])
  ok(float[4]:find("dev peer open home demo", 1, true) or float[4]:find("nvim", 1, true), float[4])
  vim.fn.setreg('"', "")
  api.nvim_feedkeys("c", "x", false)
  eq(vim.trim(float[4]), vim.fn.getreg('"'), "copied")
  ok(api.nvim_win_get_config(0).relative == "", "and closed")
  -- A host that is not reached has no tree to show.
  update_fake(function(f)
    f.workspaces[1].satellites = { { host = "unknown", home = home } }
  end)
  ws_loaded()
  hosts.refresh(home, tree.refresh)
  wait(function()
    return not vim.tbl_contains(shown(), " ⇄ home")
  end, "gone with its host: " .. vim.inspect(shown()))
  update_fake(function(f)
    f.workspaces[1].satellites = nil
  end)
  ws_loaded()
  tree.close()
end)

test("lines quoted from a tree with a PR name it above their place", function()
  local quoted = tree_a .. "/quoted.lua"
  vim.fn.mkdir(tree_a, "p")
  vim.fn.writefile({ "one", "two", "three" }, quoted)
  vim.cmd.edit(vim.fn.fnameescape(quoted))
  local input = require("dev.input")
  api.nvim_buf_set_lines(input.buf(home), 0, -1, false, {})
  api.nvim_win_set_cursor(0, { 1, 0 })
  api.nvim_feedkeys(vim.keycode("Vj<leader>aa"), "x", false)
  vim.cmd.stopinsert()
  local lines = api.nvim_buf_get_lines(input.buf(home), 0, 5, false)
  -- With the branch its tree has checked out: the agent finds the lines without that tree.
  eq({ "PR #12 of acme/widget, branch stack1", "quoted.lua:1-2", "```lua", "one", "two" }, lines)
  api.nvim_buf_set_lines(input.buf(home), 0, -1, false, {})
  vim.cmd.bwipeout({ quoted, bang = true })
  vim.fn.delete(quoted)
end)

test("a prompt that quotes nothing names the tree it is asked from, once", function()
  local file = tree_a .. "/asked.lua"
  vim.fn.mkdir(tree_a, "p")
  vim.fn.writefile({ "one" }, file)
  -- In a window of its own: the last test left the cursor in the prompt, and none shows files.
  vim.cmd("topleft new")
  vim.wo.winfixbuf = false
  vim.cmd.edit(vim.fn.fnameescape(file))
  local source = api.nvim_get_current_win()
  local input = require("dev.input")
  local ws = require("dev.workspace")
  api.nvim_buf_set_lines(input.buf(home), 0, -1, false, {})
  -- The agents of this workspace work in that tree: one below where they work is named first.
  eq(tree_a, ws.get(home).cwd)
  local line = "PR #12 of acme/widget, branch stack1"
  api.nvim_feedkeys(vim.keycode("<leader>aa"), "x", false)
  vim.cmd.stopinsert()
  eq(line, api.nvim_buf_get_lines(input.buf(home), 0, 1, false)[1])
  -- Asked again from the same tree, the prompt says it already.
  api.nvim_set_current_win(source)
  api.nvim_feedkeys(vim.keycode("<leader>aa"), "x", false)
  vim.cmd.stopinsert()
  local said = vim.tbl_filter(function(l)
    return l == line
  end, api.nvim_buf_get_lines(input.buf(home), 0, -1, false))
  eq(1, #said)
  api.nvim_buf_set_lines(input.buf(home), 0, -1, false, {})
  api.nvim_set_current_win(source)
  vim.cmd.bwipeout({ file, bang = true })
  vim.fn.delete(file)
end)

test("the review tree says a tree's base moved on another host, and B rebases it", function()
  local tree = require("dev.tree")
  local ws = require("dev.workspace")
  if not tree.is_open() then
    tree.open()
  end
  local buf = vim.fn.bufnr("dev://review-tree")
  local function first()
    return api.nvim_buf_get_lines(buf, 0, 1, false)[1] or ""
  end
  local before = vim.deepcopy(ws.list())
  local moved = vim.deepcopy(before)
  local w = vim.iter(moved):find(function(e)
    return e.home == home
  end)
  w.trees[1].origin = { host = "laptop", branch = "feat/base", start = ("a"):rep(40), behind = 2, rewritten = false }
  ws.changed({ workspaces = moved })
  wait(function()
    return first():find(" · base moved on laptop · 2 behind · B rebases", 1, true) ~= nil
  end, "said on the tree's first line: " .. first())
  api.nvim_set_current_win(vim.fn.win_findbuf(buf)[1])
  api.nvim_win_set_cursor(0, { 1, 0 })
  api.nvim_feedkeys("B", "x", false)
  wait(function()
    return #received_any("dev/tree/rebase") > 0
  end, "asked for")
  eq(w.trees[1].path, received_any("dev/tree/rebase")[1].path)
  ws.changed({ workspaces = before })
  wait(function()
    return not first():find("base moved", 1, true)
  end, "gone with it: " .. first())
  tree.close()
end)

test("the review tree shows by itself with the panel, and stays closed once the user closed it", function()
  local tree = require("dev.tree")
  panel.close()
  to_editor()
  dev.toggle()
  ok(panel.is_open(home), "the panel")
  ok(not tree.is_open(), "closed by the user in the test before")
  vim.cmd("DevReviewTree")
  ok(tree.is_open(), "toggled open")
  to_editor()
  panel.close()
  dev.toggle()
  wait(function()
    return tree.is_open()
  end, "with the panel again")
  ok(panel.owns(api.nvim_get_current_win()) == false, "without the cursor")
  eq(vim.o.columns, api.nvim_win_get_width(panel.input_win()), "the panel the whole width")
end)

test("manage: rename a workspace, and a delete names what goes and asks first", function()
  answers["dev.workspace.manage"] = { 1 }
  answers["dev.workspace.action"] = { "rename demo" }
  inputs = { "demo2" }
  picker.manage()
  wait(function()
    return got_any("dev/workspace/rename", { workspace = "demo", name = "demo2" })
  end, "renamed")
  wait(function()
    return ws.get(home) and ws.get(home).name == "demo2"
  end, "the list follows")
  answers["dev.workspace.manage"] = { 1 }
  answers["dev.workspace.action"] = { "delete demo2" }
  answers["dev.confirm"] = { "cancel" }
  picker.manage()
  wait(function()
    return last_asked("dev.confirm") and last_asked("dev.confirm").prompt:find("demo2", 1, true)
  end, "asked")
  eq(
    ("dev: delete the workspace demo2? its sessions and its trees %s, %s go"):format(tilde(tree_a), tilde(tree_b)),
    last_asked("dev.confirm").prompt
  )
  vim.wait(50)
  eq(0, #received_any("dev/workspace/delete"), "cancelled: nothing sent")
end)

test("a local clone linked to a workspace, unlinked with its own words; a folder of clones adopted", function()
  local clone = base .. "/clones/thing"
  vim.fn.mkdir(clone .. "/.git", "p")
  answers["dev.pr"] = { "+ add a local clone to demo2…" }
  inputs = { clone }
  to_editor()
  vim.cmd("DevPR")
  wait(function()
    return got_any("dev/workspace/addTree", { workspace = "demo2", path = clone })
  end, "linked")
  wait(function()
    return ws.get(home)
      and vim.iter(ws.get(home).trees):any(function(t)
        return t.path == clone and t.linked
      end)
  end, "the list follows")
  answers["dev.workspace.manage"] = { 1 }
  answers["dev.workspace.action"] = { "unlink the tree " .. tilde(clone) }
  answers["dev.confirm"] = { "cancel" }
  picker.manage()
  wait(function()
    return last_asked("dev.confirm") and last_asked("dev.confirm").prompt:find(tilde(clone), 1, true)
  end, "asked")
  eq(
    ("dev: unlink the tree %s from demo2? It stays on disk as it is"):format(tilde(clone)),
    last_asked("dev.confirm").prompt
  )

  answers["dev.workspace.new"] = { "adopting a folder of clones, each a tree…" }
  inputs = { "clones", base .. "/clones" }
  notifications = {}
  picker.new_workspace()
  wait(function()
    return #received_any("dev/workspace/create") > 0
      and received_any("dev/workspace/create")[#received_any("dev/workspace/create")].name == "clones"
  end, "made")
  local params = received_any("dev/workspace/create")[#received_any("dev/workspace/create")]
  eq(true, params.adopt_children, "with its clones")
  wait(function()
    return notified(("skipped %s: not a git working tree"):format(tilde(base .. "/clones/notes")))
  end, "what was skipped said")
end)

test("a new workspace on a reachable peer: asked where, made there, and the editor goes to it", function()
  answers["dev.workspace.host"] = { "home" }
  answers["dev.workspace.new"] = { "empty, trees added later" }
  inputs = { "away" }
  notifications = {}
  picker.new_workspace()
  local function made()
    return vim.iter(received_any("dev/workspace/create")):find(function(p)
      return p.name == "away"
    end)
  end
  wait(made, "made")
  eq("home", made().host, "on the peer")
  eq({ "this host", "home" }, last_asked("dev.workspace.host").items)
  wait(function()
    return notified("away is on home: `dev peer open home away` in a terminal is its editor there")
  end, "where its editor is said")
  ok(require("dev.client").pinned:find("^dev://home/"), "the editor is in it")
  require("dev.peers").leave()
end)

test("dev/roots carries the counts of each tree: the workspace list is not asked again", function()
  local before = #received_any("dev/workspaces")
  daemon_says("dev/roots", {
    roots = {
      {
        root = home,
        state = "idle",
        turns = 0,
        queued = 0,
        review = 9,
        review_files = 4,
        trees = { { path = tree_a, review = 5, review_files = 3 }, { path = tree_b, review = 4, review_files = 1 } },
      },
    },
  })
  wait(function()
    return ws.tree_review(tree_b) == 4
  end, "the counts of the trees")
  eq({ 5, 3 }, { ws.tree_review(tree_a) }, "each its own")
  daemon_says("dev/roots", { roots = {} })
  wait(function()
    return select(2, ws.tree_review(tree_a)) == 0
  end, "absent: nothing to review")
  vim.wait(100)
  eq(before, #received_any("dev/workspaces"), "no new dev/workspaces")
  -- As the list of the workspaces has them, for what comes after.
  local entry = { root = home, state = "idle", turns = 0, queued = 0, review = 2, review_files = 1 }
  entry.trees = { { path = tree_a, review = 2, review_files = 1 } }
  daemon_says("dev/roots", { roots = { entry } })
  wait(function()
    return ws.tree_review(tree_a) == 2
  end, "the counts of the list again")
end)

test("over ssh, a link of the web is opened through the daemon; anything else as before", function()
  local before = vim.ui.open
  local plain = {}
  vim.ui.open = function(path)
    plain[#plain + 1] = path
  end
  -- Where the test runs from is not its matter: it may be an ssh session itself.
  local ssh = vim.env.SSH_CONNECTION
  vim.env.SSH_CONNECTION = nil
  require("dev").open_remotely()
  vim.ui.open("https://github.com/acme/widget/pull/12")
  vim.ui.open("/tmp/a file.png")
  wait(function()
    return got_any("dev/open", { url = "https://github.com/acme/widget/pull/12" })
  end, "asked of the daemon")
  eq({ "/tmp/a file.png" }, plain, "a file is opened here")
  -- The address the ssh session comes from is told, and what the daemon answers is said.
  local notify, said = vim.notify, {}
  vim.notify = function(msg)
    said[#said + 1] = msg
  end
  vim.env.SSH_CONNECTION = "10.0.0.2 5022 10.0.0.1 22"
  vim.ui.open("https://example.com/somewhere")
  vim.ui.open("https://example.com/nobody")
  wait(function()
    return #said == 2
  end, "both answered: " .. vim.inspect(said))
  table.sort(said)
  vim.notify, vim.env.SSH_CONNECTION = notify, ssh
  eq({
    "dev: no dev daemon follows this host from 10.0.0.2, where you are: nothing opened https://example.com/nobody",
    "dev: opened where you are: https://example.com/somewhere",
  }, said, "opened or not, as the daemon says")
  ok(
    got_any("dev/open", { url = "https://example.com/somewhere", from = "10.0.0.2" }),
    "with where the session comes from"
  )
  vim.ui.open = before
end)

test("a float left for a window of the editor closes; one opened from it leaves it open", function()
  local util = require("dev.pr.util")
  local editor_win = api.nvim_get_current_win()
  local function float()
    local buf = api.nvim_create_buf(false, true)
    return api.nvim_open_win(buf, true, { relative = "editor", row = 1, col = 1, width = 10, height = 2 })
  end
  local first = float()
  util.transient(first)
  local second = float()
  vim.wait(50)
  ok(api.nvim_win_is_valid(first), "open under a float opened from it")
  api.nvim_win_close(second, true)
  api.nvim_set_current_win(first)
  vim.wait(50)
  ok(api.nvim_win_is_valid(first), "and back in it")
  api.nvim_set_current_win(editor_win)
  wait(function()
    return not api.nvim_win_is_valid(first)
  end, "closed once left")
  local closed = false
  local third = float()
  util.transient(third, function()
    closed = true
    api.nvim_win_close(third, true)
  end)
  api.nvim_set_current_win(editor_win)
  wait(function()
    return closed
  end, "by its own close")
end)

test("a PR opened from a workspace can go to a new one, named after its repository", function()
  to_editor()
  answers["dev.pr.add"] = { "new workspace…" }
  inputs = { "" }
  input_asked = {}
  picker.pick("acme/gadget#15")
  wait(function()
    return #input_asked > 0
  end, "its name asked")
  eq("gadget", input_asked[#input_asked].default, "the repository's, unless told another")
  eq(
    nil,
    vim.iter(received_any("dev/workspace/create")):find(function(p)
      return p.ref == "acme/gadget#15"
    end),
    "no name, nothing made"
  )
  inputs = { "gadgets" }
  answers["dev.pr.add"] = { "new workspace…" }
  answers["dev.workspace.host"] = { "this host" }
  picker.pick("acme/gadget#15")
  wait(function()
    return vim.iter(received_any("dev/workspace/create")):find(function(p)
      return p.name == "gadgets" and p.ref == "acme/gadget#15"
    end) ~= nil
  end, "made with the PR as its first tree")
end)

for _, c in ipairs(vim.lsp.get_clients()) do
  c:stop(true)
end
vim.fn.delete(base, "rf")
io.stdout:write(("\n%d passed, %d failed\n"):format(passed, #failures))
if #failures > 0 then
  os.exit(1)
end
os.exit(0)
