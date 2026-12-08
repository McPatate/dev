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

-- The main clone: `main` with src/a.lua (a1..a20); `feature` (PR #12) changes line 5, adds two
-- lines after line 10 and removes a18; `other` (PR #7) has a context already.
local root = base .. "/proj"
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
vim.fn.writefile({ "/.dev/" }, root .. "/.git/info/exclude")
local ctx7, ctx12 = root .. "/.dev/pr-7", root .. "/.dev/pr-12"
git(root, "worktree", "add", "-q", ctx7, "other")

local URL = "https://github.com/acme/widget/pull/12"
local function comment(id, author, body)
  return { id = id, author = author, body = body, created = "2026-12-01T10:00:00Z", url = URL .. "#discussion_" .. id }
end

local fake = {
  main = root,
  contexts = { { number = 7, path = ctx7, branch = "other", dirty = true, ahead = 2, behind = 0 } },
  prs = {
    {
      number = 12,
      title = "Add the feature",
      author = "alice",
      branch = "feature",
      base = "main",
      draft = false,
      mine = false,
      review_requested = true,
      updated = "2026-12-02T00:00:00Z",
      url = URL,
    },
    {
      number = 7,
      title = "Other work",
      author = "me",
      branch = "other",
      base = "main",
      draft = false,
      mine = true,
      review_requested = false,
      updated = "2026-12-01T00:00:00Z",
      url = "https://github.com/acme/widget/pull/7",
    },
    {
      number = 15,
      title = "Draft thing",
      author = "me",
      branch = "draft",
      base = "main",
      draft = true,
      mine = true,
      review_requested = false,
      updated = "2026-11-01T00:00:00Z",
      url = "https://github.com/acme/widget/pull/15",
    },
  },
  number = 12,
  url = URL,
  viewer = "me",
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
  diff = { ["src/a.lua"] = { 2, 14 } },
  remove_refusal = "the context of PR #7 is kept: it has uncommitted changes; remove it with force to lose that",
  sweep = { removed = { 7 }, kept = { { number = 12, reason = "open" } } },
}

local function write_fake()
  local f = assert(io.open(vim.env.DEV_FAKE_PR, "w"))
  f:write(vim.json.encode(fake))
  f:close()
end

local function read_fake()
  local f = assert(io.open(vim.env.DEV_FAKE_PR, "r"))
  local s = vim.json.decode(f:read("*a"))
  f:close()
  return s
end

write_fake()
vim.cmd.cd(root)

local dev = require("dev")
local conn = require("dev.client")
local panel = require("dev.panel")
local pr = require("dev.pr")
local context = require("dev.pr.context")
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

test("the label names the context", function()
  eq("main", pr.label(root))
  eq("PR #7", pr.label(ctx7))
  eq(nil, pr.label(base))
  local input = require("dev.input")
  ok(vim.startswith(input.idle(ctx7), "PR #7 · "), "the idle bar after the context: " .. input.idle(ctx7))
  ok(vim.startswith(input.idle(root), "main · "), "the main clone's: " .. input.idle(root))
  ok(vim.startswith(input.idle(base), "welcome · "), "none elsewhere: " .. input.idle(base))
end)

test("the picker lists the main clone, the contexts, then the PRs without one", function()
  edit(root .. "/src/a.lua")
  vim.cmd("DevPR")
  wait(function()
    return last_asked("dev.pr") ~= nil
  end, "the picker")
  local q = last_asked("dev.pr")
  eq("dev PR (main)> ", q.prompt)
  eq({
    "● main  " .. vim.fn.fnamemodify(root, ":~"),
    "  #7  other  Other work  [dirty]  [↑2]",
    "  #12  Add the feature  alice  [review requested]",
    "  #15  Draft thing  me  [draft]",
  }, q.items)
  eq(root, vim.fn.getcwd(), "nothing chosen, nothing changes")
end)

test("choosing a PR opens its context and switches to it, the panel with it", function()
  -- As if the editor was started on that file.
  vim.cmd.argadd(vim.fn.fnameescape(root .. "/src/a.lua"))
  local buf = edit(root .. "/src/a.lua")
  api.nvim_win_set_cursor(0, { 3, 0 })
  dev.toggle()
  ok(panel.is_open(root), "the panel is open on the main clone")
  vim.cmd.wincmd("t")
  answers["dev.pr"] = { 3 }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == ctx12
  end, "the switch to PR #12")
  ok(notified("PR #12: creating the worktree"), "says it creates the worktree")
  eq({ { root = root, number = 12 } }, received(root, "dev/context/open"))
  ok(vim.uv.fs_stat(context.session_file(root)), "the session of the main clone is saved")
  ok(not api.nvim_buf_is_loaded(buf), "the main clone's buffers are closed")
  ok(panel.is_open(ctx12), "the panel is open again, on the context")
  wait(function()
    return notified("now in PR #12")
  end, "the switch message")
  eq("PR #12", pr.label())
end)

test("switching back restores each session where it was left", function()
  close_floats()
  vim.cmd.wincmd("t")
  edit(ctx12 .. "/src/a.lua")
  api.nvim_win_set_cursor(0, { 7, 0 })
  answers["dev.pr"] = { 1 }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == root
  end, "the switch to main")
  eq(root .. "/src/a.lua", api.nvim_buf_get_name(0))
  eq(3, api.nvim_win_get_cursor(0)[1], "the cursor where it was")
  ok(panel.is_open(root), "the panel follows")
  vim.cmd.wincmd("t")
  answers["dev.pr"] = { 3 }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == ctx12
  end, "the switch back to PR #12")
  eq(ctx12 .. "/src/a.lua", api.nvim_buf_get_name(0))
  eq(7, api.nvim_win_get_cursor(0)[1])
  local listed = vim.tbl_filter(function(b)
    return vim.bo[b].buflisted and api.nvim_buf_get_name(b) ~= ""
  end, api.nvim_list_bufs())
  eq({ ctx12 .. "/src/a.lua" }, vim.tbl_map(api.nvim_buf_get_name, listed), "no file of main came along")
  -- The panel is not part of any session.
  local f = assert(io.open(context.session_file(root)))
  local session = f:read("*a")
  f:close()
  ok(not session:find("dev://", 1, true), "no panel buffer in the session")
end)

test("a switch is refused while a file buffer has unsaved changes", function()
  vim.cmd.wincmd("t")
  local buf = edit(ctx12 .. "/src/a.lua")
  api.nvim_buf_set_lines(buf, 0, 0, false, { "unsaved" })
  local before = vim.uv.fs_stat(context.session_file(ctx12)).mtime.sec
  context.switch(root)
  eq(ctx12, vim.fn.getcwd())
  ok(notified("unsaved changes in .dev/pr-12/src/a.lua") or notified("unsaved changes in src/a.lua"), "lists them")
  eq("unsaved", api.nvim_buf_get_lines(buf, 0, 1, false)[1], "the change is kept")
  eq(before, vim.uv.fs_stat(context.session_file(ctx12)).mtime.sec, "no session written")
  vim.cmd("silent edit!")
end)

local abuf, fetches

test("dots on the lines with threads and pending comments, the old side mapped", function()
  vim.cmd.wincmd("t")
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
  eq(URL .. "#discussion_C1", lines[#lines])
  vim.api.nvim_feedkeys("r", "x", false)
  local editor_lines, win = float_lines()
  ok(win ~= nil and api.nvim_get_current_win() == win, "the editor is focused")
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
    return l and vim.tbl_contains(l, "**me** · pending · e edit · d discard")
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
  eq(" r reply · R resolve · gx open · q close ", api.nvim_win_get_config(win).footer[1][1], "the keys")
  answers["dev.confirm"] = { "resolve" }
  vim.api.nvim_feedkeys("R", "x", false)
  wait(function()
    return #received(ctx12, "dev/pr/resolve") == 1
  end, "the resolve")
  eq({ root = ctx12, thread = "T1", resolved = true, confirm = true }, received(ctx12, "dev/pr/resolve")[1])
  wait(function()
    return (float_lines() or {})[1] == "## src/a.lua:5 · resolved"
  end, "the resolved state")
  eq(" r reply · R unresolve · gx open · q close ", api.nvim_win_get_config(win).footer[1][1], "R unresolves now")
  close_floats()
end)

test("a pending reply is edited and discarded from the conversation", function()
  vim.cmd.wincmd("t")
  api.nvim_set_current_buf(abuf)
  api.nvim_win_set_cursor(0, { 7, 0 })
  threads.open_at_cursor()
  local lines, win = float_lines()
  local row = vim.fn.index(lines, "**me** · pending · e edit · d discard") + 1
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
    return not vim.tbl_contains(float_lines() or {}, "**me** · pending · e edit · d discard")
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

test("a comment on lines mapped back to HEAD", function()
  vim.cmd.wincmd("t")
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

test("removing a context asks, shows a refusal, and forces only after two more answers", function()
  answers["dev.confirm"] = { "remove", "remove anyway", "cancel" }
  vim.cmd("DevPRRemove 7")
  wait(function()
    return #answers["dev.confirm"] == 0
  end, "the questions")
  vim.wait(50)
  eq("dev: remove the context of PR #7 (" .. vim.fn.fnamemodify(ctx7, ":~") .. ")?", asked[#asked - 2].prompt)
  eq("dev: the context of PR #7 is kept: it has uncommitted changes. Remove it anyway?", asked[#asked - 1].prompt)
  eq({ { root = root, number = 7 } }, received(root, "dev/context/remove"))
  answers["dev.confirm"] = { "remove", "remove anyway", "yes, lose it" }
  vim.cmd("DevPRRemove 7")
  wait(function()
    return #received(root, "dev/context/remove") == 3
  end, "the forced removal")
  eq({ root = root, number = 7, force = true }, received(root, "dev/context/remove")[3])
  wait(function()
    return notified("removed the context of PR #7")
  end, "the removal")
end)

test("sweep refuses with unsaved changes in a context, then says what went and what stayed", function()
  vim.cmd("DevPRSweep")
  wait(function()
    return notified("not sweeping the PR contexts: unsaved changes in")
  end, "the refusal")
  api.nvim_buf_call(abuf, function()
    vim.cmd("silent edit!")
  end)
  fake = read_fake()
  fake.sweep = { removed = {}, kept = { { number = 12, reason = "open" } } }
  write_fake()
  vim.cmd("DevPRSweep")
  wait(function()
    return notified("no context removed\nkept #12: open")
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
  ok(context.switch(root), "switched")
  wait(function()
    return notified("stopped 1 language server of PR #12")
  end, "the message")
  wait(function()
    return vim.lsp.get_client_by_id(id) == nil or vim.lsp.get_client_by_id(id):is_stopped()
  end, "the server stopping")
  ok(conn.get(ctx12) ~= nil, "dev's client of the context runs on")
end)

test("a sweep that removes the current context goes back to the main clone", function()
  ok(context.switch(ctx12), "in PR #12")
  fake = read_fake()
  fake.sweep = { removed = { 12 }, kept = {} }
  write_fake()
  local function errors()
    return #vim.tbl_filter(function(n)
      return n.level == vim.log.levels.ERROR
    end, notifications)
  end
  local before = errors()
  vim.cmd("DevPRSweep")
  wait(function()
    return notified("removed the contexts of #12")
  end, "the sweep report")
  eq(root, vim.fn.getcwd())
  ok(not vim.uv.fs_stat(ctx12), "the context is gone")
  ok(not vim.uv.fs_stat(context.session_file(ctx12)), "and its session")
  eq(before, errors(), "no error")
end)

test("removing the current context leaves it only once it is removed", function()
  answers["dev.pr"] = { "  #12  Add the feature  alice  [review requested]" }
  vim.cmd("DevPR")
  wait(function()
    return vim.fn.getcwd() == ctx12
  end, "back in PR #12")
  fake = read_fake()
  fake.remove_refusal = "the context of PR #12 is kept: it has uncommitted changes; remove it with force to lose that"
  write_fake()
  local before = #received(root, "dev/context/remove")
  answers["dev.confirm"] = { "remove", "cancel" }
  vim.cmd("DevPRRemove")
  wait(function()
    return #answers["dev.confirm"] == 0
  end, "the questions")
  vim.wait(50)
  eq(before + 1, #received(root, "dev/context/remove"), "asked the daemon")
  eq(ctx12, vim.fn.getcwd(), "refused, then cancelled: still where he was")
  ok(vim.uv.fs_stat(ctx12), "the context is there")
  answers["dev.confirm"] = { "remove", "remove anyway", "yes, lose it" }
  vim.cmd("DevPRRemove")
  wait(function()
    return notified("removed the context of PR #12")
  end, "the removal")
  eq(root, vim.fn.getcwd(), "back in the main clone")
  ok(not vim.uv.fs_stat(ctx12), "the context is gone")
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
