-- Run from the dev.nvim directory:
--   nvim --headless -u NONE -l tests/dev_test.lua
-- Drives the plugin against tests/fake_server.lua (a fake dev-ls). Exits non-zero on failure.

local deprecations = {}
local deprecate = vim.deprecate
vim.deprecate = function(name, ...)
  deprecations[#deprecations + 1] = name .. "\n" .. debug.traceback()
  return deprecate(name, ...)
end

local plugin = vim.fs.dirname(vim.fs.dirname(vim.fn.fnamemodify(debug.getinfo(1, "S").source:sub(2), ":p")))
vim.opt.runtimepath:prepend(plugin)
vim.cmd("filetype on")

local base = vim.fn.tempname()
vim.fn.mkdir(base, "p")
base = assert(vim.uv.fs_realpath(base))
vim.env.XDG_STATE_HOME = base .. "/state"
-- The fake daemon's contexts and PRs (tests/fake_pr.lua): none until a test writes it.
vim.env.DEV_FAKE_PR = base .. "/pr.json"
local root = base .. "/proj"
vim.fn.mkdir(root .. "/.git", "p")
vim.fn.mkdir(root .. "/src", "p")
vim.fn.writefile({ "local x = 1", "return x" }, root .. "/src/main.lua")
vim.fn.writefile({ "outside" }, base .. "/other.lua")
vim.cmd.cd(root)

local failures, passed = {}, 0
local current = "?"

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
  current = name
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

-- Agent questions answer "opencode" at once; permission questions answer after a delay, the
-- first with its first option and the second with its second (a refusal).
local selects = { agent = 0, permission = {} }
local open_selects, overlapped = 0, false
vim.ui.select = function(items, opts, cb)
  if opts.kind and (opts.kind:match("^dev%.session") or opts.kind == "dev.rules" or opts.kind == "dev.peers") then
    -- Answers what `selects.session(items, opts)` returns, the items shown in `selects.session_shown`.
    selects.session_shown = { prompt = opts.prompt, items = vim.tbl_map(opts.format_item or tostring, items) }
    cb(selects.session and selects.session(items, opts))
    return
  end
  if opts.kind == "dev.agent" then
    selects.agent = selects.agent + 1
    selects.agent_shown = vim.tbl_map(opts.format_item, items)
    -- Answers the item at index `selects.agent_pick`, else the second.
    cb(items[selects.agent_pick or 2])
    return
  end
  if opts.kind == "dev.restart" then
    -- Answers `selects.restart`, the text of a choice.
    selects.restart_shown = items
    cb(selects.restart)
    return
  end
  if opts.kind == "dev.confirm" then
    -- Answers `selects.confirm`, the text of a choice.
    selects.confirm_shown = { opts.prompt, items }
    cb(selects.confirm)
    return
  end
  if opts.kind == "dev.review" then
    -- Answers the item at index `selects.review`.
    selects.review_shown = vim.tbl_map(opts.format_item, items)
    cb(items[selects.review])
    return
  end
  if opts.kind == "dev.config" then
    -- Answers the choice at index `selects.config`.
    selects.shown = { opts.prompt, vim.tbl_map(opts.format_item, items) }
    cb(items[selects.config])
    return
  end
  local perms = selects.permission
  perms[#perms + 1] = opts.prompt
  open_selects = open_selects + 1
  overlapped = overlapped or open_selects > 1
  local first = #perms == 1
  vim.defer_fn(function()
    open_selects = open_selects - 1
    cb(first and items[1] or items[2])
  end, 50)
end

local dev = require("dev")
local dev_client = require("dev.client")
local activity = require("dev.activity")
local panel = require("dev.panel")
local input = require("dev.input")

dev.setup({ cmd = { vim.v.progpath, "--clean", "-l", plugin .. "/tests/fake_server.lua" }, statusline = false })

local function client()
  return dev_client.get(root)
end

local function received(method)
  local c = assert(client(), "no dev client")
  local res = assert(c:request_sync("test/received", {}, 2000))
  return vim.tbl_filter(function(m)
    return m.method == method
  end, res.result)
end

local function lines()
  return vim.api.nvim_buf_get_lines(activity.buf(root), 0, -1, false)
end

local function has_line(line)
  return function()
    return vim.tbl_contains(lines(), line)
  end
end

local function conv_win()
  return vim.fn.win_findbuf(activity.buf(root))[1]
end

local function screen_row(win)
  return vim.fn.win_screenpos(win)[1]
end

local function count(line)
  return #vim.tbl_filter(function(l)
    return l == line
  end, lines())
end

--- Waits for the end of a raw turn started after `answers` "answer" lines were shown.
local function raw_turn_done(answers)
  wait(function()
    return count("answer") > answers
  end, "answer")
  wait(function()
    return dev.status() == "OpenCode idle"
  end, "turn end")
end

-- Every line the activity buffer ever held, to check transient states.
local seen = {}

local main = root .. "/src/main.lua"
local main_buf

local turn1 = {
  "❯ sketch fix it",
  "  1 file, +2 -0",
  "",
  "Let me think.",
  "Ok.",
  "",
  "Hello world",
  "second line",
  "",
  "✓ edit  src/main.lua:2",
  "✗ execute  cargo test --all  failed",
  "  ✓ read",
  "  ✓ edit",
  "  ● test",
  "after plan",
  "✓ permission: Allow once",
  "✗ permission: Reject",
}

test("state dir is redirected for the tests", function()
  ok(vim.startswith(vim.fn.stdpath("state"), base), "stdpath('state') = " .. vim.fn.stdpath("state"))
end)

test("attaches to file buffers and subscribes", function()
  vim.cmd.edit(main)
  main_buf = vim.api.nvim_get_current_buf()
  wait(function()
    local c = client()
    return c and c.initialized and c.attached_buffers[main_buf]
  end, "client attached")
  wait(function()
    return #received("dev/subscribe") == 1
  end, "subscribe")
  eq({ root = root }, received("dev/subscribe")[1].params, "subscribe params")
  eq("", dev.status(), "status without session")
  eq(0, #vim.lsp.get_clients({ bufnr = activity.buf(root) }), "no client on the activity buffer")
  vim.api.nvim_buf_attach(activity.buf(root), false, {
    on_lines = function(_, buf, _, first, _, last)
      for _, l in ipairs(vim.api.nvim_buf_get_lines(buf, first, last, false)) do
        seen[l] = true
      end
    end,
  })
end)

test("send writes buffers, collects diagnostics, asks for the agent once", function()
  vim.api.nvim_buf_set_lines(main_buf, 0, 1, false, { "local x = 2 -- sketch" })
  local ns = vim.api.nvim_create_namespace("test.diag")
  local sev = vim.diagnostic.severity
  vim.diagnostic.set(ns, main_buf, {
    { lnum = 1, col = 4, severity = sev.WARN, message = "unused\nvalue", source = "lua_ls" },
    { lnum = 0, col = 0, severity = sev.ERROR, message = "bad" },
    { lnum = 0, col = 2, severity = sev.HINT, message = "hint is dropped" },
  })
  local other = vim.fn.bufadd(base .. "/other.lua")
  vim.fn.bufload(other)
  vim.diagnostic.set(ns, other, { { lnum = 0, col = 0, severity = sev.ERROR, message = "outside root" } })
  local own = vim.lsp.diagnostic.get_namespace(client().id)
  vim.diagnostic.set(own, main_buf, { { lnum = 0, col = 0, severity = sev.ERROR, message = "from dev itself" } })

  vim.cmd("DevSend fix it")
  wait(function()
    return #received("dev/send") == 1
  end, "dev/send")
  local params = received("dev/send")[1].params
  eq(root, params.root, "root")
  eq("fix it", params.note, "note")
  eq("opencode", params.agent, "agent")
  eq(nil, params.raw, "raw")
  eq(
    "src/main.lua:1:1: error: bad\nsrc/main.lua:2:5: warning: unused value [lua_ls]",
    params.diagnostics,
    "diagnostics"
  )
  eq({ "local x = 2 -- sketch", "return x" }, vim.fn.readfile(main), "buffer written before sending")
  ok(not vim.bo[main_buf].modified, "buffer not modified after send")
  eq(1, selects.agent, "agent asked once")
  eq({ "opencode" }, vim.fn.readfile(vim.fn.stdpath("state") .. "/dev/agent"), "agent choice persisted")
end)

test("activity view streams the turn and updates lines in place", function()
  wait(function()
    return panel.is_open(root)
  end, "panel opened")
  eq(main_buf, vim.api.nvim_get_current_buf(), "focus stays in the file")
  eq("OpenCode working", dev.status(), "status while working")
  wait(function()
    return #selects.permission >= 1
  end, "permission prompt")
  eq("OpenCode waiting for permission", dev.status(), "status while waiting")
  wait(function()
    return has_line("✗ permission: Reject")() and dev.status() == "OpenCode idle"
  end, "turn end", 8000)
  -- The daemon says its last turn is unread: shown in the panel of a focused editor, it is seen.
  eq(0, #received("dev/seen"), "nothing said of a session not unread")
  require("dev.seen").roots({ { root = root, state = "idle", unread = true } })
  wait(function()
    return #received("dev/seen") == 1
  end, "told seen")
  eq(root, received("dev/seen")[1].params.root, "the session shown")
  require("dev.seen").roots({ { root = "/elsewhere", state = "idle", unread = true } })
  require("dev.seen").mark()
  eq(1, #received("dev/seen"), "not one the panel does not show, nor twice")
  eq(turn1, lines(), "activity buffer")
  ok(
    seen["○ edit  src/main.lua:2  pending"] and seen["● edit  src/main.lua:2  in_progress"],
    "tool call states were shown"
  )
  eq("OpenCode idle", dev.status(), "status after the turn")
end)

test("live text chunks are written once per frame, and before any other update", function()
  local r = base .. "/frames"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  local buf = activity.buf(r)
  local ticks = 0
  vim.api.nvim_buf_attach(buf, false, {
    on_lines = function()
      ticks = ticks + 1
    end,
  })
  for _, text in ipairs({ "one ", "two\n", "three" }) do
    activity.apply(r, { kind = "message", text = text }, true)
  end
  activity.apply(r, { kind = "thought", text = "hm" }, true)
  eq(0, ticks, "nothing written yet")
  wait(function()
    return ticks > 0
  end, "frame")
  eq({ "❯ go", "", "one two", "three", "", "hm" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "all chunks")
  activity.apply(r, { kind = "message", text = "four" }, true)
  activity.apply(r, { kind = "tool_call", id = "a", tool_kind = "read", title = "x", status = "pending" }, true)
  eq(
    { "", "four", "", "○ read  x  pending" },
    vim.api.nvim_buf_get_lines(buf, 6, -1, false),
    "flushed before the tool call"
  )
end)

test("a long conversation is parsed in parts that a change re-parses one at a time", function()
  local r = base .. "/regions"
  local events = {}
  for t = 1, 6 do
    events[#events + 1] = { kind = "turn_started", mode = "raw", note = "turn " .. t }
    events[#events + 1] = { kind = "message", text = ("`code` and words\n\n"):rep(100) }
    events[#events + 1] = { kind = "turn_ended", stop_reason = "end_turn" }
  end
  activity.rebuild(r, events)
  local buf = activity.buf(r)
  local parser = vim.treesitter.get_parser(buf, "markdown")
  wait(function()
    return vim.tbl_count(parser:trees()) == #parser:included_regions()
  end, "every part parsed")
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "more" }, false)
  parser:parse(true)
  local parts = #parser:included_regions()
  ok(parts >= 2, "several parts: " .. parts)
  activity.apply(r, { kind = "message", text = "new `text`" }, false)
  eq(parts, #parser:included_regions(), "parts kept")
  local invalid = {}
  for i = 1, parts do
    if not parser:is_valid(true, { parser:included_regions()[i][1][1], 0, parser:included_regions()[i][1][4], 0 }) then
      invalid[#invalid + 1] = i
    end
  end
  eq({ parts }, invalid, "only the last part to parse again")
  parser:parse(true)
  local function raw(row, col)
    return vim.iter(vim.treesitter.get_captures_at_pos(buf, row, col)):any(function(c)
      return c.capture == "markup.raw"
    end)
  end
  ok(raw(2, 1), "first turn highlighted")
  ok(raw(vim.api.nvim_buf_line_count(buf) - 1, 6), "last turn highlighted")

  -- A parse of Neovim's that ran out of time can leave a part the tree of another one, and
  -- the parts are taken from the trees at the next edit.
  local function starts()
    return vim.tbl_map(function(region)
      return region[1][1]
    end, parser:included_regions())
  end
  local right = starts()
  local function whole()
    return vim.deep_equal(right, starts())
  end
  parser._trees[1] = parser._trees[parts]
  activity.apply(r, { kind = "message", text = " and `more`" }, false)
  wait(whole, "an edit puts the part back: " .. vim.inspect(starts()))
  parser:parse(true)
  ok(raw(2, 1), "first turn highlighted again")

  parser._trees[1] = parser._trees[parts]
  parser._regions[1] = parser._regions[parts]
  parser._valid_regions[parts] = nil
  parser:parse(true)
  wait(whole, "so does a parse, with no edit: " .. vim.inspect(starts()))
  parser:parse(true)
  ok(raw(2, 1), "and it is highlighted")
end)

test("a highlighter Neovim left waiting for a parse that is over draws the conversation again", function()
  panel.open(root)
  local buf = activity.buf(root)
  local highlighter = assert(vim.treesitter.highlighter.active[buf], "the conversation's highlighter")
  vim.cmd("redraw")
  highlighter.parsing = true
  vim.cmd("redraw!")
  wait(function()
    vim.cmd("redraw!")
    return highlighter.parsing == false
  end, "drawn again")
end)

test("a code fence in a prompt leaves the replies after it markdown", function()
  local r = base .. "/fenced"
  -- As pasted: the fence that closes the paste would open a block for the parser.
  local pasted = "```\nsample[1]: cannot examine process 3\n```\ndid not catch it"
  activity.rebuild(r, {
    { kind = "turn_started", mode = "raw", note = "before" },
    { kind = "message", text = "a `first` reply" },
    { kind = "turn_ended", stop_reason = "end_turn" },
    { kind = "turn_started", mode = "raw", note = pasted },
  })
  local buf = activity.buf(r)
  -- Streamed after the prompt, which was the end of the buffer.
  activity.apply(r, { kind = "message", text = "Run this:\n\n```\nsample 15\n```\n\n## Next\n\nand `code`" }, false)
  activity.apply(r, { kind = "turn_ended", stop_reason = "end_turn" }, false)
  local parser = vim.treesitter.get_parser(buf, "markdown")
  parser:parse(true)
  local lines = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  local function row_of(text)
    for i, l in ipairs(lines) do
      if l == text then
        return i - 1
      end
    end
    fail("no line " .. text .. " in " .. vim.inspect(lines))
  end
  local function captures(row, col)
    return vim.tbl_map(function(c)
      return c.capture
    end, vim.treesitter.get_captures_at_pos(buf, row, col))
  end
  ok(vim.tbl_contains(captures(row_of("sample 15"), 2), "markup.raw.block"), "the reply's block")
  local heading = captures(row_of("## Next"), 4)
  ok(not vim.tbl_contains(heading, "markup.raw.block"), "the heading after it is no code: " .. vim.inspect(heading))
  ok(
    vim.iter(heading):any(function(c)
      return c:find("^markup.heading") ~= nil
    end),
    "but a heading: " .. vim.inspect(heading)
  )
  ok(vim.tbl_contains(captures(row_of("and `code`"), 6), "markup.raw"), "inline code after it")
  ok(vim.tbl_contains(captures(row_of("a `first` reply"), 4), "markup.raw"), "and before the prompt")
  eq({}, captures(row_of("  sample[1]: cannot examine process 3"), 4), "the prompt is left as typed")
end)

test("the end of a streamed message is highlighted once the stream stops", function()
  local r = base .. "/streamend"
  local events = {}
  for t = 1, 40 do
    events[#events + 1] = { kind = "turn_started", mode = "raw", note = "turn " .. t }
    events[#events + 1] = { kind = "message", text = ("See `a.rs`, **it**.\n\n"):rep(10) }
    events[#events + 1] = { kind = "turn_ended", stop_reason = "end_turn" }
  end
  panel.open(r)
  activity.rebuild(r, events)
  vim.cmd.redraw()
  local win = vim.fn.win_findbuf(activity.buf(r))[1]
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  local chunks = {}
  for i = 1, 30 do
    chunks[#chunks + 1] = ("Line %d has `code` and **bold** text.\n\n"):format(i)
  end
  chunks[#chunks + 1] = "The last one, `done` and **end**."
  for _, c in ipairs(chunks) do
    activity.apply(r, { kind = "message", text = c }, true)
    vim.wait(activity.FRAME + 10)
    vim.cmd.redraw()
  end
  vim.wait(300, function()
    vim.cmd.redraw()
    return false
  end, 20)
  local pos = vim.fn.win_screenpos(win)
  local shown = {}
  for row = pos[1], pos[1] + vim.api.nvim_win_get_height(win) - 1 do
    local chars = {}
    for col = pos[2], pos[2] + vim.api.nvim_win_get_width(win) - 1 do
      chars[#chars + 1] = vim.fn.screenstring(row, col)
    end
    shown[#shown + 1] = vim.trim(table.concat(chars))
  end
  local raw = vim.tbl_filter(function(l)
    return l:find("[`*]")
  end, shown)
  eq({}, raw, "raw markdown on screen: " .. vim.inspect(shown))
  panel.open(root)
end)

test("a plan follows prose after an empty line, and a replay shows the lines the live view did", function()
  local r = base .. "/gaps"
  local events = {
    { kind = "turn_started", mode = "raw", note = "go" },
    { kind = "message", text = "ECHO:go" },
    { kind = "message", text = "\nworking on it" },
    { kind = "plan", entries = { { content = "write the file", status = "in_progress" } } },
    { kind = "tool_call", id = "c1", title = "Write", tool_kind = "edit", status = "pending" },
    { kind = "message", text = "\nPERMISSION:allow" },
    { kind = "tool_call_update", id = "c1", status = "completed" },
    { kind = "message", text = "\n\ndone" },
    { kind = "turn_ended", stop_reason = "end_turn" },
  }
  for i, u in ipairs(events) do
    if i == 6 then
      activity.permission(r, { root = r, id = "p", title = "Write" })
    end
    activity.apply(r, vim.deepcopy(u), true)
  end
  activity.apply(r, { kind = "note", text = "flush" }, true)
  local live = vim.tbl_filter(function(l)
    return not l:find("permission")
  end, vim.api.nvim_buf_get_lines(activity.buf(r), 0, -1, false))
  eq({
    "❯ go",
    "",
    "ECHO:go",
    "working on it",
    "",
    "  ● write the file",
    "✓ edit  Write",
    "",
    "PERMISSION:allow",
    "",
    "done",
    "· flush",
  }, live, "live")
  activity.rebuild(r, vim.list_extend(vim.deepcopy(events), { { kind = "note", text = "flush" } }))
  eq(live, vim.api.nvim_buf_get_lines(activity.buf(r), 0, -1, false), "replay")
end)

test("replaying over a shown conversation does not parse the old trees again", function()
  local r = base .. "/replay"
  local events = {}
  for t = 1, 40 do
    events[#events + 1] = { kind = "turn_started", mode = "raw", note = "turn " .. t }
    events[#events + 1] = { kind = "thought", text = "Let me think.\nOk." }
    events[#events + 1] =
      { kind = "message", text = "See `a.rs`, **it**.\n\n```rust\nfn main() {}\n```\n\n- one\n- two\n" }
    for k = 1, 5 do
      events[#events + 1] = { kind = "tool_call", id = t .. k, title = "x", tool_kind = "read", status = "completed" }
    end
    events[#events + 1] =
      { kind = "message", text = "Done:\n\n| a | b |\n|---|---|\n| 1 | 2 |\n\nAll good, see `x`.\n" }
    events[#events + 1] = { kind = "turn_ended", stop_reason = "end_turn" }
  end
  panel.open(r)
  activity.rebuild(r, events)
  vim.cmd.redraw()
  local start = vim.uv.hrtime()
  activity.rebuild(r, events)
  vim.cmd.redraw()
  local ms = (vim.uv.hrtime() - start) / 1e6
  ok(ms < 60, ("second replay of %d lines took %d ms"):format(vim.api.nvim_buf_line_count(activity.buf(r)), ms))
  panel.open(root)
end)

test("bracketed text keeps its brackets, links stay concealed, in the conversation only", function()
  local r = base .. "/brackets"
  -- As nvim-treesitter's setups do.
  local started = vim.api.nvim_create_autocmd("FileType", {
    pattern = "markdown",
    callback = function(ev)
      vim.treesitter.start(ev.buf, "markdown")
    end,
  })
  panel.open(r)
  vim.api.nvim_del_autocmd(started)
  activity.rebuild(r, {
    { kind = "turn_started", mode = "raw", note = "Stream something [slow]" },
    { kind = "message", text = "See arr[i] and [the docs](https://x.org)." },
    { kind = "turn_ended", stop_reason = "end_turn" },
  })
  local win = vim.fn.win_findbuf(activity.buf(r))[1]
  local function screen(w, count)
    vim.cmd.redraw()
    local pos, out = vim.fn.win_screenpos(w), {}
    for row = pos[1], pos[1] + count - 1 do
      local chars = {}
      for col = pos[2], pos[2] + vim.api.nvim_win_get_width(w) - 1 do
        chars[#chars + 1] = vim.fn.screenstring(row, col)
      end
      out[#out + 1] = vim.trim(table.concat(chars))
    end
    return out
  end
  eq({ "❯ Stream something [slow]", "", "See arr[i] and the docs." }, screen(win, 3), "conversation on screen")

  local other = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_lines(other, 0, -1, false, { "a [b] c" })
  local w = vim.api.nvim_open_win(other, false, { split = "above", win = -1, height = 1 })
  vim.wo[w].conceallevel = 2
  vim.treesitter.start(other, "markdown")
  eq({ "a b c" }, screen(w, 1), "other markdown buffers keep their conceal")
  vim.api.nvim_win_close(w, true)

  -- Lines concealed whole make the window draw all of its lines again at each change of a status
  -- line: a fence's line stays, empty.
  activity.rebuild(r, {
    { kind = "turn_started", mode = "raw", note = "go" },
    { kind = "message", text = "Code:\n\n```lua\nlocal x = 1\n```\n\nEnd." },
    { kind = "turn_ended", stop_reason = "end_turn" },
  })
  -- From the top: following, the end sits a little above the input.
  vim.api.nvim_win_set_cursor(win, { 1, 0 })
  eq({ "❯ go", "", "Code:", "", "", "local x = 1", "", "", "End." }, screen(win, 9), "fence lines kept, empty")
  vim.api.nvim_buf_set_lines(other, 0, -1, false, { "```lua", "local x = 1", "```", "z" })
  w = vim.api.nvim_open_win(other, false, { split = "above", win = -1, height = 2 })
  vim.wo[w].conceallevel = 2
  eq({ "local x = 1", "z" }, screen(w, 2), "other markdown buffers keep theirs concealed whole")
  vim.api.nvim_win_close(w, true)
  panel.open(root)
end)

test("thoughts are dimmed", function()
  local buf = activity.buf(root)
  local function dimmed(row)
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, { row, 0 }, { row, -1 }, { details = true })) do
      if m[4].line_hl_group == "DevThought" then
        return true
      end
    end
    return false
  end
  ok(dimmed(3) and dimmed(4), "thought lines highlighted")
  ok(not dimmed(5), "message line not highlighted")
  local function line_group(row)
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, { row, 0 }, { row, -1 }, { details = true })) do
      if m[4].line_hl_group then
        return m[4].line_hl_group
      end
    end
  end
  eq("DevPrompt", line_group(0), "prompt line")
  eq("DevPromptStat", line_group(1), "diff stat line")
end)

test("questions collect multiple choices and confirm empty forms explicitly", function()
  local function answer(fields, picks)
    local result
    require("dev.question").ask({ title = "Choose", form = { properties = fields } }, function(_, items, cb)
      cb(items[table.remove(picks, 1)])
    end, function()
      return true
    end, function(choice)
      result = choice
    end)
    wait(function()
      return result ~= nil
    end, "answer")
    return result.answer
  end
  local options = { { title = "One", const = "a" }, { title = "Two", const = "b" } }
  local result = answer({
    question_0 = { type = "string", oneOf = options },
    question_0_custom = { type = "string" },
    question_1 = { type = "array", items = { anyOf = options } },
    question_2 = { type = "boolean" },
  }, { 2, 2, 1, 3, 1, 2, 1 })
  eq({ action = "accept", content = { question_0 = "b", question_1 = { "a", "b" }, question_2 = false } }, result)
  eq({ action = "decline" }, answer({}, { 2 }))
  eq("{}", vim.json.encode(answer({}, { 1 }).content))
end)

test("permission requests queue and round trip", function()
  ok(not overlapped, "two permission prompts were open at once")
  eq({ "dev: Run tests", "dev: Write file" }, selects.permission, "prompts")
  local replies = vim.tbl_map(function(m)
    return m.params
  end, received("dev/permissionReply"))
  eq({
    { root = root, id = "p1", option_id = "allow" },
    { root = root, id = "p2", option_id = "reject" },
  }, replies, "replies")
end)

test("buffers edited by the agent are reloaded", function()
  wait(function()
    return vim.api.nvim_buf_get_lines(main_buf, 0, 1, false)[1] == "edited by agent"
  end, "reload")
end)

test("<CR> opens a closed fold, then the location of a tool call in the previous window", function()
  local main_win = vim.api.nvim_get_current_win()
  local win = conv_win()
  local row = vim.fn.index(lines(), "✓ edit  src/main.lua:2") + 1
  vim.api.nvim_set_current_win(win)
  vim.api.nvim_win_set_cursor(win, { row, 0 })
  ok(vim.fn.foldclosed(row) ~= -1, "tool calls start folded")
  vim.fn.maparg("<CR>", "n", false, true).callback()
  eq(win, vim.api.nvim_get_current_win(), "first <CR> stays in the conversation")
  eq(-1, vim.fn.foldclosed(row), "fold opened")
  local function open_from(prev)
    vim.api.nvim_set_current_win(prev)
    vim.api.nvim_set_current_win(win)
    vim.api.nvim_win_set_cursor(win, { row, 0 })
    vim.fn.maparg("<CR>", "n", false, true).callback()
    eq(main_win, vim.api.nvim_get_current_win(), "window")
    eq(main_buf, vim.api.nvim_get_current_buf(), "buffer")
    eq(2, vim.api.nvim_win_get_cursor(0)[1], "line")
  end
  open_from(main_win)
  open_from(panel.input_win())
  vim.api.nvim_win_call(win, function()
    vim.cmd(row .. "foldclose")
  end)
end)

test("resubscribing rebuilds the view from the replayed events, the answers under their tool calls", function()
  local function folds()
    local win, out = conv_win(), {}
    vim.api.nvim_win_call(win, function()
      for l = 1, vim.api.nvim_buf_line_count(0) do
        if vim.fn.foldclosed(l) == l then
          out[#out + 1] = vim.fn.foldtextresult(l)
        end
      end
    end)
    return out
  end
  local live = folds()
  dev_client.subscribe(root)
  -- The agent the user chose is told: a session with none yet lists that one's options.
  wait(function()
    local subscribed = received("dev/subscribe")
    return subscribed[#subscribed].params.agent == "opencode"
  end, "the agent told with the subscription")
  wait(function()
    return #received("dev/subscribe") == 2 and #lines() == #turn1 - 1
  end, "rebuild")
  -- The daemon does not replay the answers: the one about a tool call comes back under its line,
  -- the other one is gone.
  local expected = vim.tbl_filter(function(l)
    return not l:find("permission")
  end, turn1)
  table.insert(
    expected,
    vim.fn.index(expected, "✗ execute  cargo test --all  failed") + 2,
    "✓ permission: Allow once"
  )
  eq(expected, lines(), "rebuilt activity buffer")
  eq(live, folds(), "the same folds")
  eq("OpenCode idle", dev.status(), "status from the subscribed session")
end)

test("ask sends a raw prompt with the saved agent", function()
  local before = #lines()
  dev.ask("what?")
  wait(has_line("✗ error: something went wrong"), "error line")
  wait(function()
    return dev.status() == "OpenCode idle"
  end, "turn end")
  eq(
    { "", "❯ what?", "", "answer", "✗ error: something went wrong" },
    vim.list_slice(lines(), before + 1),
    "ask turn"
  )
  local params = received("dev/send")[2].params
  ok(type(params.client_id) == "string" and params.client_id ~= received("dev/send")[1].params.client_id, "client id")
  params.client_id = nil
  eq({ root = root, note = "what?", raw = true, agent = "opencode" }, params, "params")
  eq(1, selects.agent, "agent not asked again")
end)

test("turns are separated by an empty line, prompts by their background", function()
  local buf = activity.buf(root)
  local row = vim.fn.index(lines(), "❯ what?")
  eq("", lines()[row], "empty line before the second prompt")
  local groups, overlays = {}, 0
  for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, 0, -1, { details = true })) do
    overlays = overlays + (m[4].virt_text and 1 or 0)
    if m[2] == row then
      groups[#groups + 1] = m[4].line_hl_group or m[4].hl_group
    end
  end
  eq(0, overlays, "no rule")
  table.sort(groups)
  eq({ "DevPrompt", "DevPromptMark" }, groups, "prompt line and marker highlights")

  vim.api.nvim_set_hl(0, "Normal", { fg = 0xffffff, bg = 0x000000 })
  vim.api.nvim_set_hl(0, "DevPrompt", {})
  activity.highlights()
  eq(0x121212, vim.api.nvim_get_hl(0, { name = "DevPrompt" }).bg, "dark scheme: a little lighter")
  vim.api.nvim_set_hl(0, "Normal", { fg = 0x000000, bg = 0xffffff })
  vim.api.nvim_set_hl(0, "DevPrompt", {})
  activity.highlights()
  eq(0xededed, vim.api.nvim_get_hl(0, { name = "DevPrompt" }).bg, "light scheme: a little darker")
  vim.api.nvim_set_hl(0, "DevPrompt", { bg = 0x123456 })
  activity.highlights()
  eq(0x123456, vim.api.nvim_get_hl(0, { name = "DevPrompt" }).bg, "a user's own DevPrompt wins")
  vim.api.nvim_set_hl(0, "Normal", {})
end)

test("only a stop reason other than end_turn gets a footer", function()
  for _, l in ipairs(lines()) do
    ok(not vim.startswith(l, "■ "), "unexpected footer " .. l)
  end
  local before = #lines()
  dev.ask("stop:max_tokens")
  wait(function()
    return lines()[#lines()] == "■ turn stopped: max_tokens"
  end, "footer")
  eq(
    { "", "❯ stop:max_tokens", "", "partial", "■ turn stopped: max_tokens" },
    vim.list_slice(lines(), before + 1),
    "turn"
  )
  wait(function()
    return dev.status() == "OpenCode idle"
  end, "turn end")
end)

--- Overlay text of the input buffer's first line, nil without one.
local function input_hint()
  local buf = vim.api.nvim_win_get_buf(panel.input_win())
  for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, -1, 0, -1, { details = true })) do
    if m[4].virt_text_pos == "overlay" then
      return m[4].virt_text[1][1]
    end
  end
end

--- `{ first, last, text }` of the closed fold at `lnum` in the conversation window of `r`, nil
--- when the line is not in a closed fold.
local function fold_at(r, lnum)
  local win = vim.fn.win_findbuf(activity.buf(r))[1]
  return vim.api.nvim_win_call(win, function()
    local first = vim.fn.foldclosed(lnum)
    if first == -1 then
      return nil
    end
    return { first, vim.fn.foldclosedend(lnum), vim.fn.foldtextresult(first) }
  end)
end

test("thoughts and finished tool calls are folded into a summary", function()
  eq({ 4, 5, "▸ thought 1" }, fold_at(root, 4), "thought lines")
  eq(nil, fold_at(root, 7), "message is not folded")
  eq({ 10, 11, "▸ edit 1 · execute 1  ✗ 1 failed" }, fold_at(root, 11), "tool calls")
  eq(nil, fold_at(root, 12), "plan is not folded")
end)

test("a running tool call stays under the fold, which grows as calls finish", function()
  local r = base .. "/folds"
  local function tool(id, status, kind)
    activity.apply(
      r,
      { kind = kind and "tool_call" or "tool_call_update", id = id, tool_kind = kind, title = id, status = status },
      false
    )
  end
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  panel.open(r)
  activity.apply(r, { kind = "thought", text = "hm\nmore" }, false)
  eq({ 3, 4, "▸ thought 1  thinking…" }, fold_at(r, 3), "live thought")
  tool("a", "completed", "read")
  tool("b", "in_progress", "execute")
  tool("c", "in_progress", "read")
  tool("c", "completed")
  eq({ 3, 5, "▸ thought 1 · read 1" }, fold_at(r, 3), "fold stops above the running call")
  eq(nil, fold_at(r, 6), "running call is visible")
  eq(nil, fold_at(r, 7), "call finished after it is visible too")
  local conv = vim.fn.win_findbuf(activity.buf(r))[1]
  tool("b", "completed")
  eq({ 3, 7, "▸ thought 1 · read 2 · execute 1" }, fold_at(r, 7), "fold covers the block")
  vim.api.nvim_win_call(conv, function()
    vim.cmd("3foldopen")
  end)
  tool("d", "completed", "edit")
  eq(nil, fold_at(r, 3), "a fold the user opened stays open when it grows")
  activity.apply(r, { kind = "message", text = "done" }, false)
  activity.apply(r, { kind = "tool_call", id = "e", tool_kind = "read", title = "e", status = "completed" }, false)
  activity.apply(r, { kind = "tool_call", id = "f", tool_kind = "read", title = "f", status = "completed" }, false)
  eq({ 12, 13, "▸ read 2" }, fold_at(r, 12), "a message starts a new block")
  eq({ "", "done", "" }, vim.api.nvim_buf_get_lines(activity.buf(r), 8, 11, false), "an empty line around the message")
  panel.close()
end)

test("the panel opens on the end of a long conversation, also with splitkeep=screen", function()
  local r = base .. "/splitkeep"
  local events = { { kind = "turn_started", mode = "raw", note = "go" } }
  for i = 1, 100 do
    events[#events + 1] = { kind = "message", text = "line " .. i .. "\n" }
  end
  activity.rebuild(r, events)
  vim.o.splitkeep = "screen"
  panel.open(r)
  vim.o.splitkeep = "cursor"
  local conv = vim.fn.win_findbuf(activity.buf(r))[1]
  eq(vim.api.nvim_buf_line_count(activity.buf(r)), vim.api.nvim_win_get_cursor(conv)[1], "cursor on the last line")
  activity.apply(r, { kind = "message", text = "more" }, false)
  eq(vim.api.nvim_buf_line_count(activity.buf(r)), vim.api.nvim_win_get_cursor(conv)[1], "follows the stream")
  panel.close()
end)

test("the end of the conversation sits two rows above the input, and the view stops there", function()
  local r = base .. "/margin"
  panel.open(r)
  local win = vim.fn.win_findbuf(activity.buf(r))[1]
  local buf = activity.buf(r)
  local height = vim.api.nvim_win_get_height(win)
  local function under_end()
    vim.cmd.redraw()
    -- As the editor does once the screen is drawn.
    vim.api.nvim_exec_autocmds("WinScrolled", {})
    vim.cmd.redraw()
    local last = vim.api.nvim_buf_line_count(buf)
    local row = vim.fn.screenpos(win, last, 1).row
    if row == 0 then
      return nil
    end
    local bottom = vim.fn.win_screenpos(win)[1] + height - 1
    return bottom - row
  end
  activity.rebuild(r, { { kind = "turn_started", mode = "raw", note = "short" } })
  vim.cmd.redraw()
  eq(1, vim.fn.line("w0", win), "shorter than the window: nothing moves")
  local lines = {}
  for i = 1, height * 2 do
    lines[i] = "line " .. i
  end
  activity.apply(r, { kind = "message", text = table.concat(lines, "\n\n") }, false)
  eq(activity.MARGIN, under_end(), "following: two empty rows under the end")
  eq(true, (activity.follow(r)), "which is the end")
  for _, keys in ipairs({ "\5\5\5", "zt", "\6" }) do
    vim.api.nvim_win_call(win, function()
      vim.cmd("normal! " .. keys)
    end)
    vim.cmd.redraw()
    eq(activity.MARGIN, under_end(), "no further down than that: " .. vim.fn.keytrans(keys))
  end
  -- Folds at the end: the tool calls of a block that ended.
  activity.apply(r, { kind = "tool_call", id = "m1", tool_kind = "read", title = "a", status = "completed" }, false)
  activity.apply(r, { kind = "tool_call", id = "m2", tool_kind = "read", title = "b", status = "completed" }, false)
  activity.apply(r, { kind = "turn_ended", stop_reason = "end_turn" }, false)
  eq(activity.MARGIN, under_end(), "with a fold at the end")
  -- A taller window: the view does not leave more empty rows than that.
  vim.api.nvim_win_set_height(win, height + 4)
  height = height + 4
  vim.cmd.redraw()
  eq(activity.MARGIN, under_end(), "resized")
  vim.api.nvim_win_set_height(win, height - 4)
  height = height - 4
  vim.cmd.redraw()
  eq(activity.MARGIN, under_end(), "resized back")
  -- Scrolled up, the view stays where the user put it.
  vim.api.nvim_win_set_cursor(win, { 3, 0 })
  vim.cmd.redraw()
  local top = vim.fn.line("w0", win)
  activity.apply(r, { kind = "note", text = "more" }, false)
  vim.cmd.redraw()
  eq(top, vim.fn.line("w0", win), "not following: no move")
  -- Other windows scroll as they do.
  local other = vim.api.nvim_create_buf(false, true)
  vim.api.nvim_buf_set_lines(other, 0, -1, false, { "a", "b", "c" })
  local float = vim.api.nvim_open_win(other, false, { relative = "editor", row = 1, col = 1, width = 10, height = 5 })
  vim.api.nvim_win_call(float, function()
    vim.cmd("normal! G\5\5")
  end)
  vim.cmd.redraw()
  eq(3, vim.fn.line("w0", float), "a float scrolls past its end")
  vim.api.nvim_win_close(float, true)
  panel.open(root)
end)

test("the conversation scrolls by whole lines, with a paragraph that grows past the window", function()
  local r = base .. "/scroll"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  panel.open(r)
  local conv = vim.fn.win_findbuf(activity.buf(r))[1]
  eq(false, vim.wo[conv].smoothscroll, "no smooth scrolling: no <<< over a line scrolled in part")
  ok(conv ~= vim.api.nvim_get_current_win(), "focus is elsewhere")
  local chunk = ("word "):rep(vim.o.columns)
  for _ = 1, vim.api.nvim_win_get_height(conv) + 5 do
    activity.apply(r, { kind = "message", text = chunk }, false)
  end
  vim.cmd.redraw()
  local last = vim.api.nvim_buf_line_count(activity.buf(r))
  local len = #vim.api.nvim_buf_get_lines(activity.buf(r), last - 1, last, false)[1]
  ok(vim.fn.screenpos(conv, last, len).row > 0, "end of the paragraph is on screen")
  -- Scrolled back by the user: the view is left where it is.
  vim.api.nvim_win_set_cursor(conv, { 1, 0 })
  vim.cmd.redraw()
  activity.apply(r, { kind = "message", text = chunk }, false)
  vim.cmd.redraw()
  eq(1, vim.api.nvim_win_get_cursor(conv)[1], "cursor not moved")
  panel.close()
end)

test("panel: conversation, input and no status pane at the bottom", function()
  panel.close()
  vim.o.list = true
  vim.cmd("DevActivity")
  ok(panel.is_open(root), "open")
  local conv, inp = conv_win(), panel.input_win()
  eq("dev://input" .. root, vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(inp)), "input buffer")
  local tab_wins = vim.api.nvim_tabpage_list_wins(0)
  eq(4, #tab_wins, "file, conversation, agents strip and input windows")
  eq(math.max(10, math.floor(vim.o.lines * 0.4)), vim.api.nvim_win_get_height(conv), "conversation height")
  eq(3, vim.fn.winheight(inp), "input text height")
  eq(vim.o.columns, vim.api.nvim_win_get_width(inp), "full width")
  eq(vim.o.columns - require("dev.agents").width() - 1, vim.api.nvim_win_get_width(conv), "beside the strip")
  eq(screen_row(conv) + vim.api.nvim_win_get_height(conv) + 1, screen_row(inp), "input under the conversation")
  eq(vim.o.lines - vim.o.cmdheight, screen_row(inp) + vim.api.nvim_win_get_height(inp), "input at the bottom")
  ok(vim.wo[inp].winfixheight, "input winfixheight")
  ok(not vim.wo[conv].list and not vim.wo[inp].list, "no list chars: trailing spaces of a stream or a draft unmarked")
  vim.o.list = false
  ok(vim.wo[inp].winbar:find("○", 1, true), "the idle bar above the input")
  eq("ask OpenCode · s send · ↑ history · q close", input_hint(), "hint in the empty input")
  eq(
    "❯ ",
    vim.api.nvim_eval_statusline(vim.wo[inp].statuscolumn, { winid = inp, use_statuscol_lnum = 1 }).str,
    "prompt marker"
  )
  eq("markdown.dev-input", vim.bo[vim.api.nvim_win_get_buf(inp)].filetype, "input filetype")
  eq("acwrite", vim.bo[vim.api.nvim_win_get_buf(inp)].buftype, "input buftype")
  eq(main_buf, vim.api.nvim_get_current_buf(), "focus not moved")
end)

test("image paste keeps the caption editable and saves the attachment in the draft", function()
  local clip, client = require("dev.clipboard"), require("dev.client")
  local read, request = clip.read, client.request
  local buf = input.buf(root)
  local captured, finish
  clip.read = function(cb)
    cb(nil, "aW1hZ2U=")
  end
  client.request = function(_, method, params, cb)
    captured, finish = { method, params.root, params.data }, cb
  end
  vim.api.nvim_buf_call(buf, function()
    vim.cmd("DevPasteImage")
  end)
  clip.read, client.request = read, request
  eq({ "dev/image/put", root, "aW1hZ2U=" }, captured)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "typed during upload" })
  local id = string.rep("a", 43)
  finish(nil, { id = id })
  local marker = "[dev-image:" .. id .. "]"
  eq({ marker, "typed during upload" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false))
  eq(marker .. "\ntyped during upload", require("dev.history").draft(root))
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  input.save_draft(root)
end)

test("the input scrolls by whole lines and its status column keeps its width", function()
  local w = panel.input_win()
  eq(false, vim.wo[w].smoothscroll, "no smooth scrolling: no <<< over a line scrolled in part")
  ok(vim.wo[w].statuscolumn:find("%-2.2{", 1, true), "fixed width: " .. vim.wo[w].statuscolumn)
  local buf = input.buf(root)
  local text = {}
  for i = 1, 12 do
    text[i] = ("paragraph %d "):format(i) .. ("word "):rep(40)
  end
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, text)
  local offsets = {}
  for _, cmd in ipairs({ "normal! G", "$put =''", "normal! gg" }) do
    vim.api.nvim_win_call(w, function()
      vim.cmd(cmd)
    end)
    vim.cmd.redraw()
    offsets[#offsets + 1] = vim.fn.getwininfo(w)[1].textoff
  end
  eq({ 2, 2, 2 }, offsets, "status column width")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
end)

test("ask without text focuses the input in insert mode at the end", function()
  local entered
  local au = vim.api.nvim_create_autocmd("InsertEnter", {
    callback = function()
      entered = { vim.api.nvim_get_current_win(), vim.api.nvim_win_get_cursor(0) }
    end,
  })
  local main_win = vim.fn.bufwinid(main_buf)
  local buf = input.buf(root)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "a", "bc" })
  for _, open in ipairs({ false, true }) do
    if not open then
      panel.close()
    end
    vim.api.nvim_set_current_win(main_win)
    local n = #vim.api.nvim_tabpage_list_wins(0)
    entered = nil
    dev.ask()
    ok(panel.is_open(root), "panel open")
    eq(open and n or n + 3, #vim.api.nvim_tabpage_list_wins(0), "windows")
    eq(panel.input_win(), vim.api.nvim_get_current_win(), "cursor in the input")
    vim.api.nvim_feedkeys(vim.keycode("<Esc>"), "x", false)
    eq({ panel.input_win(), { 2, 2 } }, entered, "insert mode at the end")
  end
  vim.api.nvim_del_autocmd(au)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
end)

test("the input sends on s and :w in normal mode, and stays open", function()
  local buf = input.buf(root)
  local function check(n, note, how)
    wait(function()
      return #received("dev/send") == n + 1
    end, how .. " send")
    eq(note, received("dev/send")[n + 1].params.note, how .. " note")
    eq(true, received("dev/send")[n + 1].params.raw, how .. " raw")
    eq({ "" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), how .. " cleared")
    ok(not vim.bo[buf].modified, how .. " unmodified")
    ok(panel.is_open(root), how .. " panel open")
    eq(panel.input_win(), vim.api.nvim_get_current_win(), how .. " cursor in the input")
    eq("n", vim.api.nvim_get_mode().mode, how .. " normal mode")
  end
  vim.api.nvim_set_current_win(panel.input_win())

  local n, answers = #received("dev/send"), count("answer")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "why?", "", "```rs", "fn f() {}", "```" })
  vim.api.nvim_feedkeys("s", "x", false)
  check(n, "why?\n\n```rs\nfn f() {}\n```", "s")
  wait(has_line("  ```rs"), "multi-line prompt indented in the conversation")
  raw_turn_done(answers)

  n, answers = #received("dev/send"), count("answer")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "written" })
  vim.cmd.write()
  check(n, "written", ":w")
  raw_turn_done(answers)

  n, answers = #received("dev/send"), count("answer")
  vim.api.nvim_feedkeys(vim.keycode("ihello<CR>world<C-s><Esc>"), "x", false)
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  eq(n, #received("dev/send"), "<CR> and <C-s> do not send")
  vim.api.nvim_feedkeys("s", "x", false)
  check(n, "hello\nworld", "s after insert")
  raw_turn_done(answers)

  notifications = {}
  n = #received("dev/send")
  vim.api.nvim_feedkeys("s", "x", false)
  eq({ { msg = "dev: nothing to send", level = vim.log.levels.WARN } }, notifications, "empty input warns")
  eq(n, #received("dev/send"), "empty input not sent")
end)

-- Setting 'modified' redraws every line of the conversation window: not on each keystroke.
test("typing in the input sets no option, the draft is no pending write once insert mode ends", function()
  local buf = input.buf(root)
  vim.api.nvim_set_current_win(panel.input_win())
  local sets = 0
  local au = vim.api.nvim_create_autocmd("OptionSet", {
    pattern = "modified",
    callback = function()
      sets = sets + 1
    end,
  })
  -- What a keystroke in insert mode does.
  for _, text in ipairs({ "a", "a draft" }) do
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, { text })
    vim.api.nvim_exec_autocmds("TextChangedI", { buffer = buf })
  end
  eq(0, sets, "'modified' left alone while typing")
  ok(vim.bo[buf].modified, "modified while typing")
  vim.api.nvim_exec_autocmds("InsertLeave", { buffer = buf })
  ok(not vim.bo[buf].modified, "unmodified once insert mode ends")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "a draft, edited" })
  vim.api.nvim_exec_autocmds("TextChanged", { buffer = buf })
  ok(not vim.bo[buf].modified, "unmodified after a normal mode change")
  vim.api.nvim_del_autocmd(au)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
end)

local history = require("dev.history")

local function input_lines()
  return vim.api.nvim_buf_get_lines(input.buf(root), 0, -1, false)
end

test("sent prompts are kept on disk and recalled with the arrows", function()
  local sent = history.list(root)
  eq({ "why?\n\n```rs\nfn f() {}\n```", "written", "hello\nworld" }, vim.list_slice(sent, #sent - 2), "history")
  local on_disk = {}
  for line in io.lines(vim.fn.stdpath("state") .. "/dev/prompts/" .. root:gsub("/", "%%")) do
    on_disk[#on_disk + 1] = vim.json.decode(line).text
  end
  eq(sent, on_disk, "file")

  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "half typed" })
  local function key(k)
    vim.api.nvim_feedkeys(vim.keycode(k), "x", false)
  end
  key("<Up>")
  eq({ "hello", "world" }, input_lines(), "newest prompt")
  key("<Up>")
  eq({ "written" }, input_lines(), "older prompt")
  key("<Down>")
  key("<Down>")
  eq({ "half typed" }, input_lines(), "what was being typed comes back")
  key("<Down>")
  eq({ "half typed" }, input_lines(), "nothing newer")
  key("A more<C-Up><Esc>")
  eq({ "half typed more" }, input_lines(), "no history key in insert mode")
  key("<Up><Up>A again<Esc>")
  eq({ "written again" }, input_lines(), "a recalled prompt can be edited")
  key("<Down>")
  eq({ "written again" }, input_lines(), "an edited recall is what is being typed now")
  key("<Up>")
  eq({ "hello", "world" }, input_lines(), "history starts from the newest again")
  key("<Down>")
  eq({ "written again" }, input_lines(), "and the edit comes back")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
end)

test("the unsent text is written to disk and comes back in a new input buffer", function()
  local file = vim.fn.stdpath("state") .. "/dev/drafts/" .. root:gsub("/", "%%")
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_feedkeys(vim.keycode("inot sent<CR>yet<Esc>"), "x", false)
  eq({ "not sent", "yet" }, vim.fn.readfile(file), "draft file after leaving insert mode")
  local old = input.buf(root)
  panel.close()
  vim.api.nvim_buf_delete(old, { force = true })
  ok(input.buf(root) ~= old, "new buffer")
  eq({ "not sent", "yet" }, input_lines(), "draft restored")
  ok(not vim.bo[input.buf(root)].modified, "restored draft is not a pending write")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  input.save_draft(root)
  eq(0, vim.fn.filereadable(file), "no draft file for an empty input")
  panel.open(root)
end)

--- The text of the bar, without the sign that tells whether the conversation follows its end.
local function input_bar()
  local str =
    vim.api.nvim_eval_statusline(vim.wo[panel.input_win()].winbar, { winid = panel.input_win(), use_winbar = true }).str
  return (str:gsub("  %-$", "", 1):gsub("  ↓$", "", 1))
end

local pending_ns = vim.api.nvim_get_namespaces()["dev.activity.pending"]

--- `{ row, lines }` of the pending prompts under the conversation of `r`, nil without any.
local function pending(r)
  local marks = vim.api.nvim_buf_get_extmarks(activity.buf(r or root), pending_ns, 0, -1, { details = true })
  if #marks == 0 then
    return nil
  end
  eq(1, #marks, "one block of pending prompts")
  local out = {}
  local virt = marks[1][4].virt_lines
  -- Under those that wait in the daemon's queue: the key that sends them now.
  local hint = virt[#virt]
  if hint[1][2] == "DevFooter" then
    eq("  ctrl-enter to send now", hint[1][1], "the hint under the prompts that wait")
    ok(#activity.queue(r or root) > 0, "said only while some wait in the queue")
    table.remove(virt)
  else
    eq(0, #activity.queue(r or root), "no hint: none waits in the queue")
  end
  for _, chunks in ipairs(virt) do
    eq("DevPendingPrompt", chunks[1][2], "pending prompt highlight")
    out[#out + 1] = table.concat(vim.tbl_map(function(c)
      return c[1]
    end, chunks))
  end
  return { marks[1][2], out }
end

local function type_and_send(text)
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, vim.split(text, "\n"))
  vim.api.nvim_feedkeys("s", "x", false)
end

test("a prompt sent during a turn is queued, can be taken back, and runs after the turn", function()
  ok(input_bar():match("^ ○ "), "the idle bar: " .. input_bar())
  local height = vim.fn.winheight(panel.input_win())
  type_and_send("hold")
  wait(has_line("❯ hold"), "first turn")
  local bar = input_bar()
  ok(bar:match("^ [⠀-⣿]+ main · OpenCode is working · %d+s$"), "spinner bar: " .. bar)
  eq(height, vim.fn.winheight(panel.input_win()), "the bar does not take lines from the input")
  wait(function()
    return input_bar() ~= bar
  end, "spinner animates")
  notifications = {}
  type_and_send("second thing")
  eq({ #lines() - 1, { "", "❯ second thing" } }, pending(), "pending under the last line as soon as sent")
  wait(function()
    return #activity.queue(root) == 1
  end, "queued")
  eq({ "" }, input_lines(), "input cleared")
  ok(input_bar():match(" is working · %d+s  ⧗ 1$"), "queue count in the bar: " .. input_bar())
  ok(not has_line("❯ second thing")(), "not started")
  type_and_send("third\nin two lines")
  wait(function()
    return #activity.queue(root) == 2
  end, "queued twice")
  eq(
    { #lines() - 1, { "", "❯ second thing", "", "❯ third", "  in two lines" } },
    pending(),
    "pending prompts stack"
  )
  ok(input_bar():match("  ⧗ 2$"), "queue count in the bar: " .. input_bar())

  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "typed meanwhile" })
  vim.cmd("DevUnqueue")
  wait(function()
    return #activity.queue(root) == 1
  end, "unqueued")
  wait(function()
    return input_lines()[1] == "third"
  end, "prompt back in the input")
  eq({ "third", "in two lines", "", "typed meanwhile" }, input_lines(), "above the input text")
  eq({ #lines() - 1, { "", "❯ second thing" } }, pending(), "no longer pending")
  vim.cmd("DevUnqueue")
  wait(function()
    return #activity.queue(root) == 0
  end, "unqueued twice")
  wait(function()
    return #input_lines() == 6
  end, "second prompt back in the input")
  eq({ "second thing", "", "third", "in two lines", "", "typed meanwhile" }, input_lines(), "in send order")
  eq(nil, pending(), "nothing pending")
  ok(not input_bar():find("⧗", 1, true), "queue gone from the bar")
  eq({}, notifications, "taking a prompt back is not an error")

  type_and_send("second thing")
  wait(function()
    return #activity.queue(root) == 1
  end, "queued again")
  local answers = count("answer")
  assert(client():request_sync("test/release", {}, 2000))
  wait(has_line("❯ second thing"), "queued prompt started")
  eq({}, activity.queue(root), "queue empty")
  eq(nil, pending(), "no longer pending once started")
  ok(not input_bar():find("⧗", 1, true), "queue gone from the bar after the start")
  raw_turn_done(answers)
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "bar gone when idle")
end)

test("a prompt steered into the running turn is shown as a prompt and the turn goes on", function()
  type_and_send("hold")
  wait(has_line("❯ hold"), "turn")
  notifications = {}
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "steer: also this" })
  vim.api.nvim_feedkeys("gs", "x", false)
  wait(has_line("❯ steer: also this"), "steered prompt")
  eq({ "" }, input_lines(), "input cleared")
  eq({}, activity.queue(root), "not queued")
  vim.wait(50)
  eq({}, notifications, "answered without an error")
  ok(input_bar():find("is working", 1, true), "still working: " .. input_bar())
  local win = conv_win()
  vim.api.nvim_set_current_win(win)
  vim.api.nvim_win_set_cursor(win, { #lines(), 0 })
  vim.api.nvim_feedkeys("[[", "x", false)
  eq("❯ steer: also this", lines()[vim.api.nvim_win_get_cursor(win)[1]], "prompt jump reaches it")
  -- Those that wait go into the turn too, in their order, when sent now with nothing typed.
  type_and_send("waits one")
  type_and_send("waits two")
  wait(function()
    return #activity.queue(root) == 2
  end, "two wait")
  ok(not has_line("❯ waits one")(), "not taken yet")
  -- <C-CR> is for those alone: what is typed meanwhile stays in the input.
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "not sent yet" })
  vim.api.nvim_feedkeys(vim.keycode("<C-CR>"), "x", false)
  wait(has_line("❯ waits one"), "the prompts that waited, taken")
  -- As one prompt, in the order they waited in.
  local shown = lines()
  local one = vim.fn.index(shown, "❯ waits one")
  eq(
    { "❯ waits one", "", "  waits two" },
    vim.list_slice(shown, one + 1, one + 3),
    "one prompt: " .. vim.inspect(shown)
  )
  eq(1, #vim.tbl_filter(function(p)
    return p.params.steer and p.params.note == "waits one\n\nwaits two"
  end, received("dev/send")), "sent once")
  eq({}, activity.queue(root), "none waits")
  eq({ "not sent yet" }, input_lines(), "what was typed is still in the input")
  ok(not has_line("❯ not sent yet")(), "and was not sent")
  eq({}, notifications, "without a word")
  -- With none waiting it sends nothing, and says which key sends what is typed.
  vim.api.nvim_feedkeys(vim.keycode("<C-CR>"), "x", false)
  eq({ "not sent yet" }, input_lines(), "still there")
  eq("dev: no prompt waits; gs sends what is typed now", notifications[#notifications].msg)
  notifications = {}
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "" })
  ok(input_bar():find("is working", 1, true), "still working: " .. input_bar())
  assert(client():request_sync("test/release", {}, 2000))
  wait(function()
    return dev.status() == "OpenCode idle"
  end, "turn end")

  local r = base .. "/steered"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  activity.apply(
    r,
    { kind = "tool_call", id = "a", tool_kind = "execute", title = "make", status = "in_progress" },
    false
  )
  activity.apply(r, { kind = "steered", note = "and test" }, false)
  activity.apply(r, { kind = "tool_call_update", id = "a", status = "completed" }, false)
  local steered = vim.api.nvim_buf_get_lines(activity.buf(r), 0, -1, false)
  ok(vim.tbl_contains(steered, "✓ execute  make"), "the tool call is still updated: " .. vim.inspect(steered))
  ok(vim.tbl_contains(steered, "❯ and test"), "steered prompt: " .. vim.inspect(steered))
  vim.api.nvim_set_current_win(vim.fn.bufwinid(main_buf))
end)

test("the bar lists the agents of the other roots while one of them works", function()
  local function roots(list)
    assert(client():request_sync("test/roots", { roots = list }, 2000))
  end
  local here = { root = root, agent = "opencode", state = "idle", turns = 3, queued = 0 }
  roots({ here, { root = "/w/hippo", agent = "claude", state = "idle", turns = 1, queued = 0 } })
  vim.wait(100)
  ok(input_bar():match("^ ○ "), "the idle bar while every agent is idle: " .. input_bar())
  roots({
    here,
    { root = "/w/hippo", agent = "claude", state = "idle", turns = 1, queued = 0 },
    { root = "/w/safetensors", agent = "claude", state = "working", turns = 4, queued = 2 },
  })
  wait(function()
    return vim.wo[panel.input_win()].winbar ~= ""
  end, "bar shown")
  local bar = input_bar()
  ok(bar:match("○ hippo  [⠀-⣿]+ safetensors ⧗2 $"), "other roots on the bar: " .. bar)
  ok(not bar:find(vim.fs.basename(root), 1, true), "this root is not listed")
  roots({ here })
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "bar gone")
end)

local function push(u, live_only)
  assert(client():request_sync("test/update", { root = root, update = u, live_only = live_only }, 2000))
end

local function working()
  local st = dev_client.states[root]
  return st.session and st.session.state == "working"
end

test("cancel puts the prompts of the waiting sends back in the input, in send order, once", function()
  for i, order in ipairs({ "updates", "errors", "mixed" }) do
    assert(client():request_sync("test/cancel_order", { order = order }, 2000))
    type_and_send("hold")
    wait(working, "turn " .. order)
    for _, text in ipairs({ "one", "two\nlines", "three" }) do
      type_and_send(text)
    end
    dev.send("the note of a sketch")
    wait(function()
      return #activity.queue(root) == 4
    end, "queued " .. order)
    -- A send of another client, whose drop the daemon reports later.
    push({ kind = "queued", id = 100 + i, mode = "raw", note = "theirs", client_id = "other-" .. i })
    wait(function()
      return #activity.queue(root) == 5
    end, "queued theirs " .. order)
    vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "mine" })
    notifications = {}
    vim.cmd("DevCancel")
    if not vim.wait(5000, function()
      return not working()
    end, 10) then
      local state = client():request_sync("test/state", {}, 2000)
      fail(
        ("timed out waiting for cancelled %s: the fake daemon %s, the session %s"):format(
          order,
          vim.inspect(state and state.result),
          vim.inspect(dev_client.states[root].session)
        )
      )
    end
    push({ kind = "unqueued", id = 100 + i, client_id = "other-" .. i })
    local expected = { "one", "", "two", "lines", "", "three", "", "the note of a sketch", "", "theirs", "", "mine" }
    wait(function()
      return vim.deep_equal(expected, input_lines())
    end, "prompts back " .. order)
    vim.wait(50)
    eq(expected, input_lines(), "restored once " .. order)
    eq({}, activity.queue(root), "queue empty " .. order)
    eq(nil, pending(), "nothing pending " .. order)
    eq({}, notifications, "no error " .. order)
  end
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
end)

test("a replay leaves the conversation's window at the end it followed, or where it looked", function()
  local r = base .. "/replayed"
  panel.open(r)
  local conv = vim.fn.win_findbuf(activity.buf(r))[1]
  local events = { { kind = "turn_started", mode = "raw", note = "go" } }
  for k = 1, vim.api.nvim_win_get_height(conv) * 3 do
    events[#events + 1] = { kind = "message", text = "line " .. k .. "\n\n" }
  end
  activity.rebuild(r, events)
  vim.cmd.redraw()
  local n = vim.api.nvim_buf_line_count(activity.buf(r))
  eq(n, vim.fn.line("w$", conv), "at the end")
  activity.rebuild(r, events)
  vim.cmd.redraw()
  eq(n, vim.fn.line("w$", conv), "still at the end")
  vim.api.nvim_win_call(conv, function()
    vim.fn.winrestview({ topline = 5, lnum = 7 })
  end)
  activity.rebuild(r, events)
  vim.cmd.redraw()
  eq({ 5, 7 }, { vim.fn.line("w0", conv), vim.api.nvim_win_get_cursor(conv)[1] }, "where it looked")
  panel.close()
  panel.open(root)
end)

test("pending prompts stay in view under the streamed output and come back from a replay", function()
  local r = base .. "/pending"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  panel.open(r)
  local conv = vim.fn.win_findbuf(activity.buf(r))[1]
  activity.pend(r, "c-1", "waiting\nfor its turn", "raw")
  activity.pend(r, "c-2", nil, "sketch")
  for k = 1, vim.api.nvim_win_get_height(conv) * 2 do
    activity.apply(r, { kind = "message", text = "line " .. k .. "\n" }, false)
  end
  vim.cmd.redraw()
  local n = vim.api.nvim_buf_line_count(activity.buf(r))
  eq({ n - 1, { "", "❯ waiting", "  for its turn", "", "❯ sketch" } }, pending(r), "under the last line")
  local top = vim.fn.line("w0", conv)
  ok(top > 1, "scrolled")
  ok(
    vim.api.nvim_win_text_height(conv, { start_row = top - 1 }).all <= vim.api.nvim_win_get_height(conv),
    "all on screen"
  )
  activity.apply(r, { kind = "queued", id = 7, mode = "raw", note = "waiting\nfor its turn", client_id = "c-1" }, false)
  activity.apply(
    r,
    { kind = "turn_started", mode = "raw", note = "waiting\nfor its turn", client_id = "c-1", queue_id = 7 },
    false
  )
  eq({ "", "❯ sketch" }, pending(r)[2], "taken by its turn")
  activity.unpend(r, "c-2")
  eq(nil, pending(r), "failed send")
  panel.close()
  panel.open(root)

  local long = {}
  for k = 1, 8 do
    long[k] = "l" .. k
  end
  activity.pend(r, "c-3", "not answered yet", "raw")
  activity.rebuild(r, {
    { update = { kind = "turn_started", mode = "raw", note = "go" } },
    { update = { kind = "queued", id = 1, mode = "raw", note = "started", client_id = "x-1" } },
    { update = { kind = "queued", id = 2, mode = "raw", note = table.concat(long, "\n"), client_id = "x-2" } },
    { update = { kind = "queued", id = 3, mode = "raw", note = "taken back", client_id = "x-3" } },
    { update = { kind = "queued", id = 4, mode = "sketch", note = "fix", client_id = "c-3" } },
    { update = { kind = "unqueued", id = 3, client_id = "x-3" } },
    { update = { kind = "turn_ended", stop_reason = "end_turn" } },
    { update = { kind = "turn_started", mode = "raw", note = "started", queue_id = 1 } },
  })
  eq({
    "",
    "❯ l1",
    "  l2",
    "  l3",
    "  l4",
    "  l5",
    "  … 3 more lines",
    "",
    "❯ sketch fix",
  }, pending(r)[2], "rebuilt from the replay, in send order")
  eq(
    { 2, 4 },
    vim.tbl_map(function(q)
      return q.id
    end, activity.queue(r)),
    "queue"
  )
end)

test("the prompts that waited behind each other are taken by the one prompt they went as", function()
  local r = base .. "/merged"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  activity.pend(r, "m-1", "one", "raw")
  activity.pend(r, "m-2", "two", "raw")
  activity.pend(r, "m-3", "three", "raw")
  activity.apply(r, { kind = "queued", id = 1, mode = "raw", note = "one", client_id = "m-1" }, false)
  activity.apply(r, { kind = "queued", id = 2, mode = "raw", note = "two", client_id = "m-2" }, false)
  activity.apply(r, { kind = "queued", id = 3, mode = "raw", note = "three", client_id = "m-3" }, false)
  eq(3, #activity.queue(r), "three wait")
  activity.apply(r, { kind = "turn_ended", stop_reason = "end_turn" }, false)
  activity.apply(r, {
    kind = "turn_started",
    mode = "raw",
    note = "one\n\ntwo",
    client_id = "m-1",
    queue_id = 1,
    merged = { { queue_id = 2, client_id = "m-2" } },
  }, false)
  eq(
    { 3 },
    vim.tbl_map(function(q)
      return q.id
    end, activity.queue(r)),
    "the one not taken along still waits"
  )
  eq({ "", "❯ three" }, pending(r)[2])
  local shown = vim.api.nvim_buf_get_lines(activity.buf(r), 0, -1, false)
  ok(vim.list_contains(shown, "❯ one") and vim.list_contains(shown, "  two"), vim.inspect(shown))
  activity.unpend(r, "m-3")
end)

test("a pending prompt stays on screen while the paragraph above it grows and wraps", function()
  local r = base .. "/pending-wrap"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  panel.open(r)
  local conv = vim.fn.win_findbuf(activity.buf(r))[1]
  local function shown()
    vim.cmd.redraw()
    local pos, rows = vim.fn.win_screenpos(conv), {}
    for row = pos[1], pos[1] + vim.api.nvim_win_get_height(conv) - 1 do
      local chars = {}
      for col = pos[2], pos[2] + vim.api.nvim_win_get_width(conv) - 1 do
        chars[#chars + 1] = vim.fn.screenstring(row, col)
      end
      rows[#rows + 1] = table.concat(chars)
    end
    return table.concat(rows, "\n")
  end
  for k = 1, vim.api.nvim_win_get_height(conv) do
    activity.apply(r, { kind = "message", text = "line " .. k .. "\n\n" }, false)
  end
  activity.pend(r, "w-1", "waiting for its turn", "raw")
  ok(shown():find("❯ waiting for its turn", 1, true), "shown at first:\n" .. shown())
  local lost = {}
  for k = 1, 400 do
    activity.apply(r, { kind = "message", text = "word" .. k .. " " }, false)
    if not shown():find("❯ waiting for its turn", 1, true) then
      lost[#lost + 1] = k
    end
  end
  eq({}, lost, "never off screen:\n" .. shown())
  activity.unpend(r, "w-1")
  panel.close()
  panel.open(root)
end)

test("a prompt sent while a tool call's line wraps is on screen at once, and stays", function()
  for case, rows in pairs({ few = 3, many = 40 }) do
    local r = base .. "/pending-tool-" .. case
    activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
    panel.open(r)
    local conv = vim.fn.win_findbuf(activity.buf(r))[1]
    local function shown()
      vim.cmd.redraw()
      local pos, out = vim.fn.win_screenpos(conv), {}
      for row = pos[1], pos[1] + vim.api.nvim_win_get_height(conv) - 1 do
        local chars = {}
        for col = pos[2], pos[2] + vim.api.nvim_win_get_width(conv) - 1 do
          chars[#chars + 1] = vim.fn.screenstring(row, col)
        end
        out[#out + 1] = table.concat(chars)
      end
      return table.concat(out, "\n")
    end
    for k = 1, vim.api.nvim_win_get_height(conv) do
      activity.apply(r, { kind = "message", text = "line " .. k .. "\n\n" }, false)
    end
    -- As in a turn at work: calls that are done, folded, above the one that runs.
    for k = 1, 4 do
      local id = "done" .. k
      activity.apply(
        r,
        { kind = "tool_call", id = id, tool_kind = "read", title = "read " .. k, status = "pending" },
        true
      )
      activity.apply(r, { kind = "tool_call_update", id = id, status = "completed" }, true)
    end
    local title = ("cargo test --workspace "):rep(math.ceil(rows * vim.api.nvim_win_get_width(conv) / 23))
    activity.apply(r, { kind = "tool_call", id = "t", tool_kind = "execute", title = title, status = "pending" }, true)
    vim.cmd.redraw()
    activity.pend(r, "t-1", "waiting for its turn", "raw")
    ok(shown():find("❯ waiting for its turn", 1, true), case .. ": shown at once:\n" .. shown())
    -- With the cursor on it the call's line is shown whole, and wraps: the end stays in view,
    -- where the line fits in the window with the cursor that is on it.
    if case == "few" then
      local back = vim.api.nvim_get_current_win()
      vim.api.nvim_set_current_win(conv)
      vim.api.nvim_win_set_cursor(conv, { vim.api.nvim_buf_line_count(activity.buf(r)), 0 })
      vim.api.nvim_exec_autocmds("CursorMoved", { buffer = activity.buf(r) })
      ok(#vim.api.nvim_buf_get_lines(activity.buf(r), -2, -1, false)[1] > #title, "whole")
      ok(shown():find("❯ waiting for its turn", 1, true), case .. ": under the line shown whole:\n" .. shown())
      vim.api.nvim_set_current_win(back)
    end
    activity.apply(r, { kind = "tool_call_update", id = "t", status = "in_progress" }, true)
    ok(shown():find("❯ waiting for its turn", 1, true), case .. ": while it runs:\n" .. shown())
    activity.apply(r, { kind = "tool_call_update", id = "t", status = "completed" }, true)
    ok(shown():find("❯ waiting for its turn", 1, true), case .. ": once it is done:\n" .. shown())
    activity.unpend(r, "t-1")
    panel.close()
  end
  panel.open(root)
end)

test("the bar counts the tokens the agent streams and shows how full its context is", function()
  type_and_send("hold")
  wait(working, "turn")
  push({ kind = "message", text = ("x"):rep(3000) })
  push({ kind = "thought", text = ("y"):rep(400), parent = "agent-call" })
  wait(function()
    return input_bar():match(" is working · %d+s · ↓ ~850 tokens$")
  end, "tokens in the bar")
  push({ kind = "usage", used = 41000, size = 100000 }, true)
  push({ kind = "message", text = ("z"):rep(1800) })
  wait(function()
    return input_bar():match(" is working · %d+s · ↓ ~1%.3k tokens · ctx 41%%$")
  end, "context in the bar")
  push({ kind = "message", text = ("w"):rep(48000) })
  wait(function()
    return input_bar():match("↓ ~13k tokens")
  end, "compact count")
  assert(client():request_sync("test/release", {}, 2000))
  wait(function()
    return not working()
  end, "turn end")
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "no bar when idle")
  local here = { root = root, agent = "opencode", state = "idle", turns = 3, queued = 0 }
  local busy = { root = "/w/other", agent = "claude", state = "working", turns = 1, queued = 0 }
  assert(client():request_sync("test/roots", { roots = { here, busy } }, 2000))
  wait(function()
    return input_bar():match("^ ○ main · OpenCode is idle · ctx 41%%.*other $")
  end, "context while idle, when the bar shows")
  assert(client():request_sync("test/roots", { roots = { here } }, 2000))
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "bar gone")
end)

test("subagents: their work is a count on their tool call line, named, their tasks are in the bar", function()
  local r = base .. "/subagents"
  local function apply(u)
    activity.apply(r, u, false)
  end
  apply({ kind = "turn_started", mode = "raw", note = "go" })
  apply({
    kind = "tool_call",
    id = "ag",
    tool_name = "Agent",
    tool_kind = "think",
    title = "Daemon change sets",
    status = "in_progress",
  })
  apply({
    kind = "tool_call",
    id = "s1",
    parent = "ag",
    tool_name = "Read",
    tool_kind = "read",
    title = "a",
    status = "pending",
  })
  apply({ kind = "tool_call_update", id = "s1", parent = "ag", status = "completed" })
  apply({ kind = "message", text = "subagent text", parent = "ag" })
  apply({ kind = "thought", text = "subagent thought", parent = "ag" })
  apply({
    kind = "tool_call",
    id = "s2",
    parent = "ag",
    tool_name = "Bash",
    tool_kind = "execute",
    title = "b",
    status = "pending",
  })
  local buf = activity.buf(r)
  eq(
    { "❯ go", "", "● agent  Daemon change sets · 2 tool calls  in_progress" },
    vim.api.nvim_buf_get_lines(buf, 0, -1, false),
    "one line for the subagent"
  )
  apply({ kind = "tool_call_update", id = "ag", status = "completed" })
  eq(
    "✓ agent  Daemon change sets · 2 tool calls",
    vim.api.nvim_buf_get_lines(buf, 2, 3, false)[1],
    "updated in place"
  )
  -- The daemon names a subagent on the update that starts its call, which replays keep.
  apply({ kind = "tool_call", id = "ag2", tool_name = "Agent", title = "Map it", name = "brave-otter" })
  apply({ kind = "tool_call_update", id = "ag2", status = "completed" })
  eq("✓ agent  brave-otter · Map it", vim.api.nvim_buf_get_lines(buf, 3, 4, false)[1], "its name")

  local subagents = {
    { id = "a1", name = "Daemon change sets for the tour of everything since the last review", tools = 3 },
    { id = "a2", name = "Tour and ask-about-hunk keys in the editor plugin", tools = 5 },
  }
  local here = { root = root, agent = "opencode", state = "working", turns = 3, queued = 0, subagents = subagents }
  assert(client():request_sync("test/roots", { roots = { here } }, 2000))
  wait(function()
    return input_bar():find("2 agents", 1, true)
  end, "agents in the bar")
  local bar = input_bar()
  ok(bar:match("^ ○ main · OpenCode is idle · ctx 41%%  2 agents running$"), "a count, no names: " .. bar)
  ok(vim.api.nvim_strwidth(bar) <= vim.api.nvim_win_get_width(panel.input_win()), "one line: " .. bar)
  assert(
    client():request_sync("test/roots", { roots = { { root = root, state = "idle", turns = 3, queued = 0 } } }, 2000)
  )
  wait(function()
    return not input_bar():find("running", 1, true)
  end, "agents gone")

  local shells = { { id = "c1", command = "sleep 300", since = os.time() } }
  local left = { root = root, agent = "opencode", state = "idle", turns = 3, queued = 0, shells = shells }
  assert(client():request_sync("test/roots", { roots = { left } }, 2000))
  wait(function()
    return input_bar():find("1 command in background", 1, true)
  end, "an idle agent's command in the background, in the bar")
  ok(require("dev").status():find("1 in background", 1, true), "and in the status: " .. require("dev").status())
  assert(
    client():request_sync("test/roots", { roots = { { root = root, state = "idle", turns = 3, queued = 0 } } }, 2000)
  )
  wait(function()
    return not input_bar():find("background", 1, true)
  end, "until it exits")

  assert(client():request_sync("test/session", { usage = { used = 1, size = 4 }, subagents = { subagents[2] } }, 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_bar():match("· ctx 25%%  1 agent running$") ~= nil
  end, "from the subscribed session")
  assert(client():request_sync("test/session", vim.empty_dict(), 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "gone after a new subscribe")
end)

test("the agents strip is open beside the conversation with the panel, <leader>ag a plain toggle", function()
  local agents = require("dev.agents")

  panel.open(root)
  local input_win = panel.input_win()
  local conv = panel.conv_of(input_win)
  local function strip()
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(w)) == "dev://agents" .. root then
        return w
      end
    end
  end
  local function roots_with(subagents)
    local here = { root = root, agent = "opencode", state = "idle", turns = 3, queued = 0, subagents = subagents }
    assert(client():request_sync("test/roots", { roots = { here } }, 2000))
    wait(function()
      return #dev_client.states[root].subagents == #subagents
    end, #subagents .. " subagents")
  end
  local width = vim.api.nvim_win_get_width
  local last = vim.api.nvim_buf_line_count(activity.buf(root))
  vim.api.nvim_win_set_cursor(conv, { last, 0 })
  local function following(what)
    eq(last, vim.api.nvim_win_get_cursor(conv)[1], what .. ": the cursor stays on the last line")
    eq(true, (activity.follow(root)), what .. ": following")
  end
  -- The last subscribe of the test before may still be on its way: it had one subagent.
  vim.wait(100)
  roots_with({})
  local w = strip()
  ok(w, "open without subagents")
  eq(
    { "○ main", "  idle" },
    vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, -1, false),
    "main and its state"
  )
  eq(agents.width(), width(w), "its width")
  eq(agents.MIN_WIDTH, agents.width(), "its narrowest in an editor of 80 columns")
  eq(vim.api.nvim_win_get_height(conv), vim.api.nvim_win_get_height(w), "as high as the conversation")
  eq(vim.api.nvim_win_get_position(conv)[1], vim.api.nvim_win_get_position(w)[1], "beside it")
  eq(width(conv) + 1, vim.api.nvim_win_get_position(w)[2], "on its right")
  eq(vim.o.columns, width(input_win), "the input under both, the whole width")
  eq(vim.o.columns, width(conv) + 1 + width(w), "the conversation gave it its width")

  roots_with({ { id = "a1", name = "brave-otter", task = "map the review code", tools = 3 } })
  eq(w, strip(), "the same window with a subagent")
  following("a subagent")
  eq({
    "○ main",
    "  idle",
    "  ● brave-otter           0s",
    "    3 tools · map the revie…",
  }, vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, -1, false), "main first, then its subagents under it")
  -- The daemon says when a subagent started: its time counts from then, not from when it was seen.
  roots_with({ { id = "a1", name = "brave-otter", task = "map the review code", tools = 3, since = os.time() - 3725 } })
  wait(function()
    local line = vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 2, 3, false)[1]
    return line:match("^  ● brave%-otter +1h02m0[5-7]s$") ~= nil
  end, "the time since the daemon's start")
  eq(true, vim.wo[w].winfixbuf, "keeps its buffer")
  ok(panel.owns(w), "a panel window")
  ok(panel.editor_win(w) ~= w, "no file goes there")

  roots_with({})
  eq(w, strip(), "stays once the subagents are gone")
  eq({ "○ main", "  idle" }, vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, -1, false), "main again")
  following("subagents gone")

  vim.api.nvim_feedkeys(vim.keycode("\\ag"), "x", false)
  eq(nil, strip(), "<leader>ag closes it")
  eq(vim.o.columns, width(conv), "its width back to the conversation")
  following("closed")
  roots_with({ { id = "a2", name = "lucky-bison", tools = 1 } })
  eq(nil, strip(), "closed: subagents do not open it")
  panel.close()
  panel.open(root)
  eq(nil, strip(), "the panel reopens without it")
  vim.cmd("DevAgents")
  ok(strip(), ":DevAgents opens it")
  vim.api.nvim_win_close(strip(), true)
  vim.wait(50)
  eq(false, agents.open, "closed by the user: stays closed")
  ok(panel.is_open(root), "the panel stays")
  roots_with({})
  eq(nil, strip(), "still closed")
  agents.toggle()
  ok(strip(), "the toggle opens it")
  panel.close()
  eq(nil, strip(), "closed with the panel")
  panel.open(root)
  ok(strip(), "back with the panel")
end)

test("the strip is a share of the editor's width, within bounds, hidden when too narrow", function()
  local agents = require("dev.agents")
  local columns = vim.o.columns
  local function widths(list)
    local out = {}
    for _, c in ipairs(list) do
      vim.o.columns = c
      out[#out + 1] = agents.width()
    end
    vim.o.columns = columns
    return out
  end
  eq({ 56, 50, 35, 28, 28, 0 }, widths({ 300, 200, 140, 100, 79, 78 }), "a quarter by default")
  agents.opts.width = 30
  eq({ 30, 30, 0 }, widths({ 200, 81, 80 }), "a number of columns")
  agents.opts.width = 0.25
end)

test("a window opened beside the panel right after it opened leaves it open, its strip too", function()
  local agents = require("dev.agents")
  agents.set(true)
  panel.open(root)
  -- Left scrolled up: the open that follows the end again refreshes the bars, which opens the
  -- strip before the panel is done, as the first open of an editor does.
  local conv = conv_win()
  vim.api.nvim_win_set_cursor(conv, { 1, 0 })
  vim.api.nvim_win_call(conv, function()
    vim.fn.winrestview({ topline = 1 })
  end)
  activity.update_follow(root)
  eq(false, (activity.follow(root)), "scrolled up")
  panel.close()
  panel.open(root)
  local function strip()
    return vim.fn.bufwinid("dev://agents" .. root) ~= -1
  end
  ok(strip(), "the strip opened with the panel")
  -- What the review tree does when it opens with the panel: a window on the left of everything,
  -- after which the panel is laid out again across the whole width, its strip closed and opened.
  vim.cmd("topleft vsplit")
  local side = vim.api.nvim_get_current_win()
  panel.fit()
  vim.wait(100)
  local open, input_width = panel.is_open(root), panel.input_win() and vim.api.nvim_win_get_width(panel.input_win())
  vim.api.nvim_win_close(side, true)
  ok(open, "the panel stays open")
  ok(strip(), "its strip too")
  eq(vim.o.columns, input_width, "the panel the whole width again")
end)

test("subagent lines: stopped when their turn ends, running while the subagent lives", function()
  local r = base .. "/stale"
  local function apply(u)
    activity.apply(r, u, false)
  end
  local function tools()
    return vim.api.nvim_buf_get_lines(activity.buf(r), 2, -1, false)
  end
  local function roots(subagents)
    local entry = { root = r, state = "working", turns = 0, queued = 0, subagents = subagents }
    assert(client():request_sync("test/roots", { roots = { entry } }, 2000))
  end
  apply({ kind = "turn_started", mode = "raw", note = "go" })
  apply({ kind = "tool_call", id = "bg", tool_name = "Agent", title = "Watch", status = "in_progress" })
  -- Run in the background: its call completes at once.
  apply({ kind = "tool_call_update", id = "bg", status = "completed" })
  eq({ "✓ agent  Watch" }, tools(), "completed")
  roots({ { id = "bg", name = "Watch" } })
  wait(function()
    return tools()[1] == "● agent  Watch  in_progress"
  end, "running while it lives")
  roots({})
  wait(function()
    return tools()[1] == "✓ agent  Watch"
  end, "done once gone")
  roots({ { id = "bg", name = "Watch" } })
  apply({ kind = "tool_call", id = "fg", tool_name = "Agent", title = "Map", status = "in_progress" })
  apply({ kind = "tool_call", id = "rd", tool_kind = "read", title = "x", status = "pending" })
  wait(function()
    return tools()[1] == "● agent  Watch  in_progress"
  end, "running again")
  apply({ kind = "turn_ended", stop_reason = "end_turn" })
  eq(
    { "✓ agent  Watch", "■ agent  Map  stopped", "■ read  x  stopped" },
    tools(),
    "the end of the turn stops what did not finish"
  )
  roots({})
end)

test("a compaction is one line updated in place, its summary not shown", function()
  local r = base .. "/compaction"
  local function apply(u, live)
    activity.apply(r, u, live or false)
  end
  local buf = activity.buf(r)
  local function shown()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  apply({ kind = "turn_started", mode = "raw", note = "go" })
  panel.open(r)
  apply({ kind = "message", text = "some text\n" })
  apply({ kind = "compaction", id = "k1", status = "started", trigger = "auto" })
  eq({ "❯ go", "", "some text", "", "◇ compacting…" }, shown(), "started, after an empty line")
  apply({ kind = "compaction_summary", id = "k1", text = "The user asked" })
  apply({ kind = "compaction_summary", id = "k1", text = " for X.\nThen Y." })
  apply({ kind = "tool_call", id = "t", tool_kind = "read", title = "f", status = "completed" })
  apply({ kind = "tool_call", id = "u", tool_kind = "read", title = "g", status = "completed" })
  apply({ kind = "compaction_summary", id = "k1", text = "\nAnd Z." })
  eq({
    "❯ go",
    "",
    "some text",
    "",
    "◇ compacting…",
    "✓ read  f",
    "✓ read  g",
  }, shown(), "no summary under its line")
  eq({ 6, 7, "▸ read 2" }, fold_at(r, 6), "tool calls folded")
  eq(nil, fold_at(r, 5), "the compaction line is not folded")
  apply({ kind = "compaction", id = "k1", status = "completed", before = 412000, after = 38000 })
  eq("◆ context compacted · 412k → 38k", shown()[5], "completed, in place")
  local ns = vim.api.nvim_get_namespaces()["dev.activity.hl"]
  local marks = vim.api.nvim_buf_get_extmarks(buf, ns, { 4, 0 }, { 4, -1 }, { details = true })
  eq(
    { "DevCompaction" },
    vim.tbl_map(function(m)
      return m[4].hl_group
    end, marks),
    "highlighted"
  )
  apply({ kind = "turn_ended", stop_reason = "end_turn" })

  -- Outside any turn, live: the summary's chunks start no frame and write nothing.
  local n = #shown()
  apply({ kind = "compaction", id = "k2", status = "started" }, true)
  apply({ kind = "compaction_summary", id = "k2", text = "one" }, true)
  apply({ kind = "compaction_summary", id = "k2", text = " line" }, true)
  eq({ "◇ compacting…" }, vim.list_slice(shown(), n + 1), "the line at once")
  vim.wait(3 * activity.FRAME)
  apply({ kind = "compaction", id = "k2", status = "completed" }, true)
  eq({ "◆ context compacted" }, vim.list_slice(shown(), n + 1), "without sizes, nothing under it")
  apply({ kind = "compaction", id = "k3", status = "started" })
  apply({ kind = "compaction", id = "k3", status = "failed", error = "too\nlong" })
  apply({ kind = "compaction", id = "k4", status = "started" })
  apply({ kind = "compaction", id = "k4", status = "cancelled" })
  eq(
    { "✗ compaction failed: too long", "■ compaction cancelled" },
    vim.list_slice(shown(), n + 2),
    "failed and cancelled"
  )

  local before = shown()
  activity.rebuild(r, {
    { kind = "turn_started", mode = "raw", note = "go" },
    { kind = "message", text = "some text\n" },
    { kind = "compaction", id = "k1", status = "started", trigger = "auto" },
    { kind = "compaction_summary", id = "k1", text = "The user asked for X.\nThen Y." },
    { kind = "tool_call", id = "t", tool_kind = "read", title = "f", status = "completed" },
    { kind = "tool_call", id = "u", tool_kind = "read", title = "g", status = "completed" },
    { kind = "compaction_summary", id = "k1", text = "\nAnd Z." },
    { kind = "compaction", id = "k1", status = "completed", before = 412000, after = 38000 },
    { kind = "turn_ended", stop_reason = "end_turn" },
    { kind = "compaction", id = "k2", status = "started" },
    { kind = "compaction_summary", id = "k2", text = "one line" },
    { kind = "compaction", id = "k2", status = "completed" },
    { kind = "compaction", id = "k3", status = "failed", error = "too\nlong" },
    { kind = "compaction", id = "k4", status = "cancelled" },
  })
  eq(before, shown(), "replayed")
  eq({ 6, 7, "▸ read 2" }, fold_at(r, 6), "folds after a replay")
  panel.open(root)

  local function bar_has(text)
    return function()
      return input_bar():find(text, 1, true) ~= nil
    end
  end
  push({ kind = "compaction", id = "c9", status = "started" }, true)
  wait(bar_has("OpenCode is compacting"), "bar while compacting, idle")
  push({ kind = "compaction", id = "c9", status = "completed" }, true)
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "bar gone")
  assert(client():request_sync("test/session", { compacting = true }, 2000))
  dev_client.subscribe(root)
  wait(bar_has("OpenCode is compacting"), "from the subscribed session")
  assert(client():request_sync("test/session", vim.empty_dict(), 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "gone after a new subscribe")
  local other = { root = "/w/other", agent = "claude", state = "idle", turns = 1, queued = 0, compacting = true }
  assert(client():request_sync("test/roots", { roots = { other } }, 2000))
  wait(bar_has("other"), "another root compacting is busy")
  ok(input_bar():match("[⠀-⣿]+ other $"), "with a spinner: " .. input_bar())
  assert(client():request_sync("test/roots", { roots = {} }, 2000))
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "bar gone again")
  apply({ kind = "note", text = "claude stopped after 10 min of inactivity" })
  eq("· claude stopped after 10 min of inactivity", shown()[#shown()], "a note is one quiet line")
end)

test("a replay cut in the middle of a turn says that the conversation before is not shown", function()
  local r = base .. "/cut"
  local buf = activity.buf(r)
  local cut = "· earlier conversation not replayed: the daemon keeps its latest events only"
  activity.rebuild(r, {
    { kind = "tool_call_update", id = "s1", parent = "a", status = "completed" },
    { kind = "message", text = "done" },
    { kind = "turn_ended", stop_reason = "end_turn" },
  })
  eq({ cut, "done" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "a subagent's event first")
  activity.rebuild(r, { { update = { kind = "message", text = "the end" } } })
  eq({ cut, "the end" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "a message first")
  activity.rebuild(r, { { kind = "turn_started", mode = "raw", note = "go" } })
  eq({ "❯ go", "" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "a whole turn")
  activity.rebuild(r, {})
  eq({ "" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "nothing")
end)

test("the model and effort pickers set the session's config options", function()
  local function options()
    return {
      {
        id = "model",
        name = "Model",
        category = "model",
        value = "sonnet",
        options = {
          { value = "haiku", name = "Haiku" },
          { value = "sonnet", name = "Sonnet", description = "Balanced" },
          { value = "opus", name = "Opus" },
        },
      },
      {
        id = "thinking",
        name = "Thinking",
        category = "thought_level",
        value = "medium",
        options = { { value = "low", name = "Low" }, { value = "medium", name = "Medium" } },
      },
    }
  end
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  notifications = {}
  vim.cmd("DevModel")
  eq(
    { { msg = "dev: no model to choose from yet: the agent tells them once a session runs" } },
    notifications,
    "nothing to choose"
  )

  assert(client():request_sync("test/session", { config = options() }, 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_hint() == "ask OpenCode · Sonnet · Medium · s send · ↑ history · q close"
  end, "model and effort in the hint")

  selects.config = 3
  vim.cmd("DevModel")
  eq(
    { "dev model> ", { "  Haiku", "● Sonnet — Balanced", "  Opus" } },
    selects.shown,
    "choices, the current one marked"
  )
  wait(function()
    return #received("dev/setConfig") == 1
  end, "dev/setConfig")
  -- With the agent the user chose, for a session that has none yet.
  eq(
    { root = root, id = "model", value = "opus", agent = "opencode" },
    received("dev/setConfig")[1].params,
    "set the model"
  )
  wait(function()
    return input_hint() == "ask OpenCode · Opus · Medium · s send · ↑ history · q close"
  end, "new model in the hint")

  notifications = {}
  selects.config = 1
  vim.cmd("DevModel")
  wait(function()
    return #notifications > 0
  end, "refused")
  eq(
    { msg = "dev: haiku is not available on this plan", level = vim.log.levels.ERROR },
    notifications[1],
    "the agent's message"
  )
  eq("ask OpenCode · Opus · Medium · s send · ↑ history · q close", input_hint(), "model kept")

  selects.config = 1
  vim.cmd("DevEffort")
  eq({ "dev effort> ", { "  Low", "● Medium" } }, selects.shown, "found by category")
  wait(function()
    return #received("dev/setConfig") == 3
  end, "dev/setConfig effort")
  eq(
    { root = root, id = "thinking", value = "low", agent = "opencode" },
    received("dev/setConfig")[3].params,
    "set the effort"
  )

  push(
    { kind = "config", options = { { id = "model", value = "gone", options = { { value = "gone", name = "Gone" } } } } },
    true
  )
  wait(function()
    return input_hint() == "ask OpenCode · Gone · s send · ↑ history · q close"
  end, "live config update")
  selects.config = 1
  vim.cmd("DevModel")
  vim.wait(50)
  eq(3, #received("dev/setConfig"), "the current choice is not set again")
  selects.config = nil

  local here = {
    root = root,
    state = "working",
    turns = 3,
    queued = 0,
    model = "Gone",
    subagents = {
      { id = "ag-1", name = "Look around", tools = 1, model = "Haiku" },
      { id = "ag-2", name = "Same", model = "Gone" },
    },
  }
  activity.apply(root, { kind = "turn_started", mode = "raw", note = "agents" }, false)
  activity.apply(
    root,
    { kind = "tool_call", id = "ag-1", tool_name = "Agent", title = "Look around", status = "in_progress" },
    false
  )
  assert(client():request_sync("test/roots", { roots = { here } }, 2000))
  wait(function()
    return input_bar():find("2 agents running", 1, true) ~= nil
  end, "subagents in the bar")
  wait(has_line("● agent  Look around (Haiku)  in_progress"), "subagent model on its line")
  here.subagents[1] = { id = "ag-1", name = "brave-otter", task = "Look around", tools = 1, model = "Haiku" }
  assert(client():request_sync("test/roots", { roots = { here } }, 2000))
  wait(has_line("● agent  brave-otter · Look around (Haiku)  in_progress"), "subagent name and task on its line")
  activity.apply(root, { kind = "turn_ended", stop_reason = "end_turn" }, false)
  assert(
    client():request_sync("test/roots", { roots = { { root = root, state = "idle", turns = 4, queued = 0 } } }, 2000)
  )
  assert(client():request_sync("test/session", vim.empty_dict(), 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_hint() == "ask OpenCode · s send · ↑ history · q close"
  end, "config gone with the session")
end)

test("the mode and approvals pickers, the mode in the hint", function()
  local mode = {
    id = "mode",
    name = "Mode",
    category = "mode",
    value = "default",
    options = {
      { value = "default", name = "Manual" },
      { value = "acceptEdits", name = "Accept edits" },
      { value = "plan", name = "Plan" },
    },
  }
  local approvals = {
    id = "approvals",
    name = "Approvals",
    category = "approvals",
    value = "ask",
    options = { { value = "ask", name = "Ask" }, { value = "all", name = "Accept all" } },
  }
  assert(client():request_sync("test/session", { config = { mode } }, 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_hint() == "ask OpenCode · Manual · s send · ↑ history · q close"
  end, "mode in the hint")
  notifications = {}
  vim.cmd("DevApprovals")
  eq({
    {
      msg = "dev: no approvals switch here: the daemon has one only for agents without a permission mode of their own (:DevMode)",
    },
  }, notifications, "no approvals switch")

  selects.config = 3
  vim.api.nvim_feedkeys(vim.keycode("\\aM"), "x", false)
  eq({ "dev mode> ", { "● Manual", "  Accept edits", "  Plan" } }, selects.shown, "modes")
  wait(function()
    return #vim.tbl_filter(function(m)
      return m.params.id == "mode"
    end, received("dev/setConfig")) == 1
  end, "dev/setConfig mode")
  wait(function()
    return input_hint() == "ask OpenCode · Plan · s send · ↑ history · q close"
  end, "new mode in the hint")

  assert(client():request_sync("test/session", { config = { approvals } }, 2000))
  dev_client.subscribe(root)
  wait(function()
    return input_hint() == "ask OpenCode · s send · ↑ history · q close"
  end, "no mode")
  notifications = {}
  vim.cmd("DevMode")
  eq(
    { { msg = "dev: no mode to choose from yet: the agent tells them once a session runs" } },
    notifications,
    "the approvals option is no mode"
  )
  selects.config = 2
  vim.cmd("DevApprovals")
  eq({ "dev approvals> ", { "● Ask", "  Accept all" } }, selects.shown, "approvals")
  wait(function()
    local sent = received("dev/setConfig")
    return sent[#sent].params.id == "approvals"
  end, "dev/setConfig approvals")
  local sent = received("dev/setConfig")
  eq({ root = root, id = "approvals", value = "all", agent = "opencode" }, sent[#sent].params, "accept all")
  selects.config = nil
  assert(client():request_sync("test/session", vim.empty_dict(), 2000))
  dev_client.subscribe(root)
end)

test("@ in the input completes files, then symbols from the language servers", function()
  vim.fn.system({ "git", "init", "-q", root })
  local mention = require("dev.mention")
  -- A language server of the project that knows one symbol.
  local asked
  local symbols = vim.lsp.start({
    name = "fake-symbols",
    root_dir = root,
    cmd = function()
      return {
        request = function(method, params, callback)
          if method == "initialize" then
            callback(nil, { capabilities = { workspaceSymbolProvider = true } })
          elseif method == "workspace/symbol" then
            asked = params.query
            callback(nil, {
              {
                name = "main_loop",
                containerName = "app",
                kind = 12,
                location = {
                  uri = vim.uri_from_fname(main),
                  range = { start = { line = 1, character = 0 }, ["end"] = { line = 1, character = 4 } },
                },
              },
            })
          else
            callback(nil, nil)
          end
          return true, 1
        end,
        notify = function()
          return true
        end,
        is_closing = function()
          return false
        end,
        terminate = function() end,
      }
    end,
  }, { bufnr = main_buf })
  wait(function()
    local c = vim.lsp.get_client_by_id(symbols)
    return c and c.initialized
  end, "symbol server")

  local buf = input.buf(root)
  local provider = vim.lsp.get_clients({ bufnr = buf, name = "dev-mention" })[1]
  ok(provider ~= nil, "mention provider attached to the input")
  local triggers = provider.server_capabilities.completionProvider.triggerCharacters
  eq({ "@", "/", ".", "-", ":" }, triggers, "triggered by @, / and the punctuation of paths and command names")
  -- Requests in flight together are told apart.
  local position = { textDocument = { uri = vim.uri_from_bufnr(buf) }, position = { line = 0, character = 0 } }
  local _, first = provider:request("textDocument/completion", position, function() end, buf)
  local _, second = provider:request("textDocument/completion", position, function() end, buf)
  ok(first ~= second, "one id per request")
  --- The completion items for the cursor at the end of `text`, followed by `after`, as
  --- `{ label, inserted line }`.
  local function complete(text, after)
    after = after or ""
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, { text .. after })
    local res = assert(provider:request_sync("textDocument/completion", {
      textDocument = { uri = vim.uri_from_bufnr(buf) },
      position = { line = 0, character = #text },
    }, 2000, buf))
    return vim.tbl_map(function(item)
      local range = item.textEdit.range
      eq("@" .. text:match("@([^@]*)$"), item.filterText, "filter text is what was typed")
      return {
        item.label,
        text:sub(1, range.start.character) .. item.textEdit.newText .. (text .. after):sub(range["end"].character + 1),
      }
    end, res.result.items),
      res.result.isIncomplete
  end
  local items, incomplete = complete("see @")
  ok(incomplete, "asked again on every keystroke")
  ok(
    vim.iter(items):any(function(i)
      return vim.deep_equal(i, { "src/main.lua", "see @src/main.lua " })
    end),
    "files after a bare @: " .. vim.inspect(items)
  )
  eq(nil, asked, "no symbol query for a bare @")
  items = complete("see @main")
  eq("main", asked, "language servers asked for what was typed")
  eq({ "src/main.lua", "see @src/main.lua " }, items[1], "files first, with a space after")
  eq({ "app::main_loop", "see @app::main_loop (src/main.lua:2) " }, items[#items], "then symbols, with their place")
  eq({ "src/main.lua", "see @src/main.lua " }, (complete("see @src/ma"))[1], "a path with its punctuation")
  eq({ "src/main.lua", "see @src/main.lua and" }, (complete("see @src/ma", "and"))[1], "a space before the next word")
  eq({ "src/main.lua", "see @src/main.lua and" }, (complete("see @src/ma", " and"))[1], "none before a space")
  items = complete("see @main", "\tx")
  eq({ "app::main_loop", "see @app::main_loop (src/main.lua:2)\tx" }, items[#items], "none before a tab")
  eq({}, (complete("mail me@x")), "nothing for an @ inside a word")
  eq({}, (complete("no mention here")), "nothing without an @")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  vim.lsp.get_client_by_id(symbols):stop()
  eq(50, mention.MAX_ITEMS, "item limit")
end)

test("/ at the start of the prompt completes the agent's slash commands", function()
  local buf = input.buf(root)
  local provider = vim.lsp.get_clients({ bufnr = buf, name = "dev-mention" })[1]
  --- `{ label, detail, description, inserted text }` of the items for `text` with the cursor
  --- at the end of line `row` (0-based, default 0).
  local function complete(text, row)
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, vim.split(text, "\n"))
    row = row or 0
    local line = vim.api.nvim_buf_get_lines(buf, row, row + 1, false)[1]
    local res = assert(provider:request_sync("textDocument/completion", {
      textDocument = { uri = vim.uri_from_bufnr(buf) },
      position = { line = row, character = #line },
    }, 2000, buf))
    return vim.tbl_map(function(item)
      local d = item.labelDetails or {}
      local range = item.textEdit.range
      return {
        item.label,
        d.detail,
        d.description,
        line:sub(1, range.start.character) .. item.textEdit.newText .. line:sub(range["end"].character + 1),
        item.filterText,
      }
    end, res.result.items)
  end
  eq({}, complete("/"), "no command before the agent lists them")
  local long =
    "Review the current diff, or a PR number/branch/path target, for correctness bugs at the effort level given"
  local commands = {
    {
      name = "compact",
      description = "Clear the conversation history but keep a summary",
      hint = "<optional instructions>",
    },
    { name = "context", description = "Show the context usage" },
    { name = "frontend-design:frontend-design", description = "Distinctive UI" },
    { name = "code-review", description = long, hint = "[low|medium|high|xhigh|max|ultra] [--fix] [--comment] target" },
  }
  push({ kind = "commands", commands = commands }, true)
  wait(function()
    return #complete("/") == 4
  end, "commands")
  local items = complete("/")
  eq({
    "/compact",
    " <optional instructions>",
    "Clear the conversation history but keep a summary",
    "/compact ",
    "/",
  }, items[1], "with its hint, inserted with a space for the arguments")
  eq({ "/context", nil, "Show the context usage", "/context", "/" }, items[2], "no space without arguments")
  eq(" [low|medium|high|xhigh|…", items[4][2], "long hint cut")
  ok(vim.api.nvim_strwidth(items[4][3]) <= 50 and vim.endswith(items[4][3], "…"), "long description cut")
  local res = provider:request_sync("textDocument/completion", {
    textDocument = { uri = vim.uri_from_bufnr(buf) },
    position = { line = 0, character = 1 },
  }, 2000, buf)
  eq(
    "`/code-review [low|medium|high|xhigh|max|ultra] [--fix] [--comment] target`\n\n" .. long,
    res.result.items[4].documentation.value,
    "whole in the documentation"
  )
  eq(
    { "/compact", "/context", "/code-review" },
    vim.tbl_map(function(i)
      return i[1]
    end, complete("/co")),
    "narrowed as you type"
  )
  eq("/co", complete("/co")[1][5], "filter text is what was typed")
  eq({
    {
      "/frontend-design:frontend-design",
      nil,
      "Distinctive UI",
      "/frontend-design:frontend-design",
      "/frontend-design:f",
    },
  }, complete("/frontend-design:f"), "a name with : and -")
  eq({}, complete("/compact now"), "nothing once the name is typed")
  eq({}, complete("ask /co"), "nothing after the start")
  eq({}, complete(" /co"), "nothing after a space")
  eq({}, complete("first\n/co", 1), "nothing on a later line")
  ok(#complete("@src/") > 0, "a / in a mention still completes paths")
  ok(#complete("/x @src/") > 0, "and after a command")
  assert(client():request_sync("test/session", { commands = { commands[2] } }, 2000))
  dev_client.subscribe(root)
  wait(function()
    return #complete("/") == 1
  end, "commands from the subscribed session")
  assert(client():request_sync("test/session", vim.empty_dict(), 2000))
  dev_client.subscribe(root)
  wait(function()
    return #complete("/") == 0
  end, "none in a session without them")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
end)

test("the @ menu is blink.cmp's when it is installed, else Neovim's own", function()
  --- The input buffer of a new root, after its first insert.
  local function inserted(r)
    vim.fn.mkdir(r, "p")
    local buf = input.buf(r)
    vim.api.nvim_exec_autocmds("InsertEnter", { buffer = buf })
    return buf
  end
  local native = inserted(base .. "/native-menu")
  eq(false, vim.b[native].completion, "blink.cmp told to stay away")
  eq("menu,menuone,noselect", vim.bo[native].completeopt, "nothing inserted before a pick")
  ok(#vim.api.nvim_get_autocmds({ group = "nvim.lsp.completion_" .. native }) > 0, "Neovim's menu")

  local blink = { sources = { per_filetype = {} } }
  package.loaded["blink.cmp.config"] = blink
  local buf = inserted(base .. "/blink-menu")
  package.loaded["blink.cmp.config"] = nil
  eq({ "lsp" }, blink.sources.per_filetype["dev-input"], "blink.cmp limited to the language servers there")
  eq("markdown.dev-input", vim.bo[buf].filetype, "which the filetype selects")
  eq(nil, vim.b[buf].completion, "blink.cmp on")
  ok(not pcall(vim.api.nvim_get_autocmds, { group = "nvim.lsp.completion_" .. buf }), "no second menu")
  for _, b in ipairs({ native, buf }) do
    vim.api.nvim_buf_delete(b, { force = true })
  end
end)

test("a prompt that fails to send goes back to the empty input", function()
  notifications = {}
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "nothing" })
  vim.api.nvim_feedkeys("s", "x", false)
  eq({ "" }, input_lines(), "cleared on send")
  wait(function()
    return input_lines()[1] == "nothing"
  end, "prompt restored")
  eq(nil, pending(), "no longer pending")
  eq({ msg = "dev: nothing to send", level = vim.log.levels.ERROR }, notifications[1], "error shown")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
end)

test("a long tool call description is cut until the cursor is on it", function()
  local r = base .. "/tools"
  local title = ("x"):rep(70) .. " tail"
  local cut = "● execute  " .. ("x"):rep(59) .. "…  in_progress"
  activity.apply(r, { kind = "turn_started", mode = "raw", note = "go" }, false)
  activity.apply(
    r,
    { kind = "tool_call", id = "a", tool_kind = "execute", title = title, status = "in_progress" },
    false
  )
  activity.apply(
    r,
    { kind = "tool_call", id = "b", tool_kind = "execute", title = "short", status = "in_progress" },
    false
  )
  local buf = activity.buf(r)
  local function line()
    return vim.api.nvim_buf_get_lines(buf, 2, 3, false)[1]
  end
  eq(cut, line(), "cut")
  panel.open(r)
  local win = vim.fn.win_findbuf(buf)[1]
  local back = vim.api.nvim_get_current_win()
  vim.api.nvim_set_current_win(win)
  vim.api.nvim_win_set_cursor(win, { 3, 4 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buffer = buf })
  eq("● execute  " .. title .. "  in_progress", line(), "full with the cursor on it")
  eq({ 3, 4 }, vim.api.nvim_win_get_cursor(win), "cursor kept")
  activity.apply(r, { kind = "tool_call_update", id = "a", status = "completed" }, false)
  eq("✓ execute  " .. title, line(), "still full after an update")
  vim.api.nvim_win_set_cursor(win, { 4, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buffer = buf })
  local cols = vim.fn.getwininfo(win)[1].width - vim.fn.getwininfo(win)[1].textoff
  eq("✓ execute  " .. ("x"):rep(cols - 12) .. "…", line(), "cut again when the cursor leaves, to the window")
  ok(not vim.bo[buf].modifiable, "buffer left unmodifiable")
  vim.api.nvim_set_current_win(back)
  panel.close()
  panel.open(root)
end)

test("[[ and ]] jump between prompts in the conversation", function()
  local win = conv_win()
  vim.api.nvim_set_current_win(win)
  local prompts = {}
  for i, l in ipairs(lines()) do
    if vim.startswith(l, "❯ ") then
      prompts[#prompts + 1] = i
    end
  end
  ok(#prompts >= 3, "several prompts")
  vim.api.nvim_win_set_cursor(win, { #lines(), 0 })
  vim.api.nvim_feedkeys("[[", "x", false)
  eq(prompts[#prompts], vim.api.nvim_win_get_cursor(win)[1], "last prompt")
  vim.api.nvim_feedkeys("2[[", "x", false)
  eq(prompts[#prompts - 2], vim.api.nvim_win_get_cursor(win)[1], "two prompts up")
  vim.api.nvim_feedkeys("]]", "x", false)
  eq(prompts[#prompts - 1], vim.api.nvim_win_get_cursor(win)[1], "one prompt down")
  vim.api.nvim_set_current_win(vim.fn.bufwinid(main_buf))
end)

test("the input grows and shrinks with its content", function()
  local win = panel.input_win()
  local buf = input.buf(root)
  local function set(n)
    local l = {}
    for i = 1, n do
      l[i] = "line " .. i
    end
    vim.api.nvim_buf_set_lines(buf, 0, -1, false, l)
    vim.api.nvim_exec_autocmds("TextChanged", { buf = buf })
    return vim.fn.winheight(win)
  end
  -- The test screen has 24 lines: make room for the input's maximum height.
  vim.api.nvim_win_set_height(conv_win(), 5)
  local conv_height = vim.api.nvim_win_get_height(conv_win())
  eq(7, set(6), "grows, with the empty line kept above the text")
  eq(10, set(20), "capped")
  eq(3, set(1), "shrinks back")
  eq(3, set(0), "minimum")
  eq(conv_height, vim.api.nvim_win_get_height(conv_win()), "conversation height kept")
  local function pad_row()
    local ns = vim.api.nvim_get_namespaces()["dev.input.pad"]
    return vim.api.nvim_buf_get_extmarks(buf, ns, 0, -1, {})[1][2]
  end
  set(3)
  eq(0, pad_row(), "the empty line stays above the first line when the text is replaced")
  vim.api.nvim_buf_set_text(buf, 0, 0, 0, 0, { "typed", "" })
  eq(0, pad_row(), "and when a line is typed at the start")
  eq(1, vim.api.nvim_win_call(win, vim.fn.winsaveview).topfill, "and it is shown")
  set(0)
end)

test("closing any panel window closes the others", function()
  local main_win = vim.fn.bufwinid(main_buf)
  local function closed()
    return not panel.is_open() and #vim.api.nvim_tabpage_list_wins(0) == 1
  end
  local closers = {
    function()
      vim.api.nvim_win_close(conv_win(), false)
    end,
    function()
      vim.api.nvim_set_current_win(panel.input_win())
      vim.cmd.quit()
    end,
    function()
      vim.api.nvim_set_current_win(conv_win())
      vim.api.nvim_feedkeys(vim.keycode("<C-w>c"), "x", false)
    end,
    function()
      vim.api.nvim_set_current_win(conv_win())
      vim.api.nvim_feedkeys("q", "x", false)
    end,
    function()
      vim.api.nvim_set_current_win(panel.input_win())
      vim.api.nvim_feedkeys("q", "x", false)
    end,
  }
  for i, close in ipairs(closers) do
    vim.api.nvim_set_current_win(main_win)
    panel.open(root)
    ok(panel.is_open(root), "open " .. i)
    close()
    wait(closed, "panel closed by closer " .. i)
    eq(main_win, vim.api.nvim_get_current_win(), "back in the file " .. i)
  end
end)

test("a panel window keeps its buffer", function()
  panel.open(root)
  local main_win = vim.fn.bufwinid(main_buf)
  for _, from in ipairs({ conv_win, panel.input_win }) do
    vim.api.nvim_set_current_win(from())
    local done, err = pcall(vim.cmd.edit, vim.fn.fnameescape(base .. "/other.lua"))
    ok(not done and err:find("E1513"), "refused: " .. tostring(err))
    ok(panel.is_open(root), "panel still open")
    eq(activity.buf(root), vim.api.nvim_win_get_buf(conv_win()), "conversation in its window")
    eq(input.buf(root), vim.api.nvim_win_get_buf(panel.input_win()), "input in its window")
    eq(main_buf, vim.api.nvim_win_get_buf(main_win), "the editor window as it was")
    eq(4, #vim.api.nvim_tabpage_list_wins(0), "no extra window")
  end
  vim.api.nvim_set_current_win(main_win)
  panel.close()
end)

test("panel buffers stay out of editor windows and their jump lists", function()
  local main_win = vim.fn.bufwinid(main_buf)
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("normal! m'")
  panel.open(root)
  local conv, conv_buf = conv_win(), activity.buf(root)
  for _, w in ipairs({ conv, panel.input_win() }) do
    eq({}, vim.fn.getjumplist(w)[1], "no jump list from the editor window")
    ok(vim.wo[w].winfixbuf, "winfixbuf")
  end
  ok(not vim.bo[conv_buf].buflisted and not vim.bo[input.buf(root)].buflisted, "unlisted")

  -- A window split off a panel window starts with an empty jump list.
  vim.api.nvim_set_current_win(conv)
  vim.cmd("normal! m'")
  local new = panel.new_editor_win()
  eq({}, vim.fn.getjumplist(new)[1], "none of the conversation's jumps")
  vim.api.nvim_win_close(new, true)

  -- What still brings one into an editor window is put back.
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("buffer " .. conv_buf)
  wait(function()
    return vim.api.nvim_win_get_buf(main_win) == main_buf
  end, "the editor window back on its file")
  eq(conv, vim.api.nvim_get_current_win(), "in the conversation window")
  ok(not vim.bo[conv_buf].buflisted, "still unlisted")
  vim.api.nvim_set_current_win(conv)
  vim.cmd("split")
  wait(function()
    return #vim.api.nvim_tabpage_list_wins(0) == 4
  end, "the split closed")
  eq(conv, vim.api.nvim_get_current_win(), "back in the conversation window")

  -- <C-o> goes back to the editor window without closing the panel.
  for _, w in ipairs({ conv, panel.input_win() }) do
    vim.api.nvim_set_current_win(main_win)
    vim.api.nvim_set_current_win(w)
    vim.api.nvim_feedkeys(vim.keycode("<C-o>"), "x", false)
    eq(main_win, vim.api.nvim_get_current_win(), "<C-o> back to the editor window")
  end
  ok(panel.is_open(root), "the panel stays")
  panel.close()
  vim.api.nvim_set_current_win(main_win)
end)

test("wiping or deleting a panel buffer closes the panel, the next open rebuilds it", function()
  local main_win = vim.fn.bufwinid(main_buf)
  vim.api.nvim_set_current_win(main_win)
  local errmsg = vim.v.errmsg
  local function errors()
    return vim.tbl_filter(function(n)
      return n.level == vim.log.levels.ERROR
    end, notifications)
  end
  notifications = {}
  panel.open(root)
  local before = lines()
  ok(#before > 1, "a conversation")
  local subscribes = #received("dev/subscribe")
  for i, cmd in ipairs({ "bwipeout!", "bdelete!" }) do
    local buf = activity.buf(root)
    if i == 2 then
      -- Mid-stream: text waits for its frame.
      push({ kind = "message", text = "streamed" }, true)
      wait(function()
        return activity.follow(root) ~= nil and dev_client.states[root].streamed > 0
      end, "streaming")
    end
    vim.cmd(cmd .. " " .. buf)
    wait(function()
      return not panel.is_open()
    end, "panel closed after " .. cmd)
    vim.wait(activity.FRAME * 3)
    eq(main_win, vim.api.nvim_get_current_win(), "in the editor window")
    panel.open(root)
    wait(function()
      return #received("dev/subscribe") > subscribes
    end, "replayed")
    subscribes = #received("dev/subscribe")
    ok(activity.buf(root) ~= buf, "a new buffer")
    wait(function()
      return vim.deep_equal(vim.list_slice(lines(), 1, #before), before)
    end, "the conversation back after " .. cmd)
    panel.close()
  end

  local ibuf = input.buf(root)
  vim.api.nvim_buf_set_lines(ibuf, 0, -1, false, { "typed", "before" })
  panel.open(root)
  vim.cmd("bwipeout! " .. ibuf)
  wait(function()
    return not panel.is_open()
  end, "panel closed with its input")
  panel.open(root)
  eq({ "typed", "before" }, vim.api.nvim_buf_get_lines(input.buf(root), 0, -1, false), "the draft back")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  panel.close()
  eq({}, errors(), "no error")
  eq(errmsg, vim.v.errmsg, "no error message")
end)

test("the input draft survives closing and reopening the panel", function()
  local buf = input.buf(root)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "draft", "kept" })
  vim.cmd("DevActivity")
  ok(panel.is_open(root), "opened")
  vim.cmd("DevActivity")
  ok(not panel.is_open(root), "closed")
  eq(0, #vim.fn.win_findbuf(buf), "input window closed")
  vim.cmd("DevActivity")
  eq(buf, vim.api.nvim_win_get_buf(panel.input_win()), "same buffer")
  eq({ "draft", "kept" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "draft")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  vim.bo[buf].modified = false
end)

test("request errors are notified", function()
  notifications = {}
  dev.send("nothing")
  wait(function()
    return #notifications > 0
  end, "notification")
  eq({ msg = "dev: nothing to send", level = vim.log.levels.ERROR }, notifications[1], "notification")
end)

test("reset drops the session, and its options with it, and clears the conversation", function()
  local st = dev_client.states[root]
  st.config = { { id = "mode", name = "Mode", value = "plan", options = { { value = "plan", name = "Plan" } } } }
  st.usage = { used = 1, size = 4 }
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "a draft" })
  vim.cmd("DevReset")
  wait(function()
    return dev.status() == ""
  end, "status cleared")
  eq({}, { st.config, st.usage, st.commands }, "nothing of the old session to pick from")
  eq({ "· a new conversation starts with OpenCode" }, lines(), "the conversation cleared")
  eq({ "a draft" }, input_lines(), "the draft kept")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
end)

test(":DevAgent switches the conversation to another agent, once the handover is confirmed", function()
  local st = dev_client.states[root]
  local session, config = st.session, st.config
  local function setup(answer)
    st.session = { agent = "claude", state = "idle", turns = 2 }
    st.agent = "claude"
    st.config = {
      { id = "model", category = "model", value = "o", options = { { value = "o", name = "Opus" } } },
    }
    assert(client():request_sync("test/switch", vim.tbl_extend("force", { from = "claude" }, answer), 2000))
    selects.agent_pick, selects.agent_shown, selects.confirm_shown = 2, nil, nil
  end
  local function switches()
    return vim.tbl_filter(function(m)
      return not m.params.dry_run
    end, received("dev/switch"))
  end
  local function asked(answer, choice)
    setup(answer)
    selects.confirm = choice
    vim.cmd("DevAgent")
    wait(function()
      return selects.confirm_shown ~= nil
    end, "the question")
    return selects.confirm_shown[1]
  end
  local real = #switches()
  local cases = {
    {
      { how = "as_is", tokens = 12345, chars = 49000, cut = false },
      "switching hands over ~12k tokens of the conversation to OpenCode with your next prompt",
    },
    {
      { how = "cut", tokens = 90000, chars = 360000, cut = true },
      "switching hands over ~90k tokens of the conversation to OpenCode with your next prompt, earlier parts left out",
    },
    {
      { how = "summary_stored", tokens = 2100, chars = 8400, cut = false },
      "switching hands over ~2.1k tokens of the conversation to OpenCode with your next prompt, from its stored summary",
    },
    {
      { how = "summary_by_compaction", tokens = 30000, chars = 0, cut = false, context = 48000 },
      "Claude Code will first summarise its ~48k tokens for OpenCode when you send your next prompt",
    },
  }
  for _, c in ipairs(cases) do
    eq("dev: switch to OpenCode? " .. c[2], asked({ handover = c[1] }, "no"), c[1].how)
  end
  eq(true, received("dev/switch")[1].params.dry_run, "asked with a dry run first")
  vim.wait(50)
  eq(real, #switches(), "no: not switched")
  eq("claude", st.session.agent, "no: the conversation stays with its agent")

  -- Yes: switched; the options, commands and usage were the previous agent's.
  panel.open(root)
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  input.hint(root)
  st.usage = { used = 10, size = 100 }
  asked({ handover = cases[1][1] }, "yes")
  wait(function()
    return #switches() == real + 1 and st.session.agent == "opencode"
  end, "the switch")
  eq({ root = root, agent = "opencode" }, switches()[real + 1].params, "switched for real")
  wait(has_line("· switched from claude to opencode"), "the note in the transcript")
  eq(nil, st.config, "no options until the new agent tells its own")
  eq(nil, st.usage, "nor usage")
  eq("ask OpenCode · s send · ↑ history · q close", input_hint(), "the hint at once, without the old model")
  notifications = {}
  dev.model()
  eq("dev: no model to choose from yet: the agent tells them once a session runs", notifications[1].msg, "no old model")

  -- Nothing to hand over: no question.
  setup({ handover = vim.NIL })
  st.session.agent = "claude"
  vim.cmd("DevAgent")
  wait(function()
    return #switches() == real + 2
  end, "switched at once")
  eq(nil, selects.confirm_shown, "not asked")

  -- Refused while the agent works: said as the daemon says it.
  setup({ error = "a turn is running here: switch once it is done, or cancel it first" })
  notifications = {}
  vim.cmd("DevAgent")
  wait(function()
    return #notifications > 0
  end, "the refusal")
  ok(
    notifications[1].msg:find("a turn is running here: switch once it is done, or cancel it first", 1, true),
    notifications[1].msg
  )
  eq("claude", st.session.agent, "not switched")

  -- A send goes to the agent of the conversation, whatever was chosen for other roots.
  local function push_switch(to)
    local u = { kind = "note", text = "switched", switch = { from = st.session.agent, to = to } }
    assert(client():request_sync("test/update", { root = root, update = u }, 2000))
  end
  push_switch("claude")
  wait(function()
    return st.session.agent == "claude"
  end, "a switch made elsewhere")
  local sends = #received("dev/send")
  dev.ask("to the agent of the conversation")
  wait(function()
    return #received("dev/send") == sends + 1
  end, "the send")
  eq("claude", received("dev/send")[sends + 1].params.agent, "the conversation's agent")
  wait(function()
    return not st.session or st.session.state == "idle"
  end, "the turn done")

  push_switch("opencode")
  wait(function()
    return st.session.agent == "opencode"
  end, "back")
  st.session, st.config, st.usage = session, config, nil
  assert(client():request_sync("test/switch", {}, 2000))
  selects.confirm, selects.confirm_shown, selects.agent_pick, selects.agent_shown = nil, nil, nil, nil
end)

test("<leader>aA switches the agent: the current one marked, models where known, the bar at once", function()
  local file = vim.fn.stdpath("state") .. "/dev/agent"
  local st = dev_client.states[root]
  panel.open(root)
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  input.hint(root)
  local session, config, roots = st.session, st.config, dev_client.roots
  st.session, st.agent = nil, "opencode"
  st.config = {
    { id = "model", category = "model", value = "s", options = { { value = "s", name = "Sonnet" } } },
  }
  dev_client.roots = { { root = "/elsewhere", agent = "claude", model = "Opus 5.5", state = "idle" } }
  selects.agent_pick, selects.agent_shown = 1, nil
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_feedkeys(vim.keycode("\\aA"), "x", false)
  wait(function()
    return selects.agent_shown ~= nil
  end, "the picker")
  eq({ "  Claude Code — Opus 5.5", "● OpenCode — Sonnet" }, selects.agent_shown, "current marked, models")
  eq({ "claude" }, vim.fn.readfile(file), "the choice saved")
  wait(function()
    return input.agent_name(root) == "Claude Code"
  end, "the switch")
  ok(input_hint():find("^ask Claude Code"), "the hint at once: " .. tostring(input_hint()))
  ok(input_bar():find("Claude Code", 1, true), "the bar at once: " .. input_bar())
  selects.agent_pick, selects.agent_shown = 2, nil
  vim.cmd("DevAgent")
  wait(function()
    return input.agent_name(root) == "OpenCode"
  end, "back to OpenCode")
  eq({ "opencode" }, vim.fn.readfile(file), "saved")
  st.session, st.config, dev_client.roots, st.agent = session, config, roots, nil
  selects.agent_pick, selects.agent_shown = nil, nil
  vim.cmd("wincmd p")
end)

test("toggle closes and reopens the panel", function()
  vim.cmd("DevActivity")
  ok(not panel.is_open(root), "closed")
  vim.cmd("DevActivity")
  ok(panel.is_open(root), "opened")
end)

test("status pane renders the command's coloured output under the input", function()
  local sl = require("dev.statusline")
  local runs = base .. "/statusline-runs"
  sl.opts = {
    command = ([[cat; echo >> %s; printf '\n\033[38;2;255;0;0mred\033[0m plain']]):format(runs),
    interval = 1,
    context = function(r)
      return { cwd = r }
    end,
  }
  vim.cmd("DevActivity")
  vim.cmd("DevActivity")
  local pane
  wait(function()
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, -1, false)[2] == "red plain" then
        pane = w
        return true
      end
    end
  end, "status pane output")
  local buf = vim.api.nvim_win_get_buf(pane)
  eq(root, vim.json.decode(vim.api.nvim_buf_get_lines(buf, 0, 1, false)[1]).cwd, "context on stdin")
  local marks = vim.api.nvim_buf_get_extmarks(buf, -1, { 1, 0 }, { 1, -1 }, { details = true })
  eq(1, #marks, "one coloured span")
  eq({ 0, 3 }, { marks[1][3], marks[1][4].end_col }, "span covers `red`")
  eq(0xff0000, vim.api.nvim_get_hl(0, { name = marks[1][4].hl_group }).fg, "span colour")
  eq(2, vim.api.nvim_win_get_height(pane), "pane height follows the output")
  -- An idle agent's too: the command may animate at any time.
  vim.wait(2500)
  ok(#vim.fn.readfile(runs) >= 3, "run again at its interval while the agent is idle")
  local inp = panel.input_win()
  eq(screen_row(inp) + vim.api.nvim_win_get_height(inp) + 1, screen_row(pane), "pane under the input")
  eq(vim.o.lines - vim.o.cmdheight, screen_row(pane) + vim.api.nvim_win_get_height(pane), "pane at the bottom")
  ok(vim.wo[pane].winfixheight, "pane winfixheight")
  vim.cmd("DevActivity")
  wait(function()
    return not vim.api.nvim_win_is_valid(pane)
  end, "pane closes with the panel")
  vim.cmd("DevActivity")
  wait(function()
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, -1, false)[2] == "red plain" then
        pane = w
        return true
      end
    end
  end, "status pane reopened")
  vim.api.nvim_win_close(pane, false)
  wait(function()
    return not panel.is_open()
  end, "closing the pane closes the panel")
  sl.opts.command = nil
  vim.cmd("DevActivity")
end)

test("the status command is told the session shown: its harness, model, session, workspace", function()
  local st = dev_client.state(root)
  local config = st.config
  st.config = {
    {
      id = "model",
      name = "Model",
      category = "model",
      value = "opus-id",
      options = { { value = "sonnet-id", name = "Sonnet" }, { value = "opus-id", name = "Opus 4" } },
    },
    { id = "effort", name = "Effort", value = "high", options = { { value = "high", name = "High" } } },
  }
  local c = dev.status_context(root)
  st.config = config
  eq({ id = "opus-id", display_name = "Opus 4" }, c.model, "the model as Claude Code tells it")
  eq("Status", c.hook_event_name, "Claude Code's shape")
  eq(root, c.workspace.project_dir, "the workspace's home")
  eq("opencode", c.dev.agent.id, "the harness")
  eq("main", c.dev.session.name, "the session")
  eq(root, c.dev.workspace.home, "dev's workspace")
  eq("High", c.dev.effort, "the effort")
  ok(c.dev.state, "the state")
end)

test("the status command is set per harness, the default Claude Code's statusLine", function()
  local dir = base .. "/claude-config"
  vim.fn.mkdir(dir, "p")
  vim.fn.writefile(
    { vim.json.encode({ statusLine = { type = "command", command = "claude-line", refreshInterval = 2 } }) },
    dir .. "/settings.json"
  )
  local env = vim.env.CLAUDE_CONFIG_DIR
  vim.env.CLAUDE_CONFIG_DIR = dir
  local function resolved(opt)
    return { dev.status_resolver(opt)(root) }
  end
  eq({ "claude-line", 2 }, resolved(nil), "nothing set: Claude Code's for every harness")
  eq({ "mine", 2 }, resolved({ command = "mine" }), "one for every harness")
  eq({}, resolved({ opencode = false, default = { command = "other" } }), "none for this harness")
  eq({ "oc", 5 }, resolved({ opencode = { command = "oc", interval = 5 } }), "this harness's own")
  eq({ "other", 1 }, resolved({ claude = false, default = { command = "other", interval = 1 } }), "the default")
  eq({ "claude-line", 2 }, resolved({ claude = { command = "x" } }), "another's set: Claude Code's for this one")
  vim.env.CLAUDE_CONFIG_DIR = env

  -- The pane comes and goes with what the harness of the session shown wants, the panel stays.
  local sl = require("dev.statusline")
  local runs = base .. "/status-runs"
  local want = true
  sl.opts = {
    interval = 1,
    resolve = function()
      return want and ("cat >> %s; echo >> %s; echo pane"):format(runs, runs) or nil
    end,
    context = function()
      return { model = { id = want and "a" or "b" } }
    end,
  }
  panel.close()
  panel.open(root)
  local function pane()
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, 1, false)[1] == "pane" then
        return w
      end
    end
  end
  wait(pane, "the pane")
  want = false
  input.refresh()
  wait(function()
    return not pane()
  end, "the pane gone for a harness without one")
  vim.wait(50)
  ok(panel.is_open(root), "the panel stays")
  want = true
  input.refresh()
  wait(pane, "the pane back")
  eq(vim.o.lines - vim.o.cmdheight, screen_row(pane()) + vim.api.nvim_win_get_height(pane()), "at the bottom")
  local n = #vim.fn.readfile(runs)
  input.refresh()
  vim.wait(200)
  eq(n, #vim.fn.readfile(runs), "not run again while what it is told is the same")
  sl.opts = { interval = 1, context = sl.opts.context }
  input.refresh()
  wait(function()
    return not pane()
  end, "no pane without a command")
  ok(panel.is_open(root), "the panel stays")
end)

test("restart stops the daemon and resubscribes with a new client, the hint keeping the settings", function()
  local model = {
    id = "model",
    name = "Model",
    category = "model",
    value = "sonnet",
    options = { { value = "sonnet", name = "Sonnet" } },
  }
  push({ kind = "config", options = { model } }, true)
  wait(function()
    return input_hint() == "ask OpenCode · Sonnet · s send · ↑ history · q close"
  end, "the model in the hint")
  local old = client().id
  vim.cmd("DevRestart")
  wait(function()
    local c = client()
    return c and c.id ~= old and c.initialized and c.attached_buffers[main_buf]
  end, "new client")
  wait(function()
    return #received("dev/subscribe") == 1
  end, "resubscribe")
  eq(1, #received("dev/subscribe"), "subscribed once on the new server")
  wait(function()
    return #lines() == 1 and lines()[1] == ""
  end, "activity rebuilt from the new daemon")
  eq(nil, dev_client.states[root].config, "no options until the agent runs")
  eq("ask OpenCode · Sonnet · s send · ↑ history · q close", input_hint(), "the settings it last knew")
end)

local function messages()
  return vim.tbl_map(function(n)
    return n.msg
  end, notifications)
end

local function set_top(roots, today)
  assert(client():request_sync("test/top", { roots = roots, today = today }, 2000))
end

test(":DevTop lists what every agent does, refreshed in place while open, and only then", function()
  local top = require("dev.top")
  top.INTERVAL = 200
  local now = os.time()
  local here = {
    root = root,
    agent = "opencode",
    model = "opus",
    state = "working",
    turns = 2,
    queued = 1,
    since = now - 65,
    activity = "cargo test\n  --all",
    tools = 4,
    usage = { used = 41000, size = 100000 },
    cost = { amount = 1.234, currency = "USD" },
    pid = 10,
    cpu = 12.34,
    rss = 300 * 1024 * 1024,
    subagents = {
      { id = "a1", name = "Explore the tour", tools = 2, since = now - 5, activity = "Read x.lua" },
      { id = "a2", name = "brave-otter", task = "Map the review\ncode", tools = 0, since = now - 5 },
    },
  }
  local other =
    { root = "/w/hippo", agent = "claude", state = "working", turns = 1, queued = 0, tools = 0, permission = true }
  set_top({ here, other })
  local main_win = vim.api.nvim_get_current_win()
  vim.cmd("DevTop")
  ok(top.is_open(), "open")
  local win = vim.api.nvim_get_current_win()
  ok(win ~= main_win and vim.api.nvim_win_get_config(win).relative ~= "", "focused float")
  local buf = vim.api.nvim_win_get_buf(win)
  local function shown()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  wait(function()
    return #shown() == 5
  end, "rows")
  local got = shown()
  ok(got[1]:match("^ROOT +NAME +AGENT +MODEL +STATE +TIME +TOOLS +CTX +COST +CPU +MEM +DOING$"), "header: " .. got[1])
  local col, name = got[1]:find("DOING", 1, true), got[1]:find("NAME", 1, true)
  eq("cargo test --all", got[2]:sub(col), "doing, on one line")
  eq("Read x.lua", got[3]:sub(col), "the subagent's")
  eq("Map the review code", got[4]:sub(col), "its task while it does nothing else")
  eq("waiting for permission", got[5]:sub(col), "waiting for permission")
  ok(
    got[2]:sub(name):find("^main +OpenCode +opus +working %+1 +1m0[56]s +4 +41%% +%$1%.23 +12%.3%% +300M"),
    "root row: " .. got[2]
  )
  ok(got[3]:find("^ +Explore the tour +[56]s +2 +Read x%.lua$"), "subagent row: " .. got[3])
  eq(name, got[3]:find("Explore", 1, true), "in the NAME column")
  ok(got[4]:sub(name):find("^brave%-otter +[56]s +0 +Map the review code$"), "named subagent row: " .. got[4])
  ok(got[5]:find("^/w/hippo +main +Claude Code +%- +working +%- +0 +%- +%- +%- +%-"), "other row: " .. got[5])
  local ns = vim.api.nvim_get_namespaces()["dev.top"]
  local function groups(row)
    local out = {}
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, ns, { row, 0 }, { row, -1 }, { details = true })) do
      out[#out + 1] = m[4].line_hl_group or m[4].hl_group
    end
    table.sort(out)
    return out
  end
  eq({ "DevTopHeader" }, groups(0), "header")
  eq({ "DevTopCurrent", "DevTopWorking" }, groups(1), "this root's row stands out")
  eq({ "DevTopPermission", "DevTopWorking" }, groups(4), "another root")

  vim.api.nvim_win_set_cursor(win, { 3, 0 })
  local changed = {}
  vim.api.nvim_buf_attach(buf, false, {
    on_lines = function(_, _, _, first, last_old, last_new)
      changed[#changed + 1] = { first, last_old, last_new }
    end,
  })
  here.since, here.subagents[1].since = now, now
  other.permission, other.state, other.compacting = nil, "idle", true
  set_top({ here, other })
  wait(function()
    return shown()[5]:find("compacting…", 1, true) ~= nil
  end, "refresh")
  ok(shown()[5]:find("idle", 1, true), "state: " .. shown()[5])
  ok(#changed >= 1 and vim.iter(changed):all(function(c)
    return c[3] - c[1] == 1 and c[2] == c[3]
  end), "lines replaced one by one: " .. vim.inspect(changed))
  eq({ 3, 0 }, vim.api.nvim_win_get_cursor(win), "cursor row kept")

  set_top({})
  wait(function()
    return #shown() == 1
  end, "rows gone")
  eq({ "ROOT  NAME  AGENT  MODEL  STATE  TIME  TOOLS  CTX  COST  CPU  MEM  DOING" }, shown(), "no agent")

  local function title()
    local t = vim.api.nvim_win_get_config(win).title
    return t and t[1] and t[1][1]
  end
  eq(" dev top ", title(), "no spend told")
  set_top({}, { amount = 12.345, currency = "USD", budget = 50 })
  wait(function()
    return title() == " dev top · today $12.35 of $50.00 "
  end, "the day's spend and its budget in the title")
  set_top({}, { amount = 3, currency = "EUR" })
  wait(function()
    return title() == " dev top · today 3.00 EUR "
  end, "no budget")

  local function asked()
    return #received("dev/top")
  end
  local start, n = vim.uv.now(), asked()
  vim.wait(650)
  local rate = (asked() - n) / (vim.uv.now() - start) * top.INTERVAL
  ok(rate <= 1.01, "at most one request per interval: " .. rate)
  vim.api.nvim_feedkeys("q", "x", false)
  ok(not top.is_open(), "q closes it")
  ok(not vim.api.nvim_win_is_valid(win), "window closed")
  eq(main_win, vim.api.nvim_get_current_win(), "back where it was opened from")
  vim.wait(50)
  n = asked()
  vim.wait(500)
  eq(n, asked(), "no request once closed")

  vim.cmd("DevTop")
  win = vim.api.nvim_get_current_win()
  wait(function()
    return asked() > n
  end, "asks again when reopened")
  vim.cmd("tabnew")
  vim.wait(50)
  n = asked()
  vim.wait(500)
  eq(n, asked(), "no request while its tabpage is not shown")
  vim.cmd("tabclose")
  wait(function()
    return asked() > n
  end, "asks again when shown")
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("DevTop")
  ok(not top.is_open(), "the command toggles it")
  ok(vim.fn.maparg("<leader>at", "n") ~= "", "<leader>at")
  top.INTERVAL = 1000
end)

--- `{ restarted, shutdown requests }` after `fn`, waiting `ms` for a restart.
local function restarting(fn, ms)
  local old = client().id
  fn()
  local restarted = vim.wait(ms or 1000, function()
    local c = client()
    return c ~= nil and c.id ~= old and c.initialized
  end, 10)
  return restarted
end

local busy_top = {
  {
    root = root,
    agent = "opencode",
    state = "working",
    turns = 1,
    queued = 1,
    tools = 1,
    activity = "cargo build",
    subagents = { { id = "a1", name = "Explore", tools = 1, activity = "Read y" } },
  },
}

test(":DevRestart asks while an agent is busy; restart now gives the waiting prompts back first", function()
  notifications = {}
  set_top(busy_top)
  selects.restart = "cancel"
  ok(not restarting(function()
    vim.cmd("DevRestart")
  end, 300), "cancel keeps the daemon")
  eq({ "restart now", "restart when idle", "cancel" }, selects.restart_shown, "choices")
  eq(
    { "dev: busy agents\n" .. root .. ": cargo build · 1 queued\n  ↳ Explore · Read y" },
    messages(),
    "what is busy"
  )
  eq(0, #received("dev/shutdown"), "no shutdown")

  type_and_send("hold")
  wait(working, "turn")
  type_and_send("waiting one")
  type_and_send("waiting two")
  wait(function()
    return #activity.queue(root) == 2
  end, "queued")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "typed" })
  set_top(busy_top)
  notifications = {}
  selects.restart = "restart now"
  ok(
    restarting(function()
      vim.cmd("DevRestart")
    end, 4000),
    "restarted"
  )
  eq({ "waiting one", "", "waiting two", "", "typed" }, input_lines(), "prompts back in the input, in send order")
  eq("dev: 2 prompts are back in the input box", messages()[2], "said so")
  eq(2, #messages(), "no error")
  eq(nil, pending(), "nothing pending")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
end)

test(":DevRestart can wait for every agent to be idle, told by dev/roots", function()
  local busy = { root = root, agent = "opencode", state = "working", turns = 1, queued = 0 }
  local function roots(list)
    assert(client():request_sync("test/roots", { roots = list }, 2000))
  end
  roots({ busy })
  wait(function()
    return #dev_client.roots == 1
  end, "roots")
  set_top(busy_top)
  selects.restart = "restart when idle"
  notifications = {}
  ok(not restarting(function()
    vim.cmd("DevRestart")
  end, 300), "waits")
  wait(function()
    return input_bar():find("↻ restart pending", 1, true) ~= nil
  end, "marker in the bar")
  eq("dev: the daemon restarts once every agent is idle", messages()[#messages()], "said so")
  selects.restart = "cancel the wait"
  vim.cmd("DevRestart")
  eq({ "restart now", "cancel the wait" }, selects.restart_shown, "second :DevRestart")
  ok(not input_bar():find("restart pending", 1, true), "marker gone")
  roots({ vim.tbl_extend("force", busy, { state = "idle" }) })
  vim.wait(100)
  eq(0, #received("dev/shutdown"), "no restart once the wait is cancelled")

  roots({ busy, { root = "/w/other", state = "idle", turns = 0, queued = 2 } })
  selects.restart = "restart when idle"
  vim.cmd("DevRestart")
  wait(function()
    return input_bar():find("↻ restart pending", 1, true) ~= nil
  end, "waiting again")
  roots({
    vim.tbl_extend("force", busy, { state = "idle" }),
    { root = "/w/other", state = "idle", turns = 0, queued = 2 },
  })
  vim.wait(100)
  eq(0, #received("dev/shutdown"), "still a queued send")
  notifications = {}
  ok(
    restarting(function()
      roots({})
    end, 4000),
    "restarted once idle"
  )
  ok(
    vim.tbl_contains(messages(), "dev: every agent is idle, restarting the daemon"),
    "said so: " .. vim.inspect(messages())
  )
  ok(not input_bar():find("restart pending", 1, true), "marker gone after the restart")
end)

test(":DevRestart! restarts without asking", function()
  set_top(busy_top)
  selects.restart, selects.restart_shown = nil, nil
  ok(
    restarting(function()
      vim.cmd("DevRestart!")
    end, 4000),
    "restarted"
  )
  eq(nil, selects.restart_shown, "not asked")
end)

test("opening the panel starts the client, which subscribes to the conversation", function()
  panel.close()
  local old = client()
  old:stop()
  wait(function()
    return old:is_stopped() and not client()
  end, "client stopped")
  vim.cmd("DevActivity")
  wait(function()
    return client() ~= nil and client().initialized
  end, "client started")
  wait(function()
    return #received("dev/subscribe") == 1
  end, "subscribed")
  panel.close()
end)

local review_ns = vim.api.nvim_get_namespaces()["dev.review"]

--- `{ row, above, text, group }` of the review's virtual lines in the current buffer, in display
--- order; only those starting with highlight `group` when given.
local function virt_lines(group)
  local out = {}
  for _, m in ipairs(vim.api.nvim_buf_get_extmarks(0, review_ns, 0, -1, { details = true })) do
    for _, chunks in ipairs(m[4].virt_lines or {}) do
      local text = table.concat(vim.tbl_map(function(c)
        return c[1]
      end, chunks))
      if not group or chunks[1][2] == group then
        out[#out + 1] = { m[2], m[4].virt_lines_above or false, vim.trim(text), chunks[1][2] }
      end
    end
  end
  return out
end

--- `{ row, text, group, position }` of the review's virtual texts in the current buffer.
local function virt_texts()
  local out = {}
  for _, m in ipairs(vim.api.nvim_buf_get_extmarks(0, review_ns, 0, -1, { details = true })) do
    for _, c in ipairs(m[4].virt_text or {}) do
      out[#out + 1] = { m[2], c[1], c[2], m[4].virt_text_pos }
    end
  end
  return out
end

--- The text of the review's bar at the top of a window; nil without one, or empty.
local function review_header()
  for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
    local bar = vim.api.nvim_get_option_value("winbar", { scope = "local", win = win })
    local text, found = bar:gsub("^%%#DevReviewHeader# ", "")
    if found == 1 and text ~= "" then
      return (text:gsub("%%%%", "%%"))
    end
  end
end

local review_file = root .. "/src/a.lua"

--- Shows `path` in the current window, as it is (modified or not).
local function show(path)
  local buf = vim.fn.bufadd(path)
  vim.fn.bufload(buf)
  vim.api.nvim_win_set_buf(0, buf)
end
local a1 = { "top1", "top2", "l1", "TWO", "l3", "l4", "l6", "l7", "l8", "NEW", "NEW2", "l9", "l10" }
local main_win

--- Runs `cmd` and waits for the header `expected`; returns the cursor line.
local function review_step(cmd, expected)
  vim.cmd(cmd)
  if not vim.wait(5000, function()
    return review_header() == expected
  end, 10) then
    fail(("after %s, header %s, not %s"):format(cmd, expected, tostring(review_header())))
  end
  return vim.api.nvim_win_get_cursor(0)[1]
end

--- Tells the editor that `n` hunks wait for review, as the daemon does in `dev/roots`.
local function set_review(n, files)
  local entry =
    { root = root, agent = "opencode", state = "idle", turns = 3, queued = 0, review = n, review_files = files }
  assert(client():request_sync("test/roots", { roots = { entry } }, 2000))
  wait(function()
    return dev_client.states[root].review == n
  end, "review count " .. tostring(n))
end

local function bar_text()
  local win = panel.input_win()
  return vim.api.nvim_eval_statusline(vim.wo[win].winbar, { winid = win, use_winbar = true }).str
end

test("the review walks the files of the net diff, and the hunks within each", function()
  vim.fn.writefile(a1, review_file)
  vim.fn.writefile({ "c1", "c2" }, root .. "/src/c.lua")
  for _, turn in ipairs({ { 4, "fix the flaky test" }, { 6, "fix the red line" } }) do
    local started = { kind = "turn_started", mode = "raw", note = turn[2], turn = turn[1] }
    assert(client():request_sync("test/update", { root = root, update = started }, 2000))
    local edit = { kind = "tool_call", id = "t" .. turn[1], tool_kind = "edit", title = turn[2], status = "completed" }
    assert(client():request_sync("test/update", { root = root, update = edit }, 2000))
    local ended = { kind = "turn_ended", stop_reason = "end_turn" }
    assert(client():request_sync("test/update", { root = root, update = ended }, 2000))
  end
  wait(has_line("❯ fix the red line"), "the turns in the transcript")
  vim.cmd.edit(review_file)
  main_win = vim.api.nvim_get_current_win()
  local buf = vim.api.nvim_get_current_buf()
  -- Unsaved: a line above everything, and the agent's TWO put back as it was.
  vim.api.nvim_buf_set_lines(buf, 0, 0, false, { "x1" })
  vim.api.nvim_buf_set_lines(buf, 4, 5, false, { "l2" })
  panel.open(root)
  vim.api.nvim_set_current_win(panel.input_win())
  notifications = {}
  eq(1, review_step("DevReviewNext", "hunk 1/3 · you"), "the first file, at its first hunk")
  eq(main_win, vim.api.nvim_get_current_win(), "opened in the editor window, not the panel")
  eq({}, virt_texts(), "no text over the code")
  eq({ { 7, true, "l5", "DevReviewDelete" } }, virt_lines(), "the diff of the whole file")
  eq({ root = root }, received("dev/review")[1].params, "review params")
  eq({ root = root, path = "src/a.lua" }, received("dev/reviewFile")[1].params, "file params")
  eq(
    { "dev: skipped src/img.png (binary)", "dev: skipped src/gone.lua (the file no longer exists)" },
    messages(),
    "the files it cannot show"
  )
  eq(8, review_step("DevReviewHunk", "hunk 2/3"), "deletion: on the line where the text was")
  local red = "hunk 3/3 · Claude Code"
  eq(11, review_step("DevReviewHunk", red), "two origins: the latest")
  eq(1, review_step("DevReviewHunk", "hunk 1/3 · you"), "round the file")
  eq(11, review_step("DevReviewHunk!", red), "back")
  eq(1, review_step("DevReviewNext", "hunk 1/1 · OpenCode"), "added file")
  eq(root .. "/src/c.lua", vim.api.nvim_buf_get_name(0), "c.lua")
  eq("lua", vim.bo.filetype, "file type detected")
  notifications = {}
  review_step("DevReviewHunk", "hunk 1/1 · OpenCode")
  eq({ "dev: review: the only hunk of this file" }, messages(), "said so")
  eq(1, review_step("DevReviewNext", "hunk 1/1"), "deleted file")
  eq(root .. "/src/d.lua", vim.api.nvim_buf_get_name(0), "d.lua")
  eq(main_win, vim.api.nvim_get_current_win(), "same editor window")

  notifications = {}
  vim.cmd("DevReviewNext")
  eq({ "dev: review: end of the files (3 left)" }, messages(), "end of the list")
  eq(nil, review_header(), "header gone")
  eq(1, review_step("DevReviewNext", "hunk 1/3 · you"), "then the first again")
  eq(buf, vim.api.nvim_get_current_buf(), "a.lua")
  review_step("2DevReviewNext", "hunk 1/1 · OpenCode")
  review_step("9DevReviewNext", "hunk 1/1")
  review_step("DevReviewPrev", "hunk 1/1 · OpenCode")
  eq(1, #received("dev/review"), "fetched once")

  -- Lines 1-3 back as they were: that hunk is gone, the hunks of the file are numbered again.
  review_step("1DevReviewNext", "hunk 1/3 · you")
  vim.api.nvim_buf_set_lines(buf, 0, 3, false, {})
  eq(5, review_step("DevReviewHunk", "hunk 1/2"), "renumbered")
  vim.api.nvim_buf_set_lines(buf, 0, 0, false, { "x1", "top1", "top2" })
  vim.api.nvim_win_set_cursor(0, { 2, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = buf })
  eq(nil, review_header(), "header gone when the cursor leaves the hunk")
  local function bar()
    return vim.api.nvim_get_option_value("winbar", { scope = "local", win = main_win })
  end
  eq("%#DevReviewHeader# ", bar(), "its bar stays, empty: the text under it does not move")
  -- Back on a line of a hunk, by the cursor alone: its header shows again, no command asked.
  vim.cmd("DevReviewHunk")
  vim.wait(2000, function()
    return review_header() ~= nil
  end, 10)
  local shown, back = review_header(), vim.api.nvim_win_get_cursor(0)[1]
  ok(shown and shown:match("^hunk %d/%d"), "at a hunk: " .. tostring(shown))
  vim.api.nvim_win_set_cursor(0, { 2, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = buf })
  local other = review_header()
  ok(other and other:match("^hunk %d/%d") and other ~= shown, "on another hunk, its header: " .. tostring(other))
  vim.api.nvim_win_set_cursor(0, { back, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = buf })
  eq(shown, review_header(), "the header of the hunk the cursor is on")
  eq(shown, dev.hunk(), "told to a status line too")
  -- The cursor says so too: a prompt opened here quotes the hunk.
  ok(vim.o.guicursor:find(",n:block-DevQuoteCursor", 1, true), "the cursor is tinted on a hunk: " .. vim.o.guicursor)
  eq("QUOTE", dev.quote(), "and a status line can say it")
  -- Shown in a status line of the user's, it has no bar of its own.
  require("dev.review").opts.header = "statusline"
  vim.api.nvim_win_set_cursor(0, { 2, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = buf })
  eq(other, dev.hunk(), "the hunk under the cursor")
  eq("", bar(), "and no bar")
  require("dev.review").opts.header = "winbar"
  vim.api.nvim_win_set_cursor(0, { back, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = buf })
  eq(shown, review_header(), "the bar again")
  review_step("2DevReviewNext", "hunk 1/1 · OpenCode")
  vim.api.nvim_win_set_buf(main_win, buf)
  eq(nil, review_header(), "header gone when the buffer is left")
  eq("", bar(), "and its bar with it")
  ok(not vim.o.guicursor:find(",n:block-DevQuoteCursor", 1, true), "and the cursor as it was: " .. vim.o.guicursor)
  ok(vim.o.guicursor:find(",v:block-DevQuoteCursor", 1, true), "tinted over a selection all along: " .. vim.o.guicursor)
  eq("", dev.quote(), "nothing to quote off a hunk, with nothing selected")
  vim.cmd("normal! V")
  eq("QUOTE", dev.quote(), "a selection is quoted")
  vim.cmd("normal! \27")
  ok(#vim.fn.readfile(root .. "/src/c.lua") == 2, "nothing written")
end)

test("the review tree opens with the walk without the cursor, stays closed once the user closed it", function()
  -- A new editor session for the tree: closed, never closed by the user.
  require("dev.tree").close()
  package.loaded["dev.tree"] = nil
  local tree = require("dev.tree")
  local function tree_win()
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(w)) == "dev://review-tree" then
        return w
      end
    end
  end
  local review = require("dev.review")
  vim.api.nvim_set_current_win(main_win)
  review.restart()
  eq(nil, tree_win(), "closed before the walk")
  review_step("DevReviewNext", "hunk 1/3 · you")
  local w = tree_win()
  ok(w, "the first <leader>n opens it")
  eq(main_win, vim.api.nvim_get_current_win(), "the cursor stays in the file")
  eq(0, vim.api.nvim_win_get_position(w)[2], "on the left")
  wait(function()
    return vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(w), 0, 1, false)[1]:find("left", 1, true) ~= nil
  end, "the walk in it")
  vim.api.nvim_win_close(w, true)
  vim.wait(20)
  review_step("DevReviewNext", "hunk 1/1 · OpenCode")
  eq(nil, tree_win(), "closed by the user: the walk leaves it closed")
  vim.api.nvim_feedkeys(vim.keycode("\\af"), "x", false)
  w = tree_win()
  ok(w, "<leader>af opens it")
  eq(w, vim.api.nvim_get_current_win(), "with the cursor")
  vim.api.nvim_set_current_win(main_win)
  vim.api.nvim_feedkeys(vim.keycode("\\af"), "x", false)
  eq(nil, tree_win(), "<leader>af closes it")
  review_step("DevReviewPrev", "hunk 1/3 · you")
  eq(nil, tree_win(), "toggled closed: stays closed")

  -- Landing on a file from the list opens it too, in a new session.
  require("dev.tree").close()
  package.loaded["dev.tree"] = nil
  review.restart()
  selects.review = 2
  vim.cmd("DevReviewList")
  wait(function()
    return review_header() == "hunk 1/1 · OpenCode"
  end, "the file picked")
  ok(tree_win(), "opened by the list")
  eq(main_win, vim.api.nvim_get_current_win(), "the cursor in the file")
  require("dev.tree").close()
end)

test("the review tree is one window whatever opens it: toggles, q, the walk opening it too", function()
  local tree = require("dev.tree")
  local review = require("dev.review")
  local function count()
    local n = 0
    for _, w in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      if vim.api.nvim_buf_get_name(vim.api.nvim_win_get_buf(w)) == "dev://review-tree" then
        n = n + 1
      end
    end
    return n
  end
  vim.api.nvim_set_current_win(main_win)
  review.restart()
  for i = 1, 10 do
    vim.api.nvim_set_current_win(main_win)
    tree.toggle()
    eq(i % 2, count(), "after toggle " .. i)
  end
  tree.toggle()
  eq(1, count(), "open again")
  vim.cmd("normal q")
  eq(0, count(), "q closes it")
  vim.api.nvim_set_current_win(main_win)
  tree.open()
  eq(1, count(), "opened after q")
  -- The walk opens the tree as its first step; a toggle racing it leaves one window.
  tree.close()
  review.restart()
  vim.api.nvim_set_current_win(main_win)
  tree.walked()
  tree.open()
  eq(1, count(), "walk then open")
  vim.cmd.quit()
  eq(0, count(), ":q closes it")
  vim.api.nvim_set_current_win(main_win)
  tree.toggle()
  tree.walked()
  tree.toggle()
  eq(0, count(), "closed by the toggle")
  tree.close()
end)

test("a tree's review count survives dev/workspaces/changed, and a count change refetches its files", function()
  local ws = require("dev.workspace")
  local home, oak = base .. "/wsc", base .. "/wsc-oak"
  local entry = {
    name = "wsc",
    home = home,
    kind = "adopted",
    sessions = { count = 1 },
    trees = {
      { path = home, stack = {} },
      { path = oak, session = { id = "1", name = "oak" }, stack = { { branch = "dev/oak", base = "main" } } },
    },
  }
  ws.changed({ workspaces = { entry } })
  ok(
    ws.set_counts(
      home,
      { { path = home, review = 0, review_files = 0 }, { path = oak, review = 3, review_files = 3 } },
      3,
      3
    ),
    "counted"
  )
  eq({ 3, 3 }, { ws.tree_review(oak) }, "the worktree's count")
  ws.changed({ workspaces = { entry } })
  eq({ 3, 3 }, { ws.tree_review(oak) }, "kept across dev/workspaces/changed, which carries no count")
  ws.changed({ workspaces = {} })
end)

test("a PR of a stack whose review checkout was made before the editor started is reviewed there", function()
  local ws = require("dev.workspace")
  local home, at = base .. "/wsk", base .. "/checkouts/acme/widget/pr-5"
  local entry = {
    name = "wsk",
    home = home,
    kind = "adopted",
    sessions = { count = 1 },
    trees = {
      {
        path = home,
        repo = "acme/widget",
        branch = "feature",
        stack = { { branch = "feature", pr = 1 }, { branch = "feature-2", pr = 5, checkout = at } },
      },
    },
  }
  eq(nil, ws.checkout_of("acme/widget", 5), "unknown before")
  ws.changed({ workspaces = { entry } })
  eq(at, ws.checkout_of("acme/widget", 5), "told by the workspace")
  eq(nil, ws.checkout_of("acme/widget", 1), "the PR checked out in its tree has none")
  local nodes = require("dev.review").nodes(home)
  eq({ home, at }, { nodes[2].root, nodes[3].root }, "where each is reviewed")
  ws.release_checkouts(home, {})
  ws.changed({ workspaces = {} })
end)

test("the inline diff of a hunk, or of the whole file, toggles", function()
  review_step("1DevReviewNext", "hunk 1/3 · you")
  local buf = vim.api.nvim_get_current_buf()
  local function diff()
    local lines, added = virt_lines("DevReviewDelete"), {}
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(0, review_ns, 0, -1, { details = true })) do
      if m[4].line_hl_group then
        added[#added + 1] = { m[2], m[4].line_hl_group }
      end
    end
    return { lines, added }
  end
  local add = "DevReviewAdd"
  local whole =
    { { { 7, true, "l5", "DevReviewDelete" } }, { { 0, add }, { 1, add }, { 2, add }, { 10, add }, { 11, add } } }
  eq(whole, diff(), "the walk shows the whole file")
  vim.cmd("DevReviewDiff!")
  eq({ {}, {} }, diff(), "all shown: all hidden")
  vim.api.nvim_win_set_cursor(0, { 8, 0 })
  vim.cmd("DevReviewDiff")
  eq({ { { 7, true, "l5", "DevReviewDelete" } }, {} }, diff(), "deletion: the removed line above")
  local text_diff, diffs = vim.text.diff, 0
  vim.text.diff = function(...)
    diffs = diffs + 1
    return text_diff(...)
  end
  vim.cmd("DevReviewDiff")
  eq({ {}, {} }, diff(), "toggled off")
  vim.text.diff = text_diff
  eq(0, diffs, "the buffer is compared again only once it changed")
  vim.api.nvim_win_set_cursor(0, { 12, 0 })
  vim.cmd("DevReviewDiff")
  eq({ {}, { { 10, add }, { 11, add } } }, diff(), "added lines highlighted")
  review_step("DevReviewHunk", "hunk 1/3 · you")
  eq({ {}, {} }, diff(), "moving on drops it")
  vim.cmd("DevReviewDiff!")
  eq(whole, diff(), "the whole file again")
  eq(buf, vim.api.nvim_get_current_buf(), "same buffer")
end)

--- Runs `keys` (with `\` as the leader) and returns the input lines, and the window and cursor
--- where insert mode started.
--- `{ first, last, text }` of the closed fold at `lnum` in the input window, nil when none.
local function input_fold(lnum)
  return vim.api.nvim_win_call(panel.input_win(), function()
    local first = vim.fn.foldclosed(lnum)
    if first == -1 then
      return nil
    end
    return { first, vim.fn.foldclosedend(lnum), vim.fn.foldtextresult(first) }
  end)
end

local function ask_keys(keys)
  local entered
  local au = vim.api.nvim_create_autocmd("InsertEnter", {
    callback = function()
      entered = { vim.api.nvim_get_current_win(), vim.api.nvim_win_get_cursor(0) }
    end,
  })
  vim.api.nvim_feedkeys(vim.keycode(keys), "x", false)
  vim.api.nvim_del_autocmd(au)
  return input_lines(), entered
end

test("an attachment under the line that names its PR folds with it, and says the PR", function()
  local blocks = require("dev.attach").blocks
  local body = { "l1", "l2", "l3", "l4", "l5", "l6" }
  local lines = { "PR #412 of o/r", "src/a.lua:1-6", "```lua" }
  vim.list_extend(lines, body)
  vim.list_extend(lines, { "```", "", "PR #7", "```diff", "--- a/x/b.lua", "+++ b/x/b.lua", "@@ -1,6 +3,6 @@" })
  vim.list_extend(lines, body)
  vim.list_extend(lines, { "```", "PR #9 is what I mean", "> quoted" })
  eq({ { 1, 10, "[a.lua L1-6 · PR #412]" }, { 12, 23, "[b.lua hunk L3-8 · PR #7]" } }, blocks(lines))
end)

test("<leader>aa appends the review hunk, then a selection, to the input", function()
  local draft = vim.fn.stdpath("state") .. "/dev/drafts/" .. root:gsub("/", "%%")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  vim.api.nvim_set_current_win(main_win)
  show(review_file)
  vim.api.nvim_win_set_cursor(0, { 11, 0 })
  local patch = {
    "```diff",
    "--- a/src/a.lua",
    "+++ b/src/a.lua",
    "@@ -6,5 +8,7 @@",
    " l6",
    " l7",
    " l8",
    "+NEW",
    "+NEW2",
    " l9",
    " l10",
    "```",
    "",
    "",
  }
  local lines, entered = ask_keys("\\aa")
  eq(patch, lines, "hunk as a patch at the top of the empty input")
  eq({ panel.input_win(), { #patch, 0 } }, entered, "insert mode after an empty line after it")
  eq({ 1, 12, "[a.lua hunk L8-14]" }, input_fold(1), "folded to one line")
  eq(3, vim.fn.winheight(panel.input_win()), "the input as high as the folded text")
  eq(vim.list_slice(patch, 1, #patch - 2), vim.fn.readfile(draft), "draft persisted")

  vim.api.nvim_set_current_win(main_win)
  vim.api.nvim_win_set_cursor(0, { 8, 0 })
  lines = ask_keys("\\aa")
  eq(
    { "```", "", "```diff", "--- a/src/a.lua", "+++ b/src/a.lua", "@@ -2,7 +5,6 @@" },
    vim.list_slice(lines, #patch - 2, #patch + 3),
    "deletion appended after an empty line"
  )
  eq(
    { " l2", " l3", " l4", "-l5", " l6", " l7", " l8", "```", "", "" },
    vim.list_slice(lines, #patch + 4),
    "deletion with context"
  )

  local q = root .. "/src/q.lua"
  vim.fn.writefile({ "local s = [[", "```x```", "]]" }, q)
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(q)
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "about this:", "" })
  vim.api.nvim_win_set_cursor(0, { 1, 6 })
  lines, entered = ask_keys("vj$\\aa")
  local expected = { "about this:", "", "src/q.lua:1-2", "````lua", "s = [[", "```x```", "````", "", "" }
  eq(expected, lines, "charwise selection with its place, after the text, in a longer fence")
  eq({ panel.input_win(), { #expected, 0 } }, entered, "insert mode below")
  eq(vim.list_slice(expected, 1, #expected - 2), vim.fn.readfile(draft), "draft persisted")

  activity.apply(root, { kind = "turn_started", mode = "raw", note = "quote me" }, false)
  activity.apply(root, { kind = "message", text = "first `x`\n\nthird\n" }, false)
  local first = vim.fn.index(vim.api.nvim_buf_get_lines(activity.buf(root), 0, -1, false), "first `x`") + 1
  vim.api.nvim_set_current_win(conv_win())
  vim.api.nvim_win_set_cursor(0, { first, 0 })
  local quoted
  quoted, entered = ask_keys("V2j\\aa")
  local quote = { "> first `x`", ">", "> third", "", "" }
  eq(quote, vim.list_slice(quoted, #expected), "transcript lines as a blockquote, after an empty line")
  eq("", quoted[#expected - 1], "the empty line")
  eq({ panel.input_win(), { #expected + #quote - 1, 0 } }, entered, "insert mode out of the quote")

  local scratch = vim.api.nvim_create_buf(true, true)
  vim.api.nvim_buf_set_lines(scratch, 0, -1, false, { "plain", "text" })
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  vim.api.nvim_set_current_win(main_win)
  vim.api.nvim_win_set_buf(0, scratch)
  eq({ "> lain", "> te", "", "" }, (ask_keys("lvj\\aa")), "charwise scratch selection at the top of the empty input")

  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(q)
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, { "kept" })
  lines, entered = ask_keys("\\aa")
  eq({ "kept" }, lines, "elsewhere: input unchanged")
  eq({ panel.input_win(), { 1, 4 } }, entered, "insert at the end")
  vim.api.nvim_buf_set_lines(input.buf(root), 0, -1, false, {})
  input.save_draft(root)
  vim.api.nvim_set_current_win(main_win)
end)

test("attachments longer than 5 lines fold to one line, in the input and in the transcript", function()
  local win, buf = panel.input_win(), input.buf(root)
  local block = { "src/review.lua:12-18", "```lua" }
  for i = 12, 18 do
    block[#block + 1] = "line " .. i
  end
  block[#block + 1] = "```"
  local short = { "src/q.lua:1-2", "```lua", "a", "b", "```" }
  local quote = { "> q1", "> q2", ">", "> q4", "> q5", "> q6" }
  eq({}, require("dev.attach").blocks(short), "5 lines or fewer: no fold")
  local text = vim.list_extend(vim.list_extend(vim.deepcopy(block), { "" }), quote)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  input.append(root, text)
  local function folds()
    local out, l = {}, 1
    local n = vim.api.nvim_buf_line_count(buf)
    while l <= n do
      local f = input_fold(l)
      if f then
        out[#out + 1] = f
        l = f[2] + 1
      else
        l = l + 1
      end
    end
    return out
  end
  local closed = { { 1, 10, "[review.lua L12-18]" }, { 12, 17, "[quote · 6 lines]" } }
  eq(closed, folds(), "folded")
  eq(#text + 2, vim.api.nvim_buf_line_count(buf), "every line still in the buffer")
  local height = vim.fn.winheight(win)
  eq(vim.api.nvim_win_text_height(win, {}).all, height, "as high as the folded text")
  ok(height < input.MAX_HEIGHT, "lower than the text unfolded")

  vim.api.nvim_set_current_win(win)
  vim.api.nvim_win_set_cursor(win, { 1, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<Tab>"), "x", false)
  eq({ closed[2] }, folds(), "<Tab> opens it")
  eq(input.MAX_HEIGHT, vim.fn.winheight(win), "the input grows with it")
  vim.api.nvim_feedkeys("zc", "x", false)
  eq(closed, folds(), "zc closes it")
  eq(height, vim.fn.winheight(win), "and it shrinks back")
  vim.api.nvim_feedkeys("zo", "x", false)
  vim.api.nvim_win_set_cursor(win, { 4, 0 })
  vim.api.nvim_feedkeys("Aedited\27", "x", false)
  eq("line 13edited", vim.api.nvim_buf_get_lines(buf, 3, 4, false)[1], "editing inside works")
  vim.api.nvim_feedkeys("zc", "x", false)
  eq(closed, folds(), "still an attachment")

  -- What the input goes through: history, a prompt given back, the draft in a new window.
  local sent = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  require("dev.history").add(root, table.concat(sent, "\n"))
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "typing" })
  vim.api.nvim_feedkeys(vim.keycode("<Up>"), "x", false)
  eq(sent, vim.api.nvim_buf_get_lines(buf, 0, -1, false), "recalled from the history")
  eq(closed, folds(), "folded when recalled")
  vim.api.nvim_feedkeys(vim.keycode("<Down>"), "x", false)
  eq({}, folds(), "none in what was typed")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  input.restore(root, table.concat(block, "\n"), 1)
  eq({ { 1, 10, "[review.lua L12-18]" } }, folds(), "a prompt given back")
  input.save_draft(root)
  panel.close()
  panel.open(root)
  eq({ { 1, 10, "[review.lua L12-18]" } }, folds(), "the draft in a new window")
  eq(3, vim.fn.winheight(panel.input_win()), "its height")
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  input.save_draft(root)

  -- The transcript shows the prompt the same way.
  local note = table.concat(vim.list_extend({ "about this:" }, block), "\n")
  activity.apply(root, { kind = "turn_started", mode = "raw", note = note }, false)
  activity.apply(root, { kind = "turn_ended", stop_reason = "end_turn" }, false)
  local row = vim.fn.index(lines(), "❯ about this:") + 2
  local f = fold_at(root, row)
  eq({ row, row + 9 }, { f[1], f[2] }, "folded in the transcript")
  eq("  [review.lua L12-18]", (f[3]:gsub("%s+$", "")), "the same line, in the prompt")
  vim.api.nvim_set_current_win(conv_win())
  vim.api.nvim_win_set_cursor(0, { row, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<Tab>"), "x", false)
  eq(nil, fold_at(root, row), "<Tab> opens it")
  vim.api.nvim_set_current_win(main_win)
end)

test("<leader>al lists the files by number and goes to the one picked", function()
  show(review_file)
  selects.review = 2
  vim.cmd("DevReviewList")
  wait(function()
    return review_header() == "hunk 1/1 · OpenCode"
  end, "picked")
  eq({
    "  1  src/a.lua  +5 -1  3 hunks  you, Claude Code",
    "  2  src/c.lua  +2 -0  1 hunk  OpenCode",
    "  3  src/d.lua  +0 -2  1 hunk",
  }, selects.review_shown, "items")
  eq(root .. "/src/c.lua", vim.api.nvim_buf_get_name(0), "c.lua")
  eq({ 1, 0 }, vim.api.nvim_win_get_cursor(0), "cursor on its first hunk")
end)

test("<leader>aj puts the cursor on the edit that made the hunk, then on that of each origin", function()
  local function prompt_line()
    eq(conv_win(), vim.api.nvim_get_current_win(), "in the transcript")
    return lines()[vim.api.nvim_win_get_cursor(0)[1]]
  end
  vim.api.nvim_set_current_win(main_win)
  show(review_file)
  vim.api.nvim_win_set_cursor(0, { 11, 0 })
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq("✓ edit  fix the red line", prompt_line(), "the edit of the latest origin first")
  vim.api.nvim_set_current_win(main_win)
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq("✓ edit  fix the flaky test", prompt_line(), "then the one before")
  vim.api.nvim_set_current_win(main_win)
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq("✓ edit  fix the red line", prompt_line(), "and round again")
  notifications = {}
  vim.api.nvim_set_current_win(main_win)
  review_step("1DevReviewNext", "hunk 1/3 · you")
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq({ "dev: review: this change is your own edit" }, messages(), "the user's own")
  eq(main_win, vim.api.nvim_get_current_win(), "stays")
  notifications = {}
  review_step("2DevReviewNext", "hunk 1/1 · OpenCode")
  vim.cmd("DevReviewOrigin")
  eq({ "dev: review: turn 99 is no longer in the transcript" }, messages(), "a turn the transcript lost")
  notifications = {}
  review_step("DevReviewNext", "hunk 1/1")
  vim.cmd("DevReviewOrigin")
  eq({ "dev: review: no known origin for this change" }, messages(), "a deleted file")
end)

test("the bar and the statusline say how many files wait, and where the walk is", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(main)
  set_review(16, 5)
  wait(function()
    return input_bar():find("5 files to review", 1, true) ~= nil
  end, "files in the bar, not the daemon's hunks")
  ok(input_bar():match("  5 files to review$"), "at the end: " .. input_bar())
  eq("OpenCode idle · 5 files to review", dev.status(), "status, idle")
  local group = vim.wo[panel.input_win()].winbar:match("%%#(DevInput%w+)#  5 files")
  eq("DevInputReview", group, "highlight")
  local one = { path = "src/c.lua", status = "A", before = vim.NIL, after = "c1\nc2\n" }
  assert(client():request_sync("test/review", { files = { one } }, 2000))
  set_review(1, 1)
  wait(function()
    return dev.status() == "OpenCode idle · 1 file to review"
  end, "singular")
  assert(client():request_sync("test/review", {}, 2000))
  set_review(5)
  wait(function()
    return dev.status() == "OpenCode idle · 5 files to review"
  end, "the files back")
  vim.cmd("DevReviewRestart")
  show(review_file)
  review_step("2DevReviewNext", "hunk 1/1 · OpenCode")
  eq("OpenCode idle · review 2/3", dev.status(), "walking")
  ok(input_bar():find("  review 2/3", 1, true), "walking in the bar: " .. input_bar())
  vim.cmd.edit(root .. "/src/d.lua")
  eq("OpenCode idle · review 3/3", dev.status(), "the file the cursor is in")
  vim.cmd.edit(main)
  eq("OpenCode idle · 5 files to review", dev.status(), "elsewhere, the count")
  vim.cmd.edit(root .. "/src/c.lua")
  eq("OpenCode idle · review 2/3", dev.status(), "the walk goes on")
  vim.cmd.edit(main)
  set_review(0)
  eq("OpenCode idle", dev.status(), "none")
  wait(function()
    return not input_bar():find("review", 1, true)
  end, "gone from the bar")
  set_review(5)
end)

test("<leader>aY approves the hunk under the cursor or the selection, <leader>ay the file", function()
  vim.cmd("DevReviewRestart")
  show(review_file)
  local function approvals()
    return vim.tbl_map(function(m)
      return m.params
    end, received("dev/approve"))
  end
  vim.api.nvim_win_set_cursor(0, { 8, 0 })
  -- The content of a file is fetched once the file is needed.
  wait(function()
    return require("dev.review").hunk_at_cursor() ~= nil
  end, "the hunk under the cursor")
  vim.api.nvim_feedkeys(vim.keycode("\\aY"), "x", false)
  eq({
    {
      root = root,
      files = { { path = "src/a.lua", content = "l1\nl2\nl3\nl4\nl6\nl7\nl8\nl9\nl10\n" } },
    },
  }, approvals(), "before with that hunk applied")
  eq("hunk 2/2 · Claude Code", review_header(), "then the next hunk of the file")
  eq({ 11, 0 }, vim.api.nvim_win_get_cursor(0), "cursor on it")
  wait(function()
    return dev_client.states[root].review == 7
  end, "the daemon's count")

  notifications = {}
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  local text = table.concat(vim.api.nvim_buf_get_lines(0, 0, -1, false), "\n") .. "\n"
  vim.api.nvim_feedkeys(vim.keycode("Vjjjjjjjjjjj\\aY"), "x", false)
  eq({ path = "src/a.lua", content = text }, approvals()[2].files[1], "the hunks of the selection")
  eq("n", vim.api.nvim_get_mode().mode, "visual mode ended")
  wait(function()
    return review_header() == "hunk 1/1 · OpenCode"
  end, "the file done: the next one")
  eq(root .. "/src/c.lua", vim.api.nvim_buf_get_name(0), "c.lua")

  vim.api.nvim_feedkeys(vim.keycode("\\ay"), "x", false)
  wait(function()
    return #approvals() == 3
  end, "file approved")
  eq({ { path = "src/c.lua", content = "c1\nc2\n" } }, approvals()[3].files, "the file's text")
  wait(function()
    return review_header() == "hunk 1/1"
  end, "the next file")
  notifications = {}
  vim.cmd("DevReviewApprove")
  wait(function()
    return #approvals() == 4
  end, "file approved")
  eq({ { path = "src/d.lua", content = vim.NIL } }, approvals()[4].files, "a deleted file: its removal")
  eq({ "dev: review done" }, messages(), "done")
  wait(function()
    return dev_client.states[root].review == 4
  end, "what the daemon still has")
end)

test("a session with only a review count is no agent session", function()
  assert(client():request_sync("test/session", { only = { review = 3 } }, 2000))
  dev_client.subscribe(root)
  wait(function()
    return dev_client.states[root].review == 3 and dev_client.states[root].session == nil
  end, "count without a session")
  ok(dev.status():match("^%d+ files? to review$"), "status without an agent: " .. dev.status())
  assert(client():request_sync("test/session", vim.empty_dict(), 2000))
  dev_client.subscribe(root)
  wait(function()
    return dev_client.states[root].session ~= nil
  end, "session back")
end)

test(":DevReviewApproveAll approves everything once confirmed", function()
  assert(client():request_sync("test/review", {}, 2000))
  set_review(7, 5)
  wait(function()
    return dev.status() == "OpenCode idle · 5 files to review"
  end, "the files")
  local before = #received("dev/approve")
  selects.confirm = "no"
  vim.cmd("DevReviewApproveAll")
  eq({ "dev: approve all 5 files?", { "yes", "no" } }, selects.confirm_shown, "asked")
  vim.wait(50)
  eq(before, #received("dev/approve"), "nothing sent on no")
  selects.confirm = "yes"
  notifications = {}
  vim.cmd("DevReviewApproveAll")
  wait(function()
    return #received("dev/approve") == before + 1
  end, "approve")
  eq({ root = root, all = true }, received("dev/approve")[before + 1].params, "all")
  wait(function()
    return dev_client.states[root].review == 0
  end, "nothing left")
  eq("OpenCode idle", dev.status(), "status")
  notifications = {}
  vim.cmd("DevReviewNext")
  wait(function()
    return #notifications > 0
  end, "message")
  eq({ { msg = "dev: nothing to review" } }, notifications, "nothing to review, not an error")
end)

test("the bar says whether the conversation follows its end, and when output landed below", function()
  local function dot()
    local group, sign = vim.wo[panel.input_win()].winbar:match("%%#(DevFollow%w+)#  ([^%%]+)")
    -- `-` at the end, `↓` scrolled up, in the colours of following or not.
    if group then
      eq(group == "DevFollowOn" and "-" or "↓", sign, "the sign of " .. group)
    end
    return group
  end
  local conv = activity.buf(root)
  vim.api.nvim_set_current_win(conv_win())
  vim.api.nvim_win_set_cursor(0, { vim.api.nvim_buf_line_count(conv), 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = conv })
  set_review(2)
  wait(function()
    return dot() == "DevFollowOn"
  end, "following")
  vim.api.nvim_feedkeys("gg", "x", false)
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = conv })
  wait(function()
    return dot() == "DevFollowOff"
  end, "scrolled away")
  ok(not bar_text():find("new output", 1, true), "nothing new yet")
  activity.apply(root, { kind = "note", text = "landed below" }, false)
  wait(function()
    return bar_text():find("  ↓ new output", 1, true) ~= nil
  end, "new output")
  set_review(0)
  wait(function()
    return bar_text():find("is idle.*  ↓ new output$") ~= nil
  end, "the bar shows for it alone: " .. bar_text())
  vim.api.nvim_feedkeys("G", "x", false)
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = conv })
  wait(function()
    return input_bar():match("^ ○ ") ~= nil
  end, "the end seen: nothing left to show")
  set_review(2)
  wait(function()
    return dot() == "DevFollowOn"
  end, "following again")
  ok(not bar_text():find("new output", 1, true), "seen")
  set_review(0)
  vim.api.nvim_set_current_win(main_win)
end)

test("saves during a turn are reported with the content from before the write", function()
  local q = root .. "/src/q.lua"
  local fresh = root .. "/src/fresh.lua"
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(q)
  vim.api.nvim_buf_set_lines(0, 0, -1, false, { "idle" })
  vim.cmd("silent write")
  dev.ask("hold")
  wait(function()
    local st = dev_client.states[root]
    return st.session and st.session.state == "working"
  end, "turn running")
  vim.api.nvim_buf_set_lines(0, 0, -1, false, { "during" })
  vim.cmd("silent write")
  vim.cmd.edit(fresh)
  vim.api.nvim_buf_set_lines(0, 0, -1, false, { "new" })
  vim.cmd("silent write")
  wait(function()
    return #received("dev/saved") == 2
  end, "dev/saved")
  local saved = received("dev/saved")
  eq({ root = root, path = q, before = "idle\n" }, saved[1].params, "existing file")
  eq({ root = root, path = fresh, before = vim.NIL }, saved[2].params, "new file")
  assert(client():request_sync("test/release", {}, 2000))
  wait(function()
    return dev_client.states[root].session.state == "idle"
  end, "turn end")
  vim.api.nvim_buf_set_lines(0, 0, -1, false, { "after" })
  vim.cmd("silent write")
  vim.wait(50)
  eq(2, #received("dev/saved"), "not reported when idle")
end)

local review = require("dev.review")
local e_file = root .. "/src/e.lua"
local rework = { author = "agent", agent = "Claude Code", turn = 6, tool = "t6" }
local bison = {
  author = "agent",
  agent = "Claude Code",
  turn = 6,
  tool = "sub-1",
  subagent = { id = "task-1", name = "lucky-bison", task = "map the\nreview code" },
}

--- Starts the review over with `files`, `path` on disk as `text`, and waits until it is loaded,
--- `path` shown in the current window.
local function new_review(files, path, text)
  assert(client():request_sync("test/review", { files = files }, 2000))
  vim.fn.writefile(vim.split(text, "\n", { plain = true, trimempty = true }), path)
  vim.cmd("silent edit! " .. vim.fn.fnameescape(path))
  vim.cmd("checktime")
  local function hunk()
    for row = 1, vim.api.nvim_buf_line_count(0) do
      vim.api.nvim_win_set_cursor(0, { row, 0 })
      local e = review.hunk_at_cursor()
      if e then
        return e
      end
    end
  end
  local old = hunk()
  review.refresh(root)
  wait(function()
    local e = hunk()
    return e ~= nil and e.file ~= (old and old.file)
  end, "review loaded")
  review.restart()
end

--- What the agent does to `path` on disk while its turn runs, and what the daemon would say
--- of it once it takes a snapshot again.
local function agent_edit(path, text, origins, ranges)
  local params = { path = path:sub(#root + 2), after = text, origins = origins, lines = ranges }
  assert(client():request_sync("test/reviewEdit", params, 2000))
  vim.fn.writefile(vim.split(text, "\n", { plain = true, trimempty = true }), path)
  vim.cmd("checktime")
end

local function requests(path)
  return {
    #received("dev/review"),
    #vim.tbl_filter(function(m)
      return m.params.path == path
    end, received("dev/reviewFile")),
  }
end

test("an edit made while several sessions' turns ran names them all", function()
  vim.api.nvim_set_current_win(main_win)
  local after = "e1\nE2\ne3\ne4\ne5\ne6\n"
  local several = {
    author = "agent",
    agent = "Claude Code",
    one_of = { { author = "agent", agent = "Claude Code", session = "oak" }, { author = "agent", agent = "OpenCode" } },
  }
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\ne5\ne6\n",
      after = after,
      origins = { several },
      lines = { { start = 2, count = 1, origin = 0 } },
    },
  }, e_file, after)
  review_step("1DevReviewNext", "hunk 1/1 · one of: oak, main")
  notifications = {}
  vim.cmd("DevReviewOrigin")
  eq({ "dev: review: made while several turns ran, by one of: oak, main" }, messages(), "no transcript to go to")
end)

test("a hunk the agent made after the review was fetched gets its origin, the latest of them", function()
  vim.api.nvim_set_current_win(main_win)
  local before = "e1\ne2\ne3\ne4\ne5\ne6\n"
  local first = "e1\nE2\ne3\ne4\ne5\ne6\n"
  local files = {
    {
      path = "src/e.lua",
      status = "M",
      before = before,
      after = first,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    },
  }
  new_review(files, e_file, first)
  eq(2, review_step("1DevReviewNext", "hunk 1/1 · Claude Code"), "fetched with the review")
  local buf = vim.api.nvim_get_current_buf()

  -- The same turn goes on: a new hunk, its last line by a subagent.
  local second = "e1\nE2\ne3\ne4\nE5\nE5b\ne6\n"
  agent_edit(e_file, second, { rework, bison }, {
    { start = 2, count = 1, origin = 0 },
    { start = 5, count = 1, origin = 0 },
    { start = 6, count = 1, origin = 1 },
  })
  eq("E5b", vim.api.nvim_buf_get_lines(buf, 5, 6, false)[1], "buffer reloaded")
  ok(not vim.bo[buf].modified, "not modified")
  local asked = requests("src/e.lua")
  local by_bison = "hunk 2/2 · lucky-bison · map the review code"
  eq(5, review_step("DevReviewHunk", by_bison), "the new hunk: the latest origin, a subagent")
  eq({ asked[1], asked[2] + 1 }, requests("src/e.lua"), "that file, in a fresh snapshot")
  eq(true, received("dev/reviewFile")[#received("dev/reviewFile")].params.fresh, "fresh")
  review_step("DevReviewHunk!", "hunk 1/2 · Claude Code")
  review_step("DevReviewHunk", by_bison)
  eq({ asked[1], asked[2] + 1 }, requests("src/e.lua"), "once for this text")
  local agent_call = { kind = "tool_call", id = "task-1", tool_name = "Agent", title = "map the review code" }
  activity.apply(root, vim.tbl_extend("force", agent_call, { status = "completed" }), false)
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq(conv_win(), vim.api.nvim_get_current_win(), "in the transcript")
  eq("✓ agent  map the review code", lines()[vim.api.nvim_win_get_cursor(0)[1]], "the subagent's line")
  vim.api.nvim_set_current_win(main_win)
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq("✓ edit  fix the red line", lines()[vim.api.nvim_win_get_cursor(0)[1]], "then the main agent's edit")
  vim.api.nvim_set_current_win(main_win)

  -- The user's own typing is not on disk: nothing to ask.
  vim.api.nvim_buf_set_lines(buf, 3, 3, false, { "mine" })
  review_step("1DevReviewNext", "hunk 1/3 · Claude Code")
  review_step("DevReviewHunk", "hunk 2/3")
  eq({ asked[1], asked[2] + 1 }, requests("src/e.lua"), "not for a modified buffer")
  vim.cmd("silent edit!")

  -- The list waits for the origins of what changed.
  local third = "E0\ne1\nE2\ne3\ne4\nE5\nE5b\ne6\n"
  agent_edit(e_file, third, { rework, bison }, {
    { start = 1, count = 1, origin = 1 },
    { start = 3, count = 1, origin = 0 },
    { start = 6, count = 1, origin = 0 },
    { start = 7, count = 1, origin = 1 },
  })
  selects.review = 1
  vim.cmd("DevReviewList")
  wait(function()
    return review_header() == "hunk 1/3 · lucky-bison · map the review code"
  end, "picked")
  eq({ "  1  src/e.lua  +4 -2  3 hunks  lucky-bison, Claude Code" }, selects.review_shown, "items")
  eq({ asked[1], asked[2] + 2 }, requests("src/e.lua"), "asked once more")
end)

test("files keep their numbers while walking: approved, reverted and new ones", function()
  vim.api.nvim_set_current_win(main_win)
  local files = {}
  for i = 1, 3 do
    local path = ("src/f%d.lua"):format(i)
    vim.fn.writefile({ "a", "B" }, root .. "/" .. path)
    files[i] = {
      path = path,
      status = "M",
      before = "a\nb\n",
      after = "a\nB\n",
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    }
  end
  local f = function(i)
    return root .. ("/src/f%d.lua"):format(i)
  end
  new_review(files, f(1), "a\nB\n")
  review_step("1DevReviewNext", "hunk 1/1 · Claude Code")
  review_step("DevReviewNext", "hunk 1/1 · Claude Code")
  local lists = #received("dev/review")
  vim.api.nvim_feedkeys(vim.keycode("\\ay"), "x", false)
  wait(function()
    return review_header() == "hunk 1/1 · Claude Code"
  end, "approved: the next file")
  -- The files the approval fetches again are those before the edits below.
  wait(function()
    return #received("dev/review") > lists
  end, "the review fetched again")

  -- f1 back as it was; f4 starts changing, f2 changes again.
  vim.fn.writefile({ "a", "b" }, f(1))
  vim.cmd("checktime")
  local new = {
    path = "src/f4.lua",
    before = "",
    after = "n\n",
    origins = { bison },
    lines = { { start = 1, count = 1, origin = 0 } },
  }
  assert(client():request_sync("test/reviewEdit", new, 2000))
  vim.fn.writefile({ "n" }, f(4))
  set_review(8)
  wait(function()
    return dev.status() == "OpenCode idle · review 3/4 · 1 new"
  end, "the new one counted")
  assert(client():request_sync("test/reviewEdit", vim.tbl_extend("force", files[2], { after = "a\nC\n" }), 2000))
  vim.fn.writefile({ "a", "C" }, f(2))
  set_review(9)
  wait(function()
    return dev.status() == "OpenCode idle · review 3/5 · 2 new"
  end, "the new ones counted")
  selects.review, selects.review_shown = 1, nil
  vim.cmd("DevReviewList")
  wait(function()
    return selects.review_shown ~= nil
  end, "the list, once the content of the files is in")
  eq({
    "✓ 1  src/f1.lua  no longer changed",
    "✓ 2  src/f2.lua  approved",
    "  3  src/f3.lua  +1 -1  1 hunk  Claude Code",
    "  4  src/f4.lua  +1 -0  1 hunk  lucky-bison",
    "  5  src/f2.lua  +1 -1  1 hunk  Claude Code",
  }, selects.review_shown, "numbers kept, the done ones checked")
  wait(function()
    return review_header() == "review 1/5 · no longer changed"
  end, "a done one: its place")
  eq(f(1), vim.api.nvim_buf_get_name(0), "f1")
  review_step("DevReviewNext", "hunk 1/1 · Claude Code")
  review_step("DevReviewNext", "hunk 1/1 · lucky-bison · map the review code")
  eq("OpenCode idle · review 4/5 · 1 new", dev.status(), "one new left unseen")

  vim.cmd("DevReviewRestart")
  review_step("1DevReviewNext", "hunk 1/1 · Claude Code")
  eq(f(2), vim.api.nvim_buf_get_name(0), "numbered again from the files as they are")
  set_review(0)
end)

test("the review tree lists the walk's files as a tree, follows the walk, leaves the panel the whole width", function()
  local tree = require("dev.tree")
  vim.api.nvim_set_current_win(main_win)
  local files = {}
  for i, path in ipairs({ "src/f1.lua", "src/deep/only/g.lua", "top.lua" }) do
    vim.fn.mkdir(vim.fs.dirname(root .. "/" .. path), "p")
    vim.fn.writefile({ "a", "B" }, root .. "/" .. path)
    files[i] = {
      path = path,
      status = "M",
      before = "a\nb\n",
      after = "a\nB\n",
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    }
  end
  new_review(files, root .. "/src/f1.lua", "a\nB\n")
  set_review(3, 3)
  panel.open(root)
  local conv = panel.conv_of(panel.input_win())
  local beside = vim.o.columns - require("dev.agents").width() - 1
  ok(not tree.is_open(), "closed by the user in an earlier test")
  vim.cmd("DevReviewTree")
  local win = vim.api.nvim_get_current_win()
  local buf = vim.api.nvim_win_get_buf(win)
  eq("dev://review-tree", vim.api.nvim_buf_get_name(buf), "the cursor in the tree")
  local function shown()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  wait(function()
    return shown()[1]:find("left", 1, true) ~= nil
  end, "the walk")
  eq({
    " ▾ ● proj · 3 files left",
    "   ▾ src/",
    "     ▾ deep/only/",
    "       ○ 2 g.lua",
    "     ○ 1 f1.lua",
    "   ○ 3 top.lua",
  }, shown(), "the review in use, open: directories first, a chain of them on one line, the walk's numbers")
  eq(0, vim.api.nvim_win_get_position(win)[1], "at the top")
  eq(0, vim.api.nvim_win_get_position(win)[2], "on the left")
  eq(tree.WIDTH, vim.api.nvim_win_get_width(win), "its width")
  ok(vim.api.nvim_win_get_position(conv)[1] >= vim.api.nvim_win_get_height(win), "above the panel")
  eq(beside, vim.api.nvim_win_get_width(conv), "the conversation the whole width but the strip")
  eq(vim.o.columns, vim.api.nvim_win_get_width(panel.input_win()), "the input the whole width")
  eq(true, vim.wo[win].winfixbuf, "keeps its buffer")
  eq({}, vim.fn.getjumplist(win)[1], "no jump list")

  vim.api.nvim_win_set_cursor(win, { 6, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return review_header() == "hunk 1/1 · Claude Code"
  end, "<CR> goes to the file")
  ok(vim.api.nvim_get_current_win() ~= win, "in an editor window")
  eq(root .. "/top.lua", vim.api.nvim_buf_get_name(0), "that file")
  local current = vim.api.nvim_get_namespaces()["dev.tree"]
  local function marked()
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, current, 0, -1, { details = true })) do
      if m[4].hl_group == "DevTreeCurrent" then
        return shown()[m[2] + 1]
      end
    end
  end
  eq("   ○ 3 top.lua", marked(), "the current file marked")
  review_step("1DevReviewNext", "hunk 1/1 · Claude Code")
  eq("     ○ 1 f1.lua", marked(), "the tree follows the walk")
  eq(5, vim.api.nvim_win_get_cursor(win)[1], "its cursor too")
  vim.api.nvim_feedkeys(vim.keycode("\\ay"), "x", false)
  wait(function()
    return shown()[5] == "     ✓ 1 f1.lua"
  end, "approved")
  eq(" ▾ ● proj · 2 files left", shown()[1], "the count")
  wait(function()
    return marked() == "       ○ 2 g.lua"
  end, "on to the next file")

  vim.api.nvim_set_current_win(win)
  vim.api.nvim_win_set_cursor(win, { 3, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  eq(
    { " ▾ ● proj · 2 files left", "   ▾ src/", "     ▸ deep/only/", "     ✓ 1 f1.lua", "   ○ 3 top.lua" },
    shown(),
    "closed"
  )
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  eq(6, #shown(), "open again")

  -- A window opened on the left of everything, as neo-tree's is: the panel takes the width back.
  vim.cmd("topleft 20vsplit")
  local side = vim.api.nvim_get_current_win()
  vim.api.nvim_exec_autocmds("WinResized", {})
  eq(beside, vim.api.nvim_win_get_width(conv), "the conversation the whole width again")
  eq(vim.o.columns, vim.api.nvim_win_get_width(panel.input_win()), "the input too")
  vim.api.nvim_win_close(side, true)

  vim.cmd("DevReviewTree")
  ok(not vim.api.nvim_win_is_valid(win), "toggled closed")
  ok(panel.is_open(root), "the panel stays")
  vim.cmd("DevReviewTree")
  win = vim.api.nvim_get_current_win()
  eq(buf, vim.api.nvim_win_get_buf(win), "open again, on the same buffer")
  vim.api.nvim_feedkeys("q", "x", false)
  ok(not vim.api.nvim_win_is_valid(win), "q closes it")
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("silent buffer " .. buf)
  vim.wait(50)
  ok(vim.api.nvim_get_current_buf() ~= buf, "not in an editor window")
  set_review(0)
end)

test("hunks start where git's do, that the daemon attributes", function()
  vim.api.nvim_set_current_win(main_win)
  -- Without git's indent heuristic, the line added is the third.
  local after = "}\n}\n}\n  y\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "}\n}\n  y\n",
      after = after,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    },
  }, e_file, after)
  eq(2, review_step("1DevReviewNext", "hunk 1/1 · Claude Code"), "git's line")
end)

test("the count after approvals is the last one's, whatever order their answers come in", function()
  vim.api.nvim_set_current_win(main_win)
  local after = "e1\nE2\ne3\ne4\ne5\nE6\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\ne5\ne6\n",
      after = after,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 6, count = 1, origin = 0 } },
    },
  }, e_file, after)
  set_review(2)
  local approvals = #received("dev/approve")
  assert(client():request_sync("test/hold", { methods = { "dev/approve" } }, 2000))
  vim.api.nvim_win_set_cursor(0, { 2, 0 })
  vim.api.nvim_feedkeys(vim.keycode("\\aY"), "x", false)
  vim.api.nvim_win_set_cursor(0, { 6, 0 })
  vim.api.nvim_feedkeys(vim.keycode("\\aY"), "x", false)
  wait(function()
    return #received("dev/approve") == approvals + 2
  end, "both approvals sent")
  -- The answer to the second (0 left) comes first, then the first's (1 left).
  assert(client():request_sync("test/flush", {}, 2000))
  vim.wait(100)
  eq(0, dev_client.states[root].review, "the last approval's count")
  vim.cmd("silent edit!")
end)

test("<leader>aD toggles the whole diff of the file against its base, which follows what is typed", function()
  vim.api.nvim_set_current_win(main_win)
  local path = root .. "/src/whole.lua"
  vim.fn.writefile({ "w1", "W2", "w3", "w5" }, path)
  assert(client():request_sync("test/base", { path = "src/whole.lua", base = "w1\nw2\nw3\nw4\nw5\n" }, 2000))
  vim.cmd.edit(path)
  local buf = vim.api.nvim_get_current_buf()
  local dns = vim.api.nvim_create_namespace("dev.diff")
  -- `{ row, "add" }` for a line that is new, `{ row, above, { removed lines } }` for what went.
  local function marks()
    local out = {}
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, dns, 0, -1, { details = true })) do
      local d = m[4]
      if d.line_hl_group then
        out[#out + 1] = { m[2] + 1, "add" }
      else
        local gone = vim.tbl_map(function(l)
          return vim.trim(l[1][1])
        end, d.virt_lines)
        out[#out + 1] = { m[2] + 1, d.virt_lines_above or false, gone }
      end
    end
    return out
  end
  local whole = { { 2, "add" }, { 2, true, { "w2" } }, { 3, false, { "w4" } } }
  vim.api.nvim_feedkeys(vim.keycode("\\aD"), "x", false)
  wait(function()
    return vim.deep_equal(whole, marks())
  end, "the whole diff, viewed or not: " .. vim.inspect(marks()))
  eq({ root = root, path = "src/whole.lua" }, received("dev/pr/baseFile")[1].params)
  -- It follows what is typed, without asking again.
  vim.api.nvim_buf_set_lines(buf, 1, 2, false, { "w2" })
  wait(function()
    return vim.deep_equal({ { 3, false, { "w4" } } }, marks())
  end, "the line put back is no change: " .. vim.inspect(marks()))
  eq(1, #received("dev/pr/baseFile"))
  vim.api.nvim_feedkeys(vim.keycode("\\aD"), "x", false)
  eq({}, marks(), "off")
  vim.cmd("edit!")
  -- A file the branch adds is all new.
  vim.fn.writefile({ "n1" }, root .. "/src/added.lua")
  vim.cmd.edit(root .. "/src/added.lua")
  buf = vim.api.nvim_get_current_buf()
  vim.cmd("DevDiff")
  wait(function()
    return vim.deep_equal({ { 1, "add" } }, marks())
  end, "all of it: " .. vim.inspect(marks()))
  vim.cmd("DevDiff")
  eq({}, marks(), "off")
  vim.cmd.edit(main)
end)

test(":DevReviewDiff! toggles the inline diffs of every hunk of the file, which follow its changes", function()
  vim.api.nvim_set_current_win(main_win)
  local after = "e1\nE2\ne3\ne4\ne6\nE7\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\ne5\ne6\n",
      after = after,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 6, count = 1, origin = 0 } },
    },
  }, e_file, after)
  local buf = vim.api.nvim_get_current_buf()
  local function diffs()
    local added = {}
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(buf, review_ns, 0, -1, { details = true })) do
      if m[4].line_hl_group then
        added[#added + 1] = m[2]
      end
    end
    return {
      vim.tbl_map(function(l)
        return { l[1], l[3] }
      end, virt_lines("DevReviewDelete")),
      added,
    }
  end
  local all = { { { 1, "e2" }, { 4, "e5" } }, { 1, 5 } }
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  vim.cmd("DevReviewDiff!")
  eq(all, diffs(), "every hunk's")
  vim.api.nvim_win_set_cursor(0, { 6, 0 })
  vim.api.nvim_exec_autocmds("CursorMoved", { buf = buf })
  eq(all, diffs(), "kept when the cursor moves")
  vim.api.nvim_win_set_cursor(0, { 2, 0 })
  vim.api.nvim_feedkeys(vim.keycode("\\ad"), "x", false)
  eq({ { { 4, "e5" } }, { 5 } }, diffs(), "<leader>ad hides that one")
  vim.cmd("DevReviewDiff!")
  eq(all, diffs(), "one was hidden: all of them again")
  vim.cmd("DevReviewDiff!")
  eq({ {}, {} }, diffs(), "all shown: all hidden")

  vim.cmd("DevReviewDiff!")
  vim.api.nvim_buf_set_lines(buf, 0, 0, false, { "x0" })
  vim.api.nvim_exec_autocmds("TextChanged", { buf = buf })
  eq({ { { 2, "e2" }, { 5, "e5" } }, { 0, 2, 6 } }, diffs(), "after a change, with the new hunk")
  vim.api.nvim_win_set_cursor(0, { 7, 0 })
  vim.api.nvim_feedkeys(vim.keycode("\\aY"), "x", false)
  eq({ { { 2, "e2" }, { 5, "e5" } }, { 0, 2 } }, diffs(), "an approved hunk's goes")
  vim.cmd("DevReviewDiff!")
  eq({ {}, {} }, diffs(), ":DevReviewDiff!")
  vim.cmd("silent edit!")
  set_review(0)
end)

test("the lines deleted at the end of a file are scrolled into view with their diff", function()
  vim.api.nvim_set_current_win(main_win)
  local kept = {}
  for i = 1, 60 do
    kept[i] = "k" .. i
  end
  local after = table.concat(kept, "\n") .. "\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = after .. "gone1\ngone2\n",
      after = after,
      origins = { rework },
      lines = {},
    },
  }, e_file, after)
  local function hidden()
    local shown = vim.api.nvim_win_text_height(0, { start_row = vim.fn.line("w0") - 1 }).all
    return shown - vim.api.nvim_win_get_height(0)
  end
  vim.api.nvim_win_set_cursor(0, { 60, 0 })
  vim.cmd("normal! zb")
  vim.api.nvim_feedkeys(vim.keycode("\\ad"), "x", false)
  eq(
    { "gone1", "gone2" },
    vim.tbl_map(function(l)
      return l[3]
    end, virt_lines("DevReviewDelete"))
  )
  ok(hidden() <= 0, "under the last line, in the window")
  eq(60, vim.api.nvim_win_get_cursor(0)[1], "the cursor stays")
  vim.cmd("DevReviewDiff!")
  vim.cmd("silent edit!")
  set_review(0)
end)

test("the inline diffs of a file reloaded shorter while hidden are computed again, not drawn at old rows", function()
  vim.api.nvim_set_current_win(main_win)
  local a, b = root .. "/src/ra.lua", root .. "/src/rb.lua"
  local before = "a1\na2\na3\na4\na5\na6\na7\na8\n"
  local after = "a1\na2\na3\na4\na5\na6\na7\nA8\n"
  vim.fn.writefile({ "b1", "B2" }, b)
  new_review({
    {
      path = "src/ra.lua",
      status = "M",
      before = before,
      after = after,
      origins = { rework },
      lines = { { start = 8, count = 1, origin = 0 } },
    },
    {
      path = "src/rb.lua",
      status = "M",
      before = "b1\nb2\n",
      after = "b1\nB2\n",
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    },
  }, a, after)
  local abuf = vim.api.nvim_get_current_buf()
  local function deleted()
    local out = {}
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(abuf, review_ns, 0, -1, { details = true })) do
      for _, chunks in ipairs(m[4].virt_lines or {}) do
        out[#out + 1] = { m[2], vim.trim(chunks[1][1]) }
      end
    end
    return out
  end
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  vim.cmd("DevReviewDiff!")
  eq({ { 7, "a8" } }, deleted(), "the diff of the whole file")
  show(b)
  vim.fn.writefile({ "a1", "A8" }, a)
  vim.cmd.checktime(abuf)
  eq({ "a1", "A8" }, vim.api.nvim_buf_get_lines(abuf, 0, -1, false), "reloaded while hidden")
  local errors = #vim.tbl_filter(function(n)
    return n.level == vim.log.levels.ERROR
  end, notifications)
  vim.cmd("2DevReviewNext")
  wait(function()
    return vim.api.nvim_buf_get_name(0) == b
  end, "the walk on the other file")
  eq(
    { { 1, "a2" }, { 1, "a3" }, { 1, "a4" }, { 1, "a5" }, { 1, "a6" }, { 1, "a7" }, { 1, "a8" } },
    deleted(),
    "computed again against the reloaded text"
  )
  eq(errors, #vim.tbl_filter(function(n)
    return n.level == vim.log.levels.ERROR
  end, notifications), "no error")
  vim.cmd("DevReviewDiff!")
  vim.api.nvim_buf_delete(abuf, { force = true })
  set_review(0)
end)

test("a subagent's task in the header is cut to what fits in the bar, at most 60 cells", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("only")
  local task = ("a long task that goes on "):rep(6)
  local text = "e1\n" .. ("x"):rep(10) .. "\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\n",
      after = text,
      origins = { vim.tbl_extend("force", bison, { subagent = { id = "task-1", name = "lucky-bison", task = task } }) },
      lines = { { start = 2, count = 1, origin = 0 } },
    },
  }, e_file, text)
  local prefix = "hunk 1/1 · lucky-bison · "
  local function task_shown()
    local header = review_header()
    ok(vim.startswith(header, prefix), "header: " .. header)
    return header:sub(#prefix + 1)
  end
  vim.cmd("1DevReviewNext")
  local room = vim.api.nvim_win_get_width(main_win) - 2 - vim.api.nvim_strwidth(prefix)
  ok(room > 20 and room < 60, "a window where it matters: " .. room)
  eq(room, vim.api.nvim_strwidth(task_shown()), "fits in the bar")
  ok(vim.endswith(task_shown(), "…"), "cut: " .. task_shown())
  vim.cmd("vsplit")
  vim.cmd("vertical resize 40")
  vim.cmd("1DevReviewNext")
  eq(20, vim.api.nvim_strwidth(task_shown()), "no shorter than 20 cells")
  vim.cmd("close")
  vim.api.nvim_set_current_win(main_win)
end)

test("review origins name the session that made the edit but for main, and its subagent", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("silent only")
  local text = "e1\nE2\ne3\nE4\n"
  local oak_agent = { author = "agent", agent = "Claude Code", turn = 2, tool = "t9", session = "oak" }
  local oak_bison = vim.tbl_extend("force", bison, { session = "oak" })
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\n",
      after = text,
      origins = { oak_agent, oak_bison },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 4, count = 1, origin = 1 } },
    },
  }, e_file, text)
  vim.cmd("1DevReviewNext")
  local header = review_header()
  ok(vim.endswith(header, " · oak"), "the session, not the agent: " .. header)
  vim.cmd("DevReviewHunk")
  header = review_header()
  ok(header:find(" · oak/lucky-bison · map the review code", 1, true), "session/subagent: " .. header)
  local before = #notifications
  vim.cmd("DevReviewOrigin")
  eq("dev: review: session oak that made it is gone", messages()[#messages()], "a session this context lacks")
  eq(before + 1, #notifications, "one line")
  set_review(0)
end)

test("the review list is fzf-lua's when it is installed, the file previewed at the hunk", function()
  local nbsp = "\u{2002}"
  local shown
  package.loaded["fzf-lua"] = {
    utils = { nbsp = nbsp },
    fzf_exec = function(lines, opts)
      shown = { lines = lines, opts = opts }
    end,
  }
  local first = "e1\nE2\ne3\ne4\nE5\ne6\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\ne5\ne6\n",
      after = first,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 5, count = 1, origin = 0 } },
    },
  }, e_file, first)
  vim.cmd("DevReviewList")
  package.loaded["fzf-lua"] = nil
  ok(shown, "fzf-lua")
  eq({
    e_file .. ":2:" .. nbsp .. " " .. nbsp .. "1 " .. nbsp .. "src/e.lua " .. nbsp .. "+2 -2  2 hunks  Claude Code",
  }, shown.lines, "the place for the previewer, then what fzf shows")
  -- What fzf-lua's previewer and actions read of an entry (path.entry_to_file).
  local path, line = shown.lines[1]:match("^(.-):(%d+):")
  eq({ e_file, "2" }, { path, line }, "the place: the first hunk")
  eq("builtin", shown.opts.previewer, "the builtin previewer")
  eq(
    { ["--delimiter"] = nbsp, ["--with-nth"] = "2..", ["--nth"] = "2,3", ["--tiebreak"] = "index", ["--multi"] = false },
    shown.opts.fzf_opts,
    "fzf shows the mark, the number and the path, and matches the number and the path"
  )

  -- From the panel, over a permission prompt.
  local permission = require("dev.permission")
  local real, asked = vim.ui.select, {}
  vim.ui.select = function(items, opts, cb)
    asked[#asked + 1] = { items = items, opts = opts, cb = cb }
  end
  permission.push({ root = root, id = "pz", title = "Behind", options = { { id = "allow", name = "Allow once" } } })
  wait(function()
    return #asked == 1
  end, "prompted")
  panel.open(root)
  vim.api.nvim_set_current_win(panel.input_win())
  package.loaded["fzf-lua"] = {
    utils = { nbsp = nbsp },
    fzf_exec = function(lines, opts)
      shown = { lines = lines, opts = opts }
    end,
    -- The key pressed, then the lines picked.
    actions = {
      act = function(selected, o)
        if selected[1] == "enter" then
          o.actions.default(vim.list_slice(selected, 2), o)
        end
      end,
    },
  }
  vim.cmd("DevReviewList")
  package.loaded["fzf-lua"] = nil
  shown.opts.fn_selected({ "enter", shown.lines[1] }, shown.opts)
  wait(function()
    return review_header() ~= nil
  end, "jump")
  eq("hunk 1/2 · Claude Code", review_header(), "picked")
  eq(main_win, vim.api.nvim_get_current_win(), "in the editor window")
  eq({ 2, 0 }, vim.api.nvim_win_get_cursor(0), "on its first hunk")
  vim.wait(50)
  eq(1, #asked, "not while the cursor moves on")
  wait(function()
    return #asked == 2
  end, "the permission asked again once the user paused")
  eq("dev: Behind", asked[2].opts.prompt, "the same request")
  asked[2].cb(asked[2].items[1])
  vim.ui.select = real
  vim.cmd.edit(main)
end)

test("a jump fetches the file it goes to and the few after it, not every file first", function()
  vim.api.nvim_set_current_win(main_win)
  local files = {}
  for i = 1, 4 do
    local path = ("src/g%d.lua"):format(i)
    vim.fn.writefile({ "a", "B" }, root .. "/" .. path)
    files[i] = {
      path = path,
      status = "M",
      before = "a\nb\n",
      after = "a\nB\n",
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    }
  end
  assert(client():request_sync("test/review", { files = files }, 2000))
  vim.cmd.edit(main)
  set_review(4, 4)
  wait(function()
    return dev.status() == "OpenCode idle · 4 files to review"
  end, "counted from the list alone")
  local function asked()
    return vim.tbl_map(function(m)
      return m.params.path
    end, received("dev/reviewFile"))
  end
  local before = #asked()
  local ahead = review.AHEAD
  review.AHEAD = 1
  review.restart()
  review_step("1DevReviewNext", "hunk 1/1 · Claude Code")
  eq({ "src/g1.lua", "src/g2.lua" }, vim.list_slice(asked(), before + 1), "that file, then one ahead")
  review_step("DevReviewNext", "hunk 1/1 · Claude Code")
  wait(function()
    return #asked() == before + 3
  end, "the next one ahead")
  eq("src/g3.lua", asked()[before + 3], "the next one ahead")
  review.AHEAD = ahead
end)

test("the first <leader>n of a walk goes to file 1, wherever the cursor is", function()
  review.restart()
  vim.cmd.edit(root .. "/src/g3.lua")
  review_step("DevReviewNext", "hunk 1/1 · Claude Code")
  eq(root .. "/src/g1.lua", vim.api.nvim_buf_get_name(0), "file 1")
  vim.cmd.edit(root .. "/src/g3.lua")
  review_step("DevReviewNext", "hunk 1/1 · Claude Code")
  eq(root .. "/src/g4.lua", vim.api.nvim_buf_get_name(0), "once walking, the next file")
  set_review(0)
end)

local c1 =
  { author = "commit", sha = "a1b2c3d4e5f60718293a4b5c6d7e8f9012345678", title = "fix the parser", who = "Ada" }
local c2 =
  { author = "commit", sha = "9f8e7d6c5b4a39281706f5e4d3c2b1a098765432", title = "add the feature", who = "Bob" }
local p1, p2 = root .. "/src/p1.lua", root .. "/src/p2.lua"

--- Makes the fake daemon list `contexts` (`{ path, repo, branch, number?, base? }`), and waits
--- for the plugin to know them.
local function as_context(...)
  local contexts = { ... }
  local f = assert(io.open(vim.env.DEV_FAKE_PR, "w"))
  f:write(vim.json.encode({ contexts = contexts, prs = {}, threads = {}, pending = {}, next = 0 }))
  f:close()
  local context = require("dev.pr.context")
  local loaded = false
  context.load(function()
    loaded = true
  end)
  wait(function()
    return loaded
  end, "the contexts")
end

--- Makes the review of `source` (`changes` or `pr`) of the root the one in use, as `<CR>` in the
--- review tree does.
local function pick(source)
  local r = require("dev.review")
  for _, node in ipairs(r.nodes(root)) do
    if node.source == source then
      return r.select_node(node)
    end
  end
  error("no review " .. source)
end

--- The line of the review tree of the review in use, nil while the tree is closed.
local function active_line()
  local buf = vim.fn.bufnr("dev://review-tree")
  if buf < 0 or #vim.fn.win_findbuf(buf) == 0 then
    return nil
  end
  for _, l in ipairs(vim.api.nvim_buf_get_lines(buf, 0, -1, false)) do
    if l:find("●", 1, true) then
      return l
    end
  end
end

test("outside a PR or branch context the review tree lists the agent's changes alone", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(e_file)
  local before = #received("dev/pr/review")
  eq(
    { "changes" },
    vim.tbl_map(function(n)
      return n.source
    end, require("dev.review").nodes(root))
  )
  eq(before, #received("dev/pr/review"), "nothing asked")
  ok(not dev.status():find("PR", 1, true), "the changes: " .. dev.status())
  eq("", vim.fn.maparg("<leader>av", "n"), "no walk toggle")
end)

test("in a PR context the keys walk the agent's changes when it has some, else the PR's diff, until a pick", function()
  local review = require("dev.review")
  vim.api.nvim_set_current_win(main_win)
  vim.fn.writefile({ "p1", "P2", "p3", "p4", "P5" }, p1)
  vim.fn.writefile({ "n1", "n2" }, p2)
  local pr_files = {
    {
      path = "src/p1.lua",
      status = "M",
      before = "p1\np2\np3\np4\np5\n",
      after = "p1\nP2\np3\np4\nP5\n",
      origins = { c1, { author = "user" } },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 5, count = 1, origin = 1 } },
    },
    {
      path = "src/p2.lua",
      status = "A",
      before = vim.NIL,
      after = "n1\nn2\n",
      origins = { c2 },
      lines = { { start = 1, count = 2, origin = 0 } },
    },
  }
  assert(client():request_sync("test/pr", { number = 12, files = pr_files }, 2000))
  assert(client():request_sync("test/review", { files = {} }, 2000))
  set_review(0)
  as_context({ path = root, repo = "acme/widget", branch = "feature", number = 12, base = "main" })
  review.refresh(root)
  vim.cmd.edit(main)
  wait(function()
    return dev.status():find("PR #12: 2 files to review", 1, true) ~= nil
  end, "the agent has nothing: the PR's diff, in the bar: " .. dev.status())

  -- A new editor session for the tree: it opens with the GitHub walk too.
  require("dev.tree").close()
  package.loaded["dev.tree"] = nil
  review_step("DevReviewNext", "hunk 1/2 · a1b2c3d fix the parser")
  eq(p1, vim.api.nvim_buf_get_name(0), "the PR's first file")
  wait(function()
    return active_line() == " ▾ ● #12 · 0 of 2 viewed"
  end, "the tree opened on the PR's walk: " .. tostring(active_line()))
  eq("", vim.bo.buftype, "the cursor stays in the file")

  -- The agent changed something: its walk.
  local after = "e1\nE2\ne3\ne4\ne5\nE6\n"
  local changes = {
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\ne5\ne6\n",
      after = after,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 6, count = 1, origin = 0 } },
    },
  }
  set_review(2, 1)
  new_review(changes, e_file, after)
  review_step("1DevReviewNext", "hunk 1/2 · Claude Code")
  wait(function()
    return active_line() == " ▾ ● proj · 1 file left"
  end, "the tree follows: " .. tostring(active_line()))

  -- A pick sticks, whatever the agent has.
  pick("pr")
  review.refresh(root)
  wait(function()
    return dev.status():find("PR #12", 1, true) ~= nil
  end, "picked: the PR's diff although the agent has changes")
  notifications = {}
  assert(client():request_sync("test/pr", { number = 12, files = {} }, 2000))
  review.refresh(root)
  vim.wait(100)
  vim.cmd("DevReviewNext")
  wait(function()
    return #messages() > 0
  end, "the message")
  wait(function()
    return vim.tbl_contains(
      messages(),
      "dev: PR #12: nothing to review · 1 file in the agent's changes (pick it in the review tree, <leader>af)"
    )
  end, "the other walk named: " .. table.concat(messages(), " | "))

  pick("changes")
  assert(client():request_sync("test/pr", { number = 12, files = pr_files }, 2000))
  assert(client():request_sync("test/review", { files = {} }, 2000))
  set_review(0)
  review.refresh(root)
  vim.wait(100)
  ok(not dev.status():find("PR", 1, true), "picked: the agent's walk although it has nothing: " .. dev.status())
  notifications = {}
  vim.cmd("DevReviewNext")
  wait(function()
    return #messages() > 0
  end, "the message")
  eq(
    { "dev: nothing to review · 2 files in PR #12 (pick it in the review tree, <leader>af)" },
    messages(),
    "and the reverse"
  )
  require("dev.tree").close()
  vim.cmd.edit(main)
end)

test("in a PR context the GitHub walk is a second walk: its own numbers, commits as origins, files viewed", function()
  vim.api.nvim_set_current_win(main_win)
  as_context({ path = root, repo = "acme/widget", branch = "feature", number = 12, base = "main" })
  -- The changes, walked first.
  local after = "e1\nE2\ne3\ne4\ne5\nE6\n"
  new_review({
    {
      path = "src/e.lua",
      status = "M",
      before = "e1\ne2\ne3\ne4\ne5\ne6\n",
      after = after,
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 6, count = 1, origin = 0 } },
    },
  }, e_file, after)
  review_step("1DevReviewNext", "hunk 1/2 · Claude Code")

  vim.fn.writefile({ "p1", "P2", "p3", "p4", "P5" }, p1)
  vim.fn.writefile({ "n1", "n2" }, p2)
  local files = {
    {
      path = "src/p1.lua",
      status = "M",
      before = "p1\np2\np3\np4\np5\n",
      after = "p1\nP2\np3\np4\nP5\n",
      origins = { c1, { author = "user" } },
      lines = { { start = 2, count = 1, origin = 0 }, { start = 5, count = 1, origin = 1 } },
    },
    {
      path = "src/p2.lua",
      status = "A",
      before = vim.NIL,
      after = "n1\nn2\n",
      origins = { c2 },
      lines = { { start = 1, count = 2, origin = 0 } },
    },
  }
  assert(client():request_sync("test/pr", { number = 12, files = files }, 2000))
  pick("pr")
  local pr_reviews = #received("dev/pr/review")
  review_step("1DevReviewNext", "hunk 1/2 · a1b2c3d fix the parser")
  eq(p1, vim.api.nvim_buf_get_name(0), "p1")
  eq(pr_reviews, #received("dev/pr/review"), "the list asked when switching, once")
  eq({ root = root, path = "src/p1.lua" }, received("dev/pr/reviewFile")[1].params, "file params")
  eq("OpenCode idle · PR #12 · 1/2", dev.status(), "where the walk is")
  review_step("DevReviewHunk", "hunk 2/2 · you")
  notifications = {}
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  eq({ "dev: PR #12: this change is not committed" }, messages(), "the user's own")

  -- Viewed: the next file.
  vim.api.nvim_feedkeys(vim.keycode("\\ay"), "x", false)
  wait(function()
    return review_header() == "hunk 1/1 · 9f8e7d6 add the feature"
  end, "viewed: the next file")
  local viewed = received("dev/pr/approve")
  eq(
    { { root = root, files = { { path = "src/p1.lua", content = "p1\nP2\np3\np4\nP5\n" } } } },
    vim.tbl_map(function(m)
      return m.params
    end, viewed),
    "marked viewed"
  )
  eq(0, #vim.tbl_filter(function(m)
    return m.params.path == "src/p1.lua"
  end, received("dev/approve")), "not approved as a change")
  selects.review, selects.review_shown = 2, nil
  vim.cmd("DevReviewList")
  wait(function()
    return selects.review_shown ~= nil
  end, "the list")
  eq({
    "✓ 1  src/p1.lua  viewed",
    "  2  src/p2.lua  +2 -0  1 hunk  9f8e7d6 add the feature",
  }, selects.review_shown, "the commits of each file, viewed checked")

  -- The commit, read from git.
  local system, ran = vim.system, nil
  vim.system = function(cmd, opts, cb)
    ran = { cmd = cmd, cwd = opts.cwd }
    cb({ code = 0, stdout = "commit 9f8e7d6\n\n    add the feature\n\n+n1\n+n2\n", stderr = "" })
    return {}
  end
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  vim.api.nvim_feedkeys(vim.keycode("\\aj"), "x", false)
  vim.system = system
  eq({ cmd = { "git", "show", "--stat", "--patch", c2.sha, "--", "src/p2.lua" }, cwd = root }, ran, "git show")
  local float
  wait(function()
    float = vim.api.nvim_get_current_win()
    return vim.api.nvim_win_get_config(float).relative ~= ""
  end, "the commit in a float")
  local fbuf = vim.api.nvim_win_get_buf(float)
  eq("diff", vim.bo[fbuf].filetype, "diff filetype")
  eq({ "commit 9f8e7d6", "", "    add the feature", "", "+n1", "+n2" }, vim.api.nvim_buf_get_lines(fbuf, 0, -1, false))
  vim.api.nvim_feedkeys("q", "x", false)
  ok(not vim.api.nvim_win_is_valid(float), "q closes it")

  selects.confirm = "no"
  vim.cmd("DevReviewApproveAll")
  eq({ "dev: mark all 1 file of PR #12 viewed?", { "yes", "no" } }, selects.confirm_shown, "asked, in its words")

  -- Each source keeps its walk.
  pick("changes")
  eq(nil, review_header(), "the PR's header gone")
  vim.cmd.edit(e_file)
  eq("OpenCode idle · review 1/1", dev.status(), "the changes' walk")
  review_step("DevReviewHunk", "hunk 2/2 · Claude Code")
  pick("pr")
  vim.cmd.edit(p2)
  eq("OpenCode idle · PR #12 · 2/2", dev.status(), "the PR's walk, where it was")
  review_step("1DevReviewNext", "PR #12 · 1/2 · viewed")
end)

test("the review tree lists every review, marks the one in use and makes another one in use", function()
  local tree = require("dev.tree")
  vim.cmd.edit(e_file)
  pick("pr")
  tree.open()
  local buf = vim.fn.bufnr("dev://review-tree")
  local function shown()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  wait(function()
    return active_line() == " ▾ ● #12 · 1 of 2 viewed"
  end, "the GitHub walk in use: " .. vim.inspect(shown()))
  eq(" ▸ proj · 1 file left", shown()[1], "the agent's changes, closed")
  -- <CR> on a file of the agent's changes: their walk is the one in use.
  vim.api.nvim_win_set_cursor(0, { 1, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return shown()[2] == "   ○ 1 e.lua" or shown()[3] == "     ○ 1 e.lua"
  end, "its files: " .. vim.inspect(shown()))
  local row
  for i, l in ipairs(shown()) do
    if l:find("e.lua", 1, true) then
      row = i
    end
  end
  vim.api.nvim_win_set_cursor(0, { row, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return active_line() ~= nil and active_line():find("proj", 1, true) ~= nil
  end, "the agent walk in use: " .. vim.inspect(shown()))
  eq(e_file, vim.api.nvim_buf_get_name(0), "the file")
  tree.close()
  pick("pr")
  -- Everything viewed: the bar still names the walk.
  assert(client():request_sync("test/pr", { number = 12, files = {}, viewed = { "src/p1.lua", "src/p2.lua" } }, 2000))
  vim.cmd("DevReviewRestart")
  require("dev.review").refresh(root)
  vim.cmd.edit(main)
  wait(function()
    return dev.status():find("PR #12: every file viewed", 1, true) ~= nil
  end, "the walk named with nothing left: " .. dev.status())
  -- The files viewed before this walk are in it, checked: counted, and there to take back.
  local rv = require("dev.review")
  local node = vim.iter(rv.nodes(root)):find(function(n)
    return n.source == "pr"
  end)
  rv.expand(node)
  wait(function()
    return vim.deep_equal({ 0, 2 }, { rv.node_counts(node) })
  end, "none left of the two viewed: " .. vim.inspect({ rv.node_counts(node) }))
  eq(
    { "viewed", "viewed" },
    vim.tbl_map(function(slot)
      return slot.done
    end, rv.node_walk(node).slots),
    "listed as viewed"
  )
  -- The tree is deleted: one made in its directory later, for another PR, has none of that.
  rv.trees_left({ root })
  eq(nil, rv.node_walk(node), "no walk kept")
  eq(nil, select(2, rv.node_counts(node)), "nor its count of files viewed")
  pick("changes")
  pick("pr")
  -- A branch context: its walk is the branch against its base.
  as_context({ path = root, repo = "acme/widget", branch = "feat", base = "main" })
  eq("feat → main", require("dev.pr.context").walk_name(root))
  -- No longer a context: the agent walk.
  as_context()
  wait(function()
    return not dev.status():find("PR", 1, true)
  end, "the agent walk: " .. dev.status())
end)

test("the review tree approves the files of a line or a selection, and takes an approval back", function()
  local tree = require("dev.tree")
  vim.api.nvim_set_current_win(main_win)
  local files = {}
  for i, path in ipairs({ "src/t1.lua", "src/t2.lua", "top2.lua" }) do
    vim.fn.writefile({ "a", "B" .. i }, root .. "/" .. path)
    files[i] = {
      path = path,
      status = "M",
      before = "a\nb\n",
      after = ("a\nB%d\n"):format(i),
      origins = { rework },
      lines = { { start = 2, count = 1, origin = 0 } },
    }
  end
  new_review(files, root .. "/src/t1.lua", "a\nB1\n")
  set_review(3, 3)
  tree.open()
  local win = vim.api.nvim_get_current_win()
  local buf = vim.api.nvim_win_get_buf(win)
  local function shown()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  local function row(text)
    for i, l in ipairs(shown()) do
      if l:find(text, 1, true) then
        return i
      end
    end
  end
  wait(function()
    return row("top2.lua") ~= nil
  end, "the files: " .. vim.inspect(shown()))
  eq("dev: approve the file, directory or review on the line", vim.fn.maparg("a", "n", false, true).desc, "a")
  eq(
    "dev: take back the approval of the file, directory or review on the line",
    vim.fn.maparg("u", "n", false, true).desc,
    "u"
  )
  local approvals = #received("dev/approve")
  notifications = {}
  vim.api.nvim_win_set_cursor(win, { row("src/"), 0 })
  vim.api.nvim_feedkeys("a", "x", false)
  wait(function()
    return #received("dev/approve") == approvals + 1
  end, "one request")
  eq({
    { path = "src/t1.lua", content = "a\nB1\n" },
    { path = "src/t2.lua", content = "a\nB2\n" },
  }, received("dev/approve")[approvals + 1].params.files, "the files of the directory")
  eq({ "dev: approved 2 files" }, messages(), "said in one line")
  wait(function()
    return shown()[row("t1.lua")]:find("✓", 1, true) ~= nil
  end, "checked, still listed")
  -- A selection of lines.
  vim.api.nvim_win_set_cursor(win, { row("t1.lua"), 0 })
  notifications = {}
  vim.api.nvim_feedkeys("Vju", "x", false)
  wait(function()
    return #received("dev/unapprove") > 0
  end, "taken back")
  eq({ "src/t1.lua", "src/t2.lua" }, received("dev/unapprove")[1].params.files, "both, in one request")
  wait(function()
    return #messages() > 0
  end, "said")
  eq({ "dev: took back the approval of 2 files" }, messages(), "in one line")
  wait(function()
    return shown()[row("t1.lua")]:find("○", 1, true) ~= nil
  end, "waiting again, under its number: " .. vim.inspect(shown()))
  -- From a walk: <leader>ax on the file.
  review_step("1DevReviewNext", "hunk 1/1 · Claude Code")
  vim.api.nvim_feedkeys(vim.keycode("\\ay"), "x", false)
  wait(function()
    return #received("dev/approve") == approvals + 2
  end, "approved in the walk")
  vim.cmd.edit(root .. "/src/t1.lua")
  notifications = {}
  vim.api.nvim_feedkeys(vim.keycode("\\ax"), "x", false)
  wait(function()
    return #received("dev/unapprove") == 2
  end, "<leader>ax")
  eq({ "src/t1.lua" }, received("dev/unapprove")[2].params.files, "the file")
  tree.close()
  set_review(0)
end)

test("opening and closing the review tree leaves the panel as it is, the strip and a side window open", function()
  local tree = require("dev.tree")
  vim.api.nvim_set_current_win(main_win)
  panel.open(root)
  require("dev.agents").set(true)
  local function layout()
    local p = {}
    for _, w in ipairs({ panel.conv_of(panel.input_win()), panel.input_win() }) do
      p[#p + 1] = { w, vim.api.nvim_win_get_width(w), vim.api.nvim_win_get_height(w) }
    end
    return p
  end
  local before = layout()
  for _ = 1, 2 do
    vim.api.nvim_feedkeys(vim.keycode("\\af"), "x", false)
    ok(tree.is_open(), "open")
    eq(before, layout(), "the panel as it was, open")
    vim.cmd.wincmd("p")
    vim.api.nvim_feedkeys(vim.keycode("\\af"), "x", false)
    ok(not tree.is_open(), "closed")
    eq(before, layout(), "the panel as it was, closed")
  end
  -- A window on the left of everything, as neo-tree's.
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("topleft 20vsplit")
  local side = vim.api.nvim_get_current_win()
  vim.api.nvim_exec_autocmds("WinResized", {})
  vim.api.nvim_set_current_win(main_win)
  before = layout()
  vim.api.nvim_feedkeys(vim.keycode("\\af"), "x", false)
  ok(tree.is_open() and panel.is_open(root), "open, the panel too")
  vim.cmd.wincmd("p")
  vim.api.nvim_feedkeys(vim.keycode("\\af"), "x", false)
  ok(panel.is_open(root), "the panel stays")
  eq(vim.o.columns, vim.api.nvim_win_get_width(panel.input_win()), "the whole width")
  vim.api.nvim_win_close(side, true)
end)

test("the folded attachment shows at once, under markdown's conceal, with no filler row", function()
  vim.o.conceallevel = 2
  vim.api.nvim_set_current_win(main_win)
  panel.open(root)
  local buf = input.buf(root)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  local block = { "```diff", "--- a/src/a.lua", "+++ b/src/a.lua", "@@ -8,7 +8,7 @@" }
  for i = 1, 8 do
    block[#block + 1] = "+line " .. i
  end
  block[#block + 1] = "```"
  local win = panel.input_win()
  vim.treesitter.start(buf, "markdown")
  vim.api.nvim_set_current_win(win)
  local last = input.append(root, block)
  vim.api.nvim_win_set_cursor(win, { last, 0 })
  vim.cmd.redraw()
  eq(0, vim.wo[win].conceallevel, "nothing concealed in the input")
  local pos = vim.fn.win_screenpos(win)
  local rows = {}
  for r = pos[1], pos[1] + vim.api.nvim_win_get_height(win) - 1 do
    local line = {}
    for c = pos[2], pos[2] + 30 do
      line[#line + 1] = vim.fn.screenstring(r, c)
    end
    rows[#rows + 1] = vim.trim(table.concat(line))
  end
  ok(vim.tbl_contains(rows, "❯ [a.lua hunk L8-14]"), "the fold line at once: " .. vim.inspect(rows))
  ok(not vim.iter(rows):any(function(r)
    return r:match("^%-%-%-") ~= nil
  end), "no filler row: " .. vim.inspect(rows))
  eq({ last, 0 }, vim.api.nvim_win_get_cursor(win), "the cursor on the line after")
  vim.treesitter.stop(buf)
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, {})
  vim.o.conceallevel = 0
  vim.api.nvim_set_current_win(main_win)
end)

test("every dev key says what it does; <leader>a is a group in which-key when it is installed", function()
  for _, mode in ipairs({ "n", "x" }) do
    for _, m in ipairs(vim.api.nvim_get_keymap(mode)) do
      if (m.desc or ""):match("^dev") or m.lhs:match("^\\a") then
        ok((m.desc or ""):match("^dev: %S"), ("%s %s has a desc: %s"):format(mode, m.lhs, tostring(m.desc)))
      end
    end
  end
  local bufs = { input.buf(root), activity.buf(root), vim.fn.bufnr("dev://review-tree") }
  for _, b in ipairs(bufs) do
    if b > 0 then
      for _, m in ipairs(vim.api.nvim_buf_get_keymap(b, "n")) do
        ok((m.desc or ""):match("^dev: %S"), ("%s in %s has a desc"):format(m.lhs, vim.api.nvim_buf_get_name(b)))
      end
    end
  end
  local added
  package.loaded["which-key"] = {
    add = function(spec)
      added = spec
    end,
  }
  dev.which_key()
  eq({ { "<leader>a", group = "dev", mode = { "n", "x" } } }, added)
  package.loaded["which-key"] = nil
end)

test("the landing page: centred, what fits, out of the buffer and jump lists, gone once a buffer opens", function()
  local landing = require("dev.landing")
  eq(true, dev.opts.landing, "on by default")
  eq(false, landing.wanted(), "not without a UI, nor with buffers open")
  local recent = { { label = "acme/widget#12" }, { label = "acme/gadget:fix-login" } }
  for _, width in ipairs({ 20, 40, 60, 80, 100, 120, 160, 200, 260 }) do
    for _, height in ipairs({ 1, 5, 10, 16, 22, 23, 30, 40, 60 }) do
      local shown = landing.render(width, height, recent)
      eq(height, #shown, ("%dx%d: as many lines as the window"):format(width, height))
      for _, l in ipairs(shown) do
        ok(vim.api.nvim_strwidth(l) <= width, ("%dx%d: %s"):format(width, height, l))
      end
    end
  end
  --- The row and column of the middle of the title, 0-based.
  local function centre(shown, needle)
    for i, l in ipairs(shown) do
      local col = l:find(needle, 1, true)
      if col then
        return i - 1, col - 1
      end
    end
  end
  local function find(shown, needle)
    return (centre(shown, needle))
  end
  local big = landing.render(200, 48, recent)
  local text = table.concat(big, "\n")
  ok(text:find("(_)=u", 1, true) and text:find("_|_|_", 1, true), "large: the dad, his hat and his pipe")
  ok(text:find("acme/widget#12", 1, true), "large: the recent contexts")
  local first, last = find(big, "/_\\"), find(big, "|___/  ( )")
  eq(math.floor((48 - 5) / 2), first - 1, "the big title dead centre, vertically")
  ok(find(big, "(_)=u") < first and find(big, "pick a workspace") > last, "the dad above it, the keys under it")
  local _, dad_col = centre(big, "|     (_)=u")
  local _, title_col = centre(big, "/_/ \\_\\")
  eq(title_col, dad_col, "the dad at its left")
  -- The door opens down: its far edge goes below the foot of the frame.
  local foot = find(big, "|_______________|")
  ok(big[foot + 2]:find("\\   |", 1, true), "the door below the frame's foot")
  local small = landing.render(80, 23, nil)
  local row, col = centre(small, landing.TITLE)
  eq({ 11, 30 }, { row, col }, "80x23: the title as text, dead centre")
  ok(find(small, "(_)=u") < row and find(small, "pick a workspace") > row, "80x23: the small dad above, the keys under")
  local short = landing.render(80, 16, nil)
  ok(not find(short, "(_)=u") and find(short, "pick a workspace"), "80x16: the dad goes first")
  local tiny = landing.render(60, 5, nil)
  ok(not find(tiny, "pick a workspace") and find(tiny, landing.TITLE), "60x5: the title alone")

  vim.cmd("tabnew")
  local win, empty = vim.api.nvim_get_current_win(), vim.api.nvim_get_current_buf()
  local contexts = #received("dev/contexts")
  landing.show()
  local buf = vim.api.nvim_get_current_buf()
  ok(landing.is_open(), "shown")
  eq(false, vim.bo[buf].buflisted, "not in the buffer list")
  eq("nofile", vim.bo[buf].buftype, "no file")
  eq(false, vim.api.nvim_buf_is_valid(empty), "the empty buffer behind it is gone")
  eq(false, vim.wo[win].wrap, "no wrap")
  local shown = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  for _, l in ipairs(shown) do
    ok(vim.api.nvim_strwidth(l) <= vim.api.nvim_win_get_width(win), "fits: " .. l)
  end
  ok(#shown <= vim.api.nvim_win_get_height(win), "no more lines than the window")
  local all = table.concat(shown, "\n")
  ok(all:find(landing.TITLE, 1, true) or all:find("/_\\", 1, true), "the title")
  ok(vim.fn.maparg("p", "n", false, true).buffer == 1, "p for the picker")
  wait(function()
    return #received("dev/contexts") > contexts
  end, "the contexts asked once shown")

  -- Not a file (the panel, a scratch buffer) beside it: the page stays.
  vim.cmd("new")
  vim.bo.buftype, vim.bo.bufhidden = "nofile", "wipe"
  vim.wait(50)
  ok(landing.is_open(), "still there beside a buffer that is no file")
  vim.cmd("close")

  vim.cmd.edit(vim.fn.fnameescape(main))
  wait(function()
    return not landing.is_open()
  end, "gone")
  eq(false, vim.api.nvim_buf_is_valid(buf), "wiped")
  for _, j in ipairs(vim.fn.getjumplist()[1]) do
    ok(j.bufnr ~= buf, "not in the jump list")
  end
  eq(
    nil,
    vim.iter(vim.fn.getbufinfo({ buflisted = 1 })):find(function(b)
      return b.name == "" and b.bufnr > buf
    end),
    "no empty buffer left listed"
  )

  -- A file opened in another window: the page goes with its window.
  vim.cmd("enew")
  landing.show()
  buf = vim.api.nvim_get_current_buf()
  vim.cmd("split " .. vim.fn.fnameescape(main))
  wait(function()
    return not landing.is_open()
  end, "gone with a split")
  eq(false, vim.api.nvim_buf_is_valid(buf), "wiped")
  ok(not vim.api.nvim_win_is_valid(win), "its window is closed: the file has its own")
  vim.cmd("tabclose")
end)

test("a workspace of a peer: picked, its conversation shows and the editor's commands act on it", function()
  local peers = require("dev.peers")
  eq({ "home", "/srv/proj" }, { peers.parse("dev://home/srv/proj") })
  eq(nil, (peers.parse(root)), "a local one is none")
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(vim.fn.fnameescape(main))
  local remote = "dev://home/srv/proj"
  selects.session = function(items)
    return items[1]
  end
  vim.cmd("DevPeer")
  wait(function()
    return dev_client.pinned == remote and panel.is_open(remote)
  end, "its panel: " .. vim.inspect(selects.session_shown))
  eq({ "home  proj  /srv/proj  idle", "home  new workspace…" }, selects.session_shown.items, "the peer's workspaces")
  vim.api.nvim_set_current_win(main_win)
  eq(remote, dev_client.root(), "the commands of a file buffer act there")
  eq(root, dev_client.home(dev_client.tree()), "its files are here")
  vim.cmd("DevPeer!")
  eq(nil, dev_client.pinned)
  eq(root, dev_client.root(), "back")
  ok(panel.is_open(root), "the panel shows the local workspace again")
  -- A new workspace there: its name, then its directory, made there if need be.
  selects.session = function(items)
    return items[2]
  end
  local ui_input, asked = vim.ui.input, {}
  vim.ui.input = function(opts, cb)
    asked[#asked + 1] = { opts.prompt, opts.default }
    cb(opts.default or "tools")
  end
  vim.cmd("DevPeer")
  wait(function()
    return dev_client.pinned == "dev://home/home/me/Documents/work/tools"
  end, "in the workspace made: " .. tostring(dev_client.pinned))
  vim.ui.input = ui_input
  eq({
    { "dev: name of the new workspace on home: " },
    { "dev: its directory on home, or owner/name@branch to clone there: ", "~/Documents/work/tools" },
  }, asked)
  local made = received("dev/workspace/create")
  eq({ host = "home", name = "tools", adopt = "~/Documents/work/tools", make = true }, made[#made].params)
  vim.cmd("DevPeer!")
  -- Or a branch of a repository, cloned there.
  vim.ui.input = function(opts, cb)
    cb(opts.default and "acme/gadget@fix-it" or "gadget")
  end
  vim.cmd("DevPeer")
  wait(function()
    return dev_client.pinned == "dev://home/home/me/.local/share/dev/workspaces/gadget"
  end, "in the workspace cloned: " .. tostring(dev_client.pinned))
  vim.ui.input = ui_input
  made = received("dev/workspace/create")
  eq({ host = "home", name = "gadget", repo = "acme/gadget", branch = "fix-it" }, made[#made].params)
  vim.cmd("DevPeer!")
  selects.session = nil
end)

test("a file of a peer's workspace is read and written through the daemon, and reviewed there", function()
  local files = require("dev.files")
  local remote = "dev://home/srv/proj"
  ok(files.is(remote .. "/notes.md") and not files.is("dev://activity" .. root) and not files.is(main))
  vim.api.nvim_set_current_win(main_win)
  require("dev.peers").open(remote)
  vim.api.nvim_set_current_win(main_win)
  local servers = require("dev.lsp").servers
  eq({ { name = "rust-analyzer", cmd = { "rust-analyzer" } } }, servers.rust, "for what is not enabled here")
  require("dev.lsp").servers = { markdown = { { name = "fakels", cmd = { "fake-ls", "--stdio" } } } }
  vim.cmd.edit(remote .. "/notes.md")
  local buf = vim.api.nvim_get_current_buf()
  eq({ "# notes", "", "first" }, vim.api.nvim_buf_get_lines(buf, 0, -1, false))
  eq({ "markdown", false, "acwrite" }, { vim.bo.filetype, vim.bo.modified, vim.bo.buftype }, "written by dev")
  ok(dev_client.is_file_buf(buf), "a file as another for dev")
  -- Its language server runs on the peer: the addresses are the peer's there, the editor's here.
  wait(function()
    return #vim.diagnostic.get(buf) == 1
  end, "the server's diagnostic on the file")
  eq("from file:///srv/proj/notes.md", vim.diagnostic.get(buf)[1].message)
  local ls = vim.lsp.get_clients({ bufnr = buf, name = "fakels" })[1]
  eq({ remote, true }, { ls.root_dir, ls.server_capabilities.hoverProvider })
  local function carried()
    local out = {}
    for _, m in ipairs(assert(dev_client.get(remote):request_sync("test/received", {}, 2000)).result) do
      if m.method == "dev/lsp/send" then
        eq({ remote, 7, #out }, { m.params.root, m.params.id, m.params.n }, "numbered in order")
        out[#out + 1] = vim.json.decode(m.params.message)
      end
    end
    return out
  end
  local init = carried()[1]
  eq({ "initialize", vim.NIL, "/srv/proj", "file:///srv/proj", "file:///srv/proj" }, {
    init.method,
    init.params.processId,
    init.params.rootPath,
    init.params.rootUri,
    init.params.workspaceFolders[1].uri,
  })
  eq(false, init.params.capabilities.workspace.didChangeWatchedFiles.dynamicRegistration, "the server watches")
  local started = vim.tbl_filter(function(m)
    return m.method == "dev/lsp/start"
  end, assert(dev_client.get(remote):request_sync("test/received", {}, 2000)).result)
  eq({ root = remote, command = { "fake-ls", "--stdio" } }, started[1].params)
  ls:stop()
  wait(function()
    return ls:is_stopped()
  end, "the server stopped")
  require("dev.lsp").servers = {}
  eq(remote, dev_client.tree(buf), "its tree is the peer's")
  eq(remote .. "/notes.md", dev_client.normal(vim.api.nvim_buf_get_name(buf)))
  vim.cmd("silent! normal! u")
  eq(3, vim.api.nvim_buf_line_count(buf), "what was read is not undone")
  local function there()
    return dev_client.get(remote)
  end
  local function sent(method)
    return vim.tbl_filter(function(m)
      return m.method == method
    end, assert(there():request_sync("test/received", {}, 2000)).result)
  end
  eq({ root = remote, path = "notes.md" }, sent("dev/file/read")[1].params)
  vim.api.nvim_buf_set_lines(buf, 2, 3, false, { "second" })
  local written = 0
  local id = vim.api.nvim_create_autocmd("BufWritePost", {
    callback = function()
      written = written + 1
    end,
  })
  vim.cmd.write()
  vim.api.nvim_del_autocmd(id)
  eq({ false, 1 }, { vim.bo.modified, written })
  eq({ root = remote, path = "notes.md", text = "# notes\n\nsecond\n" }, sent("dev/file/write")[1].params)
  -- Without a last end of line, none is added; a file that is not there is a new one.
  vim.cmd.edit(remote .. "/src/main.rs")
  eq(
    { { "fn main() {}" }, false, "rust" },
    { vim.api.nvim_buf_get_lines(0, 0, -1, false), vim.bo.endofline, vim.bo.filetype }
  )
  notifications = {}
  vim.cmd.edit(remote .. "/new.txt")
  eq({ "" }, vim.api.nvim_buf_get_lines(0, 0, -1, false))
  eq({ "dev: " .. remote .. "/new.txt is a new file" }, messages())
  -- Changed there by the agent: read again when nothing changed here.
  assert(there():request_sync("dev/file/write", { root = remote, path = "notes.md", text = "theirs\n" }, 2000))
  files.reload(buf)
  wait(function()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)[1] == "theirs"
  end, "the file read again")
  eq(false, vim.bo[buf].modified)
  -- :DevFiles lists the files there.
  local select = vim.ui.select
  local listed
  vim.ui.select = function(items, _, cb)
    listed = items
    cb("notes.md")
  end
  vim.cmd("DevFiles")
  wait(function()
    return listed and vim.api.nvim_get_current_buf() == buf
  end, "the file picked")
  vim.ui.select = select
  eq({ "notes.md", "src/main.rs" }, listed)
  -- The review of the peer's tree walks its files, which are not on this host.
  panel.open(remote)
  vim.api.nvim_set_current_win(main_win)
  vim.cmd("DevReviewNext")
  wait(function()
    return vim.api.nvim_buf_get_name(0) == remote .. "/src/a.lua" and review_header() ~= nil
  end, "the first file of the review: " .. vim.api.nvim_buf_get_name(0) .. " " .. vim.inspect(messages()))
  eq("top1", vim.api.nvim_buf_get_lines(0, 0, 1, false)[1], "as the agent left it")
  eq("lua", vim.bo.filetype)
  eq({ root = remote }, sent("dev/review")[1].params)
  require("dev.lsp").servers = servers
  vim.cmd("DevPeer!")
end)

test(":DevPeerDelete deletes a workspace of a peer, asking again for what holds work", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(vim.fn.fnameescape(main))
  selects.session = function(items)
    return items[1]
  end
  selects.session_shown, selects.confirm_shown = nil, nil
  local asked = {}
  local select = require("dev.permission").select
  require("dev.permission").select = function(items, opts, cb)
    if opts.kind ~= "dev.confirm" then
      return select(items, opts, cb)
    end
    asked[#asked + 1] = opts.prompt
    cb(items[1])
  end
  vim.cmd("DevPeerDelete")
  wait(function()
    return #asked == 2 and #received("dev/workspace/delete") == 2
  end, "asked twice")
  require("dev.permission").select = select
  eq({ "home  proj  /srv/proj  idle" }, selects.session_shown.items, "none to make")
  eq({
    "dev: delete the workspace home:/srv/proj? Its sessions and the trees dev made for it go",
    "dev: the workspace proj is kept: it has a stored conversation. Lose that? It cannot be undone",
  }, asked)
  local sent = received("dev/workspace/delete")
  eq({ host = "home", workspace = "/srv/proj", confirm = true }, sent[1].params)
  eq({ host = "home", workspace = "/srv/proj", confirm = true, force = true }, sent[2].params)
end)

test(":DevPeers says the peers and the state of their links", function()
  notifications = {}
  vim.cmd("DevPeers")
  wait(function()
    return #messages() > 0
  end, "said")
  eq("dev: peers\nhome  ws://home:7420  connected  preferred", messages()[#messages()])
end)

test(":DevMove moves the session shown to a workspace of a peer, which the editor then is in", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(vim.fn.fnameescape(main))
  panel.open(root)
  vim.api.nvim_set_current_win(main_win)
  local remote = "dev://home/srv/proj"
  selects.session = function(items)
    return items[1]
  end
  selects.confirm = "move"
  notifications = {}
  vim.cmd("DevMove")
  wait(function()
    return dev_client.pinned == remote and #messages() >= 2
  end, "moved: " .. vim.inspect(messages()))
  eq("dev: move main to> ", selects.session_shown.prompt)
  eq("dev: main moved: it goes on as main of home:/srv/proj", messages()[#messages()])
  local handed = received("dev/session/handover")
  eq({ root = root, session = "main" }, handed[#handed].params)
  local told = received("dev/session/moved")
  eq({ root = root, session = "main", to = "main of home:/srv/proj" }, told[#told].params)
  local there = assert(dev_client.get(remote):request_sync("test/received", {}, 2000)).result
  local got = vim.tbl_filter(function(m)
    return m.method == "dev/session/receive"
  end, there)
  eq({ root = remote, seed = "SEED", from = "main of " .. root, agent = "opencode" }, got[#got].params)
  vim.cmd("DevPeer!")
  selects.session, selects.confirm = nil, nil
end)

test("no deprecated API was called", function()
  eq({}, deprecations, "vim.deprecate calls")
end)

-- Deprecations that do not go through vim.deprecate (see :help deprecated-0.12 and earlier).
test("sources use no soft-deprecated API", function()
  local patterns = {
    "vim%.loop",
    "nvim_[bw][ui][fn]_[gs]et_option",
    "vim%.tbl_islist",
    "vim%.tbl_flatten",
    "vim%.tbl_add_reverse_lookup",
    "vim%.highlight%.",
    "vim%.diff%(",
    "get_active_clients",
    "buf_get_clients",
    "start_client",
    "client_is_stopped",
    "stop_client",
    "get_buffers_by_client_id",
    "set_log_level",
    "get_log_path",
    "nvim_err_write",
    "nvim_out_write",
    "nvim_notify",
    "nvim_buf_add_highlight",
    "termopen",
    "buffer%s*=",
    "client%.[a-z_]+%(",
    "table%.unpack",
    "utf8%.",
  }
  local hits = {}
  for _, file in ipairs(vim.fn.globpath(plugin .. "/lua", "**/*.lua", false, true)) do
    for n, line in ipairs(vim.fn.readfile(file)) do
      for _, p in ipairs(patterns) do
        if line:find(p) then
          hits[#hits + 1] = ("%s:%d: %s"):format(vim.fs.basename(file), n, line)
        end
      end
    end
  end
  eq({}, hits, "soft-deprecated names")
end)

test("a permission prompt another picker replaced is asked again", function()
  local permission = require("dev.permission")
  local real, asked = vim.ui.select, {}
  vim.ui.select = function(items, opts, cb)
    asked[#asked + 1] = { items = items, opts = opts, cb = cb }
  end
  local replies = #received("dev/permissionReply")
  permission.push({ root = root, id = "px", title = "Replaced", options = { { id = "allow", name = "Allow once" } } })
  wait(function()
    return #asked == 1
  end, "prompted")
  permission.select({ "a" }, { kind = "dev.restart" }, function() end)
  asked[2].cb("a")
  wait(function()
    return #asked == 3
  end, "asked again after dev's own question")
  eq("dev: Replaced", asked[3].opts.prompt, "the same request")
  asked[1].cb(asked[1].items[1])
  eq(replies, #received("dev/permissionReply"), "the replaced prompt answers nothing")
  vim.cmd("DevPermission")
  eq(4, #asked, ":DevPermission asks again")
  asked[4].cb(asked[4].items[1])
  asked[3].cb(asked[3].items[1])
  wait(function()
    return #received("dev/permissionReply") == replies + 1
  end, "answered once")
  eq({ root = root, id = "px", option_id = "allow" }, received("dev/permissionReply")[replies + 1].params, "reply")
  vim.cmd("DevPermission")
  eq(4, #asked, "nothing left to ask")

  local get_mode = vim.api.nvim_get_mode
  vim.api.nvim_get_mode = function()
    return { mode = "i", blocking = false }
  end
  permission.push({ root = root, id = "py", title = "Typing", options = { { id = "allow", name = "Allow once" } } })
  vim.wait(permission.PAUSE + 100)
  eq(4, #asked, "no prompt while typing")
  ok(permission.unprompted(root), "held back while typing: the key is shown")
  vim.api.nvim_get_mode = get_mode
  vim.api.nvim_feedkeys(vim.keycode("<Esc>"), "x", false)
  wait(function()
    return #asked == 5
  end, "asked once back in normal mode")
  ok(not permission.unprompted(root), "no key once asked")
  asked[5].cb(asked[5].items[1])
  vim.ui.select = real
end)

test("a permission prompt opens once the user paused, a replayed one once the panel shows", function()
  local permission = require("dev.permission")
  local real, asked = vim.ui.select, {}
  vim.ui.select = function(items, opts, cb)
    asked[#asked + 1] = { items = items, opts = opts, cb = cb }
  end
  local options = { { id = "allow", name = "Allow once", kind = "allow_once" } }
  vim.api.nvim_set_current_win(main_win)
  permission.push({ root = root, id = "pk", title = "Keys", options = options })
  -- Moving around: every key puts the prompt off.
  for _ = 1, 6 do
    vim.api.nvim_feedkeys("l", "x", false)
    vim.wait(permission.PAUSE / 4)
  end
  eq(0, #asked, "not while keys come")
  ok(permission.unprompted(root), "the key is shown meanwhile")
  wait(function()
    return #asked == 1
  end, "asked once the keys stop")
  asked[1].cb(options[1])
  wait(function()
    return has_line("✓ permission: Allow once")()
  end, "answered")

  panel.close()
  permission.push({ root = root, id = "pr", title = "Found", options = options, replayed = true })
  vim.wait(permission.PAUSE + 100)
  eq(1, #asked, "not before the panel shows")
  panel.open(root)
  vim.api.nvim_feedkeys("l", "x", false)
  wait(function()
    return #asked == 2
  end, "asked once the panel shows and the user paused")
  asked[2].cb(options[1])

  permission.push({ root = root, id = "pn", title = "Now", options = options })
  vim.api.nvim_feedkeys(vim.keycode("\\ap"), "x", false)
  eq(3, #asked, "<leader>ap asks at once")
  asked[3].cb(options[1])
  vim.wait(permission.PAUSE + 100)
  eq(3, #asked, "asked once")
  vim.ui.select = real
end)

test("a dismissed permission prompt waits until :DevPermission asks it again, or the turn ends", function()
  local permission = require("dev.permission")
  local real, asked = vim.ui.select, {}
  vim.ui.select = function(items, opts, cb)
    asked[#asked + 1] = { items = items, opts = opts, cb = cb }
  end
  local options = {
    { id = "allow", name = "Allow once", kind = "allow_once" },
    { id = "reject", name = "Reject", kind = "reject_once" },
  }
  local function hint(title)
    local row = vim.fn.index(lines(), "? permission: " .. title)
    for _, m in
      ipairs(vim.api.nvim_buf_get_extmarks(activity.buf(root), -1, { row, 0 }, { row, -1 }, { details = true }))
    do
      if m[4].virt_text then
        return m[4].virt_text[1][1]
      end
    end
  end
  -- A session of its own, in the main window: earlier tests leave others.
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(main)
  local st = dev_client.states[root]
  local session, streamed = st.session, st.streamed
  st.session, st.streamed = { agent = "opencode", state = "working", turns = 1 }, 0
  local replies = #received("dev/permissionReply")
  permission.push({ root = root, id = "pa", title = "First", options = options })
  permission.push({ root = root, id = "pb", title = "Second", options = options })
  wait(function()
    return #asked > 0
  end, "the prompt")
  vim.wait(permission.PAUSE + 100)
  eq(1, #asked, "one prompt at a time")
  eq("OpenCode is waiting for permission", input.status(root), "bar while a prompt is open")
  eq(nil, hint("First"), "no hint while its prompt is open")
  asked[1].cb(nil)
  wait(function()
    return #asked == 2
  end, "the next request asked after a dismiss")
  eq("dev: Second", asked[2].opts.prompt, "next request")
  eq("· <leader>ap to answer", hint("First"), "hint on the dismissed request")
  eq(nil, hint("Second"), "none on the one being asked")
  eq("OpenCode is waiting for permission · <leader>ap to answer", input.status(root), "bar: one is dismissed")
  asked[2].cb(nil)
  wait(function()
    return hint("Second") ~= nil
  end, "hint on the second")
  eq("OpenCode is waiting for permission · <leader>ap to answer", input.status(root), "bar with the key")
  vim.wait(permission.PAUSE + 100)
  eq(2, #asked, "dismissed prompts do not come back by themselves")
  eq(replies, #received("dev/permissionReply"), "a dismiss answers nothing")
  ok(has_line("? permission: First")() and has_line("? permission: Second")(), "the transcript says they wait")
  eq(2, permission.pending(root), "both wait")
  eq("OpenCode waiting for permission", dev.status(), "status")

  vim.cmd("DevPermission")
  eq("dev: First", asked[3].opts.prompt, ":DevPermission asks the oldest")
  asked[3].cb(nil)
  vim.cmd("DevPermission")
  eq("dev: Second", asked[4].opts.prompt, "then the next one")
  local allowed = count("✓ permission: Allow once")
  asked[4].cb(options[1])
  eq(allowed + 1, count("✓ permission: Allow once"), "answered")
  ok(not has_line("? permission: Second")(), "no longer waiting")
  vim.wait(permission.PAUSE + 100)
  eq(4, #asked, "answering does not bring back a dismissed prompt")
  vim.cmd("DevPermission")
  eq("dev: First", asked[5].opts.prompt, "the one left")
  asked[5].cb(options[2])
  wait(function()
    return #received("dev/permissionReply") == replies + 2
  end, "replies")
  eq(
    { { root = root, id = "pb", option_id = "allow" }, { root = root, id = "pa", option_id = "reject" } },
    vim.tbl_map(function(m)
      return m.params
    end, vim.list_slice(received("dev/permissionReply"), replies + 1)),
    "replies"
  )
  ok(not has_line("? permission: First")(), "refused only when picked")
  eq("OpenCode is working", input.status(root), "bar once answered")

  permission.push({ root = root, id = "pc", title = "Third", options = options })
  wait(function()
    return #asked == 6
  end, "the third")
  asked[6].cb(nil)
  permission.drop(root)
  eq(0, permission.pending(root), "the end of the turn drops a dismissed request")
  ok(has_line("✗ permission: not answered")() and not has_line("? permission: Third")(), "its line says so")
  -- The daemon went away: a request being asked has its prompt closed, and none waits.
  local closed = 0
  package.loaded["fzf-lua.utils"] = {
    fzf_winobj = function()
      return {
        close = function()
          closed = closed + 1
        end,
      }
    end,
  }
  permission.push({ root = root, id = "pd", title = "Fourth", options = options })
  permission.push({ root = root, id = "pe", title = "Fifth", options = options })
  wait(function()
    return #asked == 7
  end, "the fourth")
  permission.gone(root)
  package.loaded["fzf-lua.utils"] = nil
  eq({ 0, 1 }, { permission.pending(root), closed }, "no request waits, the prompt was closed")
  asked[7].cb(nil)
  eq(0, permission.pending(root), "the closed prompt's answer is no dismissal")
  ok(not has_line("? permission: Fourth")() and not has_line("? permission: Fifth")(), "their lines say so")
  st.session, st.streamed = session, streamed
  vim.ui.select = real
end)

-- Sessions, in a context of their own: its fake starts with `main` alone.
local sessions = require("dev.sessions")
local history = require("dev.history")
local sroot = base .. "/sess"
vim.fn.mkdir(sroot .. "/.git", "p")
local sfile = sroot .. "/a.lua"
vim.fn.writefile({ "s1", "s2", "s3" }, sfile)

local function sclient()
  return dev_client.get(sroot)
end

local function sreceived(method)
  local res = assert(assert(sclient(), "no client"):request_sync("test/received", {}, 2000))
  return vim.tbl_filter(function(m)
    return m.method == method
  end, res.result)
end

local function srequest(method, params)
  params = params or {}
  params.root = sroot
  assert(sclient():request_sync(method, params, 2000))
end

local function key_of(name)
  return sessions.key(sroot, name)
end

local function conv_lines(name)
  return vim.api.nvim_buf_get_lines(activity.buf(key_of(name)), 0, -1, false)
end

local function input_lines_of(key)
  return vim.api.nvim_buf_get_lines(input.buf(key), 0, -1, false)
end

local function strip_lines()
  local buf = vim.fn.bufnr("dev://agents" .. sroot)
  return buf > 0 and vim.api.nvim_buf_get_lines(buf, 0, -1, false) or {}
end

--- Has the session pickers answer, in turn, what each of `picks` returns for their items.
local function choose(...)
  local picks = { ... }
  selects.session = function(items, opts)
    return table.remove(picks, 1)(items, opts)
  end
end

local function named(name)
  return function(items)
    return vim.iter(items):find(function(it)
      local e = it.session or it
      return type(e) == "table" and e.name == name
    end)
  end
end

local function item(field, value)
  return function(items)
    return vim.iter(items):find(function(it)
      return type(it) == "table" and (it[field] == value or it[1] == value)
    end)
  end
end

local function editor_win()
  local w = panel.editor_win()
  vim.api.nvim_set_current_win(w)
  return w
end

test("sessions: a context with only main looks as before, the strip listing main", function()
  vim.cmd("only")
  vim.cmd.edit(sfile)
  wait(function()
    local c = sclient()
    return c and c.initialized
  end, "client of the context")
  wait(function()
    return #sreceived("dev/subscribe") == 1
  end, "subscribed")
  eq({ root = sroot, agent = "opencode" }, sreceived("dev/subscribe")[1].params, "main subscribed to without a session")
  wait(function()
    return sessions.supported(sroot) == true
  end, "sessions told")
  dev.toggle()
  ok(panel.is_open(sroot), "panel")
  eq(sroot, panel.key(), "main shown")
  require("dev.agents").set(true)
  wait(function()
    return strip_lines()[1] == "○ main"
  end, "strip")
  eq({ "○ main", "  idle" }, strip_lines(), "main alone")
  local bar = input_bar()
  ok(bar:match("^ ○ main · welcome · OpenCode starts") ~= nil, "main named in the bar: " .. bar)
  eq("dev://input" .. sroot, vim.api.nvim_buf_get_name(input.buf(sroot)), "the input named as before")
  eq("dev://activity" .. sroot, vim.api.nvim_buf_get_name(activity.buf(sroot)), "the conversation too")
end)

test("sessions: <leader>an forks the current session and shows it, subscribed to once", function()
  local w = editor_win()
  vim.api.nvim_feedkeys(vim.keycode("\\an"), "x", false)
  wait(function()
    return panel.key() == key_of("oak")
  end, "oak shown")
  eq(w, vim.api.nvim_get_current_win(), "the cursor stays")
  eq({ root = sroot, mode = "fork" }, sreceived("dev/session/create")[1].params, "a fork of main")
  local note = "· forked from main: its conversation goes ahead of the first prompt, ~10 tokens"
  wait(function()
    return vim.tbl_contains(conv_lines("oak"), note)
  end, "the note of the fork")
  local subs = vim.tbl_filter(function(m)
    return m.params.session == sessions.id(key_of("oak"))
  end, sreceived("dev/subscribe"))
  eq(1, #subs, "subscribed to oak once, by its id")
  wait(function()
    return strip_lines()[3] == "○ oak"
  end, "oak in the strip")
  eq({ "○ main", "  idle", "○ oak", "  idle" }, strip_lines(), "main, then oak")
  local sbuf = vim.fn.bufnr("dev://agents" .. sroot)
  local function current_rows()
    local rows = {}
    for _, m in ipairs(vim.api.nvim_buf_get_extmarks(sbuf, -1, 0, -1, { details = true })) do
      if m[4].line_hl_group == "DevAgentsCurrent" then
        rows[#rows + 1] = m[2]
      end
    end
    return rows
  end
  eq({ 2, 3 }, current_rows(), "the current session highlighted")
  ok(input_bar():find("oak · welcome · OpenCode", 1, true), "the bar names the session: " .. input_bar())
  eq("dev://input" .. sroot .. "#oak", vim.api.nvim_buf_get_name(input.buf(key_of("oak"))), "an input of its own")
  -- <CR> on main in the strip shows it.
  local strip = vim.fn.win_findbuf(sbuf)[1]
  vim.api.nvim_set_current_win(strip)
  vim.api.nvim_win_set_cursor(strip, { 2, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  eq(sroot, panel.key(), "main shown from the strip")
  eq({ 0, 1 }, current_rows(), "main highlighted")
  vim.api.nvim_win_set_cursor(strip, { 3, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  eq(key_of("oak"), panel.key(), "oak again")
end)

test("sessions: two stream at once, only the one shown drawn live; each keeps its view and draft", function()
  local oak = key_of("oak")
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_buf_set_lines(input.buf(oak), 0, -1, false, { "hold" })
  vim.api.nvim_feedkeys("s", "x", false)
  wait(function()
    return vim.tbl_contains(conv_lines("oak"), "answer in oak")
  end, "oak's turn")
  local sent = sreceived("dev/send")
  eq("oak", sent[#sent].params.session, "sent to oak")
  vim.api.nvim_feedkeys(vim.keycode("\\a["), "x", false)
  eq(sroot, panel.key(), "main shown")
  eq(input.buf(sroot), vim.api.nvim_win_get_buf(panel.input_win()), "main's input")
  vim.api.nvim_buf_set_lines(input.buf(sroot), 0, -1, false, { "hold" })
  vim.api.nvim_set_current_win(panel.input_win())
  vim.api.nvim_feedkeys("s", "x", false)
  wait(function()
    return vim.tbl_contains(conv_lines("main"), "❯ hold")
  end, "main's turn")
  sent = sreceived("dev/send")
  eq(nil, sent[#sent].params.session, "main's send names no session")
  local long = {}
  for i = 1, 80 do
    long[i] = "oak line " .. i
  end
  srequest("test/sessionUpdate", { session = "oak", update = { kind = "message", text = table.concat(long, "\n") } })
  wait(function()
    return vim.tbl_contains(conv_lines("oak"), "oak line 80")
  end, "oak's buffer takes its stream")
  eq({}, vim.fn.win_findbuf(activity.buf(oak)), "which no window draws")
  local conv = panel.conv_of(panel.input_win())
  eq(activity.buf(sroot), vim.api.nvim_win_get_buf(conv), "main is drawn")
  wait(function()
    return (strip_lines()[1] or ""):match("^● main") and (strip_lines()[3] or ""):match("^● oak +%d+s$")
  end, "both working in the strip, oak's time")
  ok(input_bar():match("^ [^ ]+ main · OpenCode is working") ~= nil, "main's bar: " .. input_bar())

  vim.api.nvim_buf_set_lines(input.buf(sroot), 0, -1, false, { "draft of main" })
  input.save_draft(sroot)
  local subs = #sreceived("dev/subscribe")
  vim.api.nvim_feedkeys(vim.keycode("\\a]"), "x", false)
  eq(oak, panel.key(), "oak again")
  eq(subs, #sreceived("dev/subscribe"), "no replay: its view is built")
  eq(input.buf(oak), vim.api.nvim_win_get_buf(panel.input_win()), "its input")
  eq({ "" }, input_lines_of(oak), "its own draft, empty")
  eq(vim.api.nvim_buf_line_count(activity.buf(oak)), vim.api.nvim_win_get_cursor(conv)[1], "it followed the end")
  eq("expr", vim.wo[conv].foldmethod, "the conversation's options")
  eq(true, vim.wo[conv].winfixbuf, "keeps its buffer")

  -- Scrolled up in oak, away and back: where it was.
  vim.api.nvim_set_current_win(conv)
  vim.api.nvim_win_set_cursor(conv, { 3, 0 })
  activity.update_follow(oak)
  eq(false, (activity.follow(oak)), "not following")
  vim.api.nvim_buf_set_lines(input.buf(oak), 0, -1, false, { "draft of oak" })
  input.save_draft(oak)
  sessions.cycle(sroot, 1)
  eq({ "draft of main" }, input_lines_of(sroot), "main's draft")
  eq("draft of oak", history.draft(sroot .. "@oak"), "oak's on disk")
  eq("draft of main", history.draft(sroot), "main's on disk")
  sessions.cycle(sroot, 1)
  eq(3, vim.api.nvim_win_get_cursor(conv)[1], "oak where it was left")

  srequest("test/release", { session = "oak" })
  wait(function()
    return (strip_lines()[3] or ""):match("^○ oak") ~= nil
  end, "oak's turn over")
  srequest("test/release")
  wait(function()
    return (strip_lines()[1] or ""):match("^✓ main") ~= nil
  end, "main done while oak is shown")
  ok(not input_bar():find("done", 1, true), "the strip alone says so: " .. input_bar())
  require("dev.agents").set(false)
  ok(input_bar():find("1 session needs you", 1, true), "the strip closed: a count in the bar: " .. input_bar())
  require("dev.agents").set(true)
  sessions.cycle(sroot, 1)
  wait(function()
    return (strip_lines()[1] or ""):match("^○ main") ~= nil
  end, "seen once shown")
  ok(not input_bar():find("done", 1, true), "the bar no longer says it: " .. input_bar())
end)

test("sessions: <leader>ai adds the selection to the draft of a session picked, the panel staying", function()
  eq(sroot, panel.key(), "main shown")
  local w = editor_win()
  vim.cmd.edit(sfile)
  vim.api.nvim_win_set_cursor(w, { 2, 0 })
  choose(named("oak"))
  local before = #notifications
  vim.api.nvim_feedkeys("V" .. vim.keycode("\\ai"), "x", false)
  eq("dev add to session> ", selects.session_shown.prompt, "the picker")
  eq(
    { "▸ ○ main  idle", "  ○ oak  idle", "◆ send to oak now, as a message from main" },
    selects.session_shown.items,
    "the sessions, main marked, then sending at once"
  )
  eq(sroot, panel.key(), "main still shown")
  eq(w, vim.api.nvim_get_current_win(), "the cursor stays")
  eq("n", vim.fn.mode(), "visual mode ended")
  local block = { "draft of oak", "", "a.lua:2-2", "```lua", "s2", "```", "", "" }
  eq(block, input_lines_of(key_of("oak")), "in oak's draft")
  eq(vim.trim(table.concat(block, "\n")), history.draft(sroot .. "@oak"), "stored at once")
  eq(before + 1, #notifications, "one line")
  eq("dev: added to the prompt of oak", messages()[#messages()], "saying where")

  choose(named("main"))
  vim.api.nvim_win_set_cursor(w, { 3, 0 })
  vim.api.nvim_feedkeys("V" .. vim.keycode("\\ai"), "x", false)
  eq(panel.input_win(), vim.api.nvim_get_current_win(), "the session shown: as <leader>aa")
  eq({ "draft of main", "", "a.lua:3-3", "```lua", "s3", "```", "", "" }, input_lines_of(sroot), "in main's input")
  vim.cmd.stopinsert()
  vim.api.nvim_buf_set_lines(input.buf(sroot), 0, -1, false, { "draft of main" })
end)

test("sessions: a permission in a session not shown waits, marked in the strip and the bar, asked there", function()
  eq(sroot, panel.key(), "main shown")
  local asked = #selects.permission
  local before = #notifications
  sclient():request("dev/send", { root = sroot, session = "oak", note = "perm", raw = true }, function() end)
  wait(function()
    return (strip_lines()[3] or ""):match("^%? oak") ~= nil
  end, "oak marked")
  vim.wait(require("dev.permission").PAUSE + 100)
  eq(asked, #selects.permission, "not asked while main is shown")
  ok(not input_bar():find("permission", 1, true), "the strip alone says so: " .. input_bar())
  eq(before, #notifications, "no notification")
  ok(vim.tbl_contains(conv_lines("oak"), "? permission: Edit in oak"), "its line in oak")
  vim.api.nvim_feedkeys(vim.keycode("\\ap"), "x", false)
  eq(key_of("oak"), panel.key(), "<leader>ap goes to oak")
  wait(function()
    return #selects.permission == asked + 1
  end, "asked there")
  eq("dev: Edit in oak", selects.permission[#selects.permission], "its request")
  wait(function()
    local replies = sreceived("dev/permissionReply")
    return #replies > 0 and replies[#replies].params.session == "oak"
  end, "answered to oak")
  wait(function()
    return (strip_lines()[3] or ""):match("^○ oak") ~= nil
  end, "its turn over")

  -- A turn that ends in a session not shown: marked, no notification.
  sessions.cycle(sroot, 1)
  sclient():request("dev/send", { root = sroot, session = "oak", note = "plain", raw = true }, function() end)
  wait(function()
    return (strip_lines()[3] or ""):match("^✓ oak") ~= nil
  end, "oak done")
  ok(not input_bar():find("done", 1, true), "the strip alone says so: " .. input_bar())
  eq(before, #notifications, "still no notification")
end)

test("sessions: renamed elsewhere while shown it is followed; deleted, back to main with one line", function()
  sessions.switch(sroot, "oak")
  local oak = key_of("oak")
  eq(oak, panel.key(), "oak shown")
  vim.api.nvim_buf_set_lines(input.buf(oak), 0, -1, false, { "keep me" })
  input.save_draft(oak)
  srequest("test/sessionEvent", { session = "oak", kind = "renamed", name = "elm" })
  wait(function()
    return sessions.current_name(sroot) == "elm"
  end, "rename followed")
  eq(oak, panel.key(), "the same view")
  eq(oak, key_of("elm"), "the same key")
  eq("dev://input" .. sroot .. "#elm", vim.api.nvim_buf_get_name(input.buf(oak)), "the input renamed")
  eq("keep me", history.draft(sroot .. "@elm"), "the draft moved")
  eq(nil, history.draft(sroot .. "@oak"), "from the old name")
  eq(-1, vim.fn.bufnr("dev://input" .. sroot .. "#oak"), "no buffer left of the old name")
  wait(function()
    return strip_lines()[3] == "○ elm"
  end, "the strip")
  ok(input_bar():find("elm · OpenCode is idle", 1, true), "the bar: " .. input_bar())

  local before = #notifications
  srequest("test/sessionEvent", { session = "elm", kind = "deleted" })
  wait(function()
    return panel.key() == sroot
  end, "back to main")
  eq(before + 1, #notifications, "one line")
  eq(
    "dev: session elm was retired, back to main; its unsent text is in main's input",
    messages()[#messages()],
    "saying so"
  )
  eq({ "draft of main", "", "keep me", "", "" }, input_lines_of(sroot), "the draft kept in main's")
  eq(nil, history.draft(sroot .. "@elm"), "its stored draft gone")
  eq(-1, vim.fn.bufnr("dev://input" .. sroot .. "#elm"), "its input gone")
  eq({ "○ main", "  idle" }, strip_lines(), "main alone again")
  vim.api.nvim_buf_set_lines(input.buf(sroot), 0, -1, false, {})
end)

test("sessions: one renamed while the editor did not hear it is followed by its id", function()
  sessions.create(sroot, { blank = true, name = "ash" })
  wait(function()
    return sessions.current_name(sroot) == "ash"
  end, "ash shown")
  local ash = key_of("ash")
  wait(function()
    return sessions.id(ash) ~= nil
  end, "its id")
  local id = sessions.id(ash)
  srequest("test/sessionEvent", { session = "ash", kind = "renamed", name = "fir", quiet = true })
  local before = #notifications
  dev_client.subscribe(ash)
  wait(function()
    return sessions.current_name(sroot) == "fir"
  end, "the rename followed")
  local subs = sreceived("dev/subscribe")
  eq(id, subs[#subs].params.session, "asked for by its id")
  eq(ash, key_of("fir"), "the same key")
  eq(ash, panel.key(), "the same view")
  eq(before, #notifications, "not taken for a deletion")
  sessions.go(sroot, sessions.MAIN)
  srequest("test/sessionEvent", { session = "fir", kind = "deleted" })
  wait(function()
    return sessions.id(ash) == nil
  end, "gone")
end)

test("sessions: the picker makes, closes, reopens and deletes; delete confirms", function()
  vim.cmd("DevSessionNew! cedar")
  wait(function()
    return panel.key() == key_of("cedar")
  end, "cedar shown")
  local creates = sreceived("dev/session/create")
  eq({ root = sroot, mode = "blank", name = "cedar" }, creates[#creates].params, "blank, named")

  choose(item("manage", true), named("cedar"), item(1, "close"))
  vim.api.nvim_feedkeys(vim.keycode("\\ab"), "x", false)
  wait(function()
    return sessions.state(key_of("cedar")) == "closed"
  end, "closed")
  wait(function()
    return strip_lines()[#strip_lines() - 1] == "◌ cedar"
  end, "dimmed at the end")
  ok(input_bar():find("cedar · closed · your next prompt opens it again", 1, true), "the bar: " .. input_bar())

  sessions.cycle(sroot, 1)
  eq(sroot, panel.key(), "main")
  sessions.cycle(sroot, 1)
  eq(sroot, panel.key(), "no cycling to a closed session")
  choose(named("cedar"))
  vim.api.nvim_feedkeys(vim.keycode("\\ab"), "x", false)
  wait(function()
    return panel.key() == key_of("cedar")
  end, "reopened and shown")
  eq("cedar", sreceived("dev/session/open")[1].params.session, "opened again")
  wait(function()
    return sessions.state(key_of("cedar")) == "idle"
  end, "open")

  selects.confirm = "yes"
  choose(item("manage", true), named("cedar"), item(1, "retire"))
  vim.api.nvim_feedkeys(vim.keycode("\\ab"), "x", false)
  eq("dev: retire session cedar? it leaves dev, its conversation archived", selects.confirm_shown[1], "confirmed first")
  wait(function()
    return panel.key() == sroot
  end, "back to main")
  local deletes = sreceived("dev/session/delete")
  eq({ root = sroot, session = "cedar", confirm = true }, deletes[1].params, "deleted")
  wait(function()
    return #strip_lines() == 2
  end, "gone from the strip")
end)

test("sessions: a restart subscribes again to the sessions looked at; one gone falls back to main", function()
  sessions.create(sroot, { name = "birch" })
  wait(function()
    return panel.key() == key_of("birch")
  end, "birch shown")
  local names = { [sessions.id(key_of("birch")) or "birch"] = "birch" }
  local old = sclient()
  old:stop()
  wait(function()
    return old:is_stopped()
  end, "stopped")
  dev_client.ensure(sroot)
  wait(function()
    local c = sclient()
    return c and c.initialized and c ~= old
  end, "a new client")
  wait(function()
    return panel.key() == sroot
  end, "back to main")
  local subs = vim.tbl_map(function(m)
    return names[m.params.session] or m.params.session or "main"
  end, sreceived("dev/subscribe"))
  table.sort(subs)
  eq({ "birch", "main" }, subs, "both subscribed to again, birch by its id")
  eq("dev: session birch was retired, back to main", messages()[#messages()], "the new daemon has no birch")
end)

test(
  "sessions: one in its own worktree: its branch in the strip, the tree follows it, landed once confirmed",
  function()
    local ws = require("dev.workspace")
    editor_win()
    vim.cmd.edit(sfile)
    choose(item("isolated", true))
    vim.cmd("DevSession")
    wait(function()
      local e = sessions.entry(panel.key())
      return e and sessions.worktree(e) ~= nil
    end, "an isolated session shown")
    local name = sessions.current_name(sroot)
    local creates = sreceived("dev/session/create")
    eq(true, creates[#creates].params.isolated, "made isolated")
    local tree = sroot .. "-" .. name
    eq(tree, ws.focus(sroot), "the editor looks at its worktree")
    wait(function()
      return vim.iter(strip_lines()):any(function(l)
        return l:find(name .. " ⎇ dev/" .. name, 1, true) ~= nil
      end)
    end, "its branch in the strip")
    sessions.switch(sroot, "main")
    eq(nil, ws.focused(sroot), "back on main, the focus as it was")
    sessions.switch(sroot, name)
    eq(tree, ws.focus(sroot), "and back to the worktree")

    -- Landing asks the daemon what it would do, then offers that.
    local home = vim.fn.fnamemodify(sroot, ":~")
    local before = #notifications
    choose(function(items)
      return items[1]
    end)
    vim.cmd("DevSessionLand")
    wait(function()
      return #notifications > before
    end, "landed")
    eq({
      prompt = ("dev: land dev/%s into main of %s> "):format(name, home),
      items = { "land 2 commits (rebase onto main)", "land as one commit (squash 2 commits)", "cancel" },
    }, selects.session_shown, "the branch, where and how, with a squash")
    eq(("dev: landed dev/%s into main of %s (rebase, fedcba987654)"):format(name, home), messages()[#messages()])
    local lands = sreceived("dev/session/land")
    eq({ root = sroot, session = name, confirm = true }, lands[#lands].params, "confirmed by the choice")

    local ui_input = vim.ui.input
    vim.ui.input = function(_, cb)
      cb("one commit")
    end
    before = #notifications
    choose(item("squash", true))
    vim.cmd("DevSessionLand")
    wait(function()
      return #notifications > before
    end, "squashed")
    vim.ui.input = ui_input
    lands = sreceived("dev/session/land")
    eq(
      { root = sroot, session = name, confirm = true, squash = true, message = "one commit" },
      lands[#lands].params,
      "as one commit, with its message"
    )
    eq(("dev: landed dev/%s into main of %s (squash, fedcba987654)"):format(name, home), messages()[#messages()])

    -- In conflict, nothing lands: the session is asked to rebase.
    srequest("test/kept", { session = name, conflicts = { "a.rs", "b.rs" } })
    local sends = #sreceived("dev/send")
    choose(item("ask", true))
    vim.cmd("DevSessionLand")
    wait(function()
      return #sreceived("dev/send") > sends
    end, "the session asked")
    eq({
      prompt = ("dev: dev/%s conflicts with main in a.rs, b.rs> "):format(name),
      items = { ("ask %s to rebase on main and resolve the conflicts"):format(name), "cancel" },
    }, selects.session_shown, "no landing offered")
    local sent = sreceived("dev/send")
    sent = sent[#sent].params
    eq(name, sent.session, "to the session")
    ok(sent.note:find("resolve the conflicts in a.rs, b.rs", 1, true), "what to do: " .. sent.note)
    eq(#lands + 1, #sreceived("dev/session/land"), "the dry run alone")
    srequest("test/kept", { session = name, conflicts = {} })
    srequest("test/release", { session = name })
    wait(function()
      return sessions.state(key_of(name)) == "idle"
    end, "its turn over")

    local refusal = "the worktree has uncommitted changes, which landing would leave behind: commit them first"
    srequest("test/kept", { session = name, refuse_land = refusal })
    before = #notifications
    vim.cmd("DevSessionLand")
    wait(function()
      return #notifications > before
    end, "refused")
    eq("dev: " .. refusal, messages()[#messages()], "the refusal as the daemon says it")

    srequest("test/kept", { session = name, dirty = true })
    selects.confirm = "yes"
    sessions.delete(sroot, name)
    wait(function()
      local d = sreceived("dev/session/delete")
      return #d > 0 and d[#d].params.force == true
    end, "deleted with force once confirmed")
    ok(
      selects.confirm_shown[1]:find("its worktree " .. tree .. " has uncommitted changes; land it", 1, true),
      "what would be lost, asked first: " .. selects.confirm_shown[1]
    )
    wait(function()
      return sessions.current_name(sroot) == "main"
    end, "back to main")
    eq(nil, ws.focused(sroot), "the focus as it was")
    selects.confirm = nil
  end
)

test("sessions: messages between sessions in the transcripts, a held one released with <CR> on it", function()
  editor_win()
  choose(item("new", "fork"))
  vim.cmd("DevSession")
  wait(function()
    return sessions.current_name(sroot) ~= "main"
  end, "a session")
  local name = sessions.current_name(sroot)
  local long = { "first line" }
  for i = 2, 9 do
    long[i] = "line " .. i
  end
  srequest("test/sessionUpdate", {
    session = name,
    update = {
      kind = "message_sent",
      message = 2,
      to = "main",
      to_id = "main",
      text = "done, see the diff",
      mode = "queue",
      delivery = "started",
    },
  })
  srequest("test/sessionUpdate", {
    session = name,
    update = {
      kind = "message_received",
      message = 3,
      from = "cedar",
      from_id = "9",
      from_workspace = "other",
      text = table.concat(long, "\n"),
      mode = "queue",
      hops = 4,
      delivery = "held",
      reason = "hop_cap",
    },
  })
  srequest("test/sessionUpdate", {
    session = name,
    update = { kind = "turn_started", mode = "raw", note = "please review", from = "cedar", from_id = "9", message = 4 },
  })
  srequest(
    "test/kept",
    { session = name, held = { { id = 3, from = "cedar", from_id = "9", text = "first line", at = 1 } } }
  )
  local held_line = "◆ message from cedar in other · held: hop cap"
  wait(function()
    return vim.tbl_contains(conv_lines(name), held_line)
  end, "the held message")
  local lines = conv_lines(name)
  ok(vim.tbl_contains(lines, "◆ sent to main · started"), "the message sent")
  ok(vim.tbl_contains(lines, "  done, see the diff"), "its text under it")
  ok(vim.tbl_contains(lines, "  line 9"), "its whole text")
  ok(vim.tbl_contains(lines, "◆ message from cedar"), "a turn of a message: its band names the sender")
  ok(vim.tbl_contains(lines, "  please review"), "and its text")
  ok(not vim.tbl_contains(lines, "❯ please review"), "not as if the user typed it")
  wait(function()
    return input_bar():find("1 message held", 1, true) ~= nil
  end, "the bar says what to do: " .. input_bar())

  local conv = panel.conv_of(panel.input_win())
  vim.api.nvim_set_current_win(conv)
  for i, l in ipairs(conv_lines(name)) do
    if l == held_line then
      vim.api.nvim_win_set_cursor(conv, { i, 0 })
    end
  end
  choose(function()
    return "release"
  end)
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return #sreceived("dev/session/release") > 0
  end, "released")
  eq({ root = sroot, session = name, id = 3 }, sreceived("dev/session/release")[1].params, "that message")
  wait(function()
    return vim.tbl_contains(conv_lines(name), "◆ message from cedar in other · released")
  end, "its line says so")
  eq("dev: released the held message: started", messages()[#messages()], "one line")

  -- In a narrow editor, beside the strip: a tool line is cut to the window, the text of a
  -- message is wrapped prose under a short line.
  eq(80, vim.o.columns, "a narrow editor")
  ok(require("dev.agents").shown(), "the strip open")
  local cols = vim.fn.getwininfo(conv)[1].width - vim.fn.getwininfo(conv)[1].textoff
  local args = ('{"to":"main","message":"%s"}'):format(("please look at the review of the parser "):rep(4))
  srequest("test/sessionUpdate", {
    session = name,
    update = {
      kind = "tool_call",
      id = "mcp1",
      tool_kind = "other",
      title = "mcp__dev__send_message " .. args,
      status = "in_progress",
    },
  })
  srequest("test/sessionUpdate", {
    session = name,
    update = {
      kind = "message_sent",
      message = 5,
      to = "main",
      to_id = "main",
      text = args,
      mode = "queue",
      delivery = "queued",
    },
  })
  wait(function()
    return vim.tbl_contains(conv_lines(name), "◆ sent to main · queued")
  end, "the message")
  for _, l in ipairs(conv_lines(name)) do
    if l:find("mcp__dev__send_message", 1, true) then
      ok(vim.fn.strdisplaywidth(l) <= cols, ("the tool line fits %d columns: %s"):format(cols, l))
      ok(l:find("…", 1, true), "cut")
    end
  end
  ok(vim.tbl_contains(conv_lines(name), "  " .. args), "the text whole, under it")
  ok(vim.wo[conv].wrap and vim.wo[conv].linebreak, "wrapped as prose")
  editor_win()
end)

test("sessions: a draft goes into the input of its session once, labelled with its sender", function()
  local name = sessions.current_name(sroot)
  ok(name ~= "main", "in a session")
  srequest(
    "test/kept",
    { session = name, drafts = { { id = 7, from = "cedar", from_id = "9", text = "look at this\nline 2", at = 1 } } }
  )
  wait(function()
    return vim.tbl_contains(input_lines_of(key_of(name)), "> line 2")
  end, "the draft in the input")
  local lines = input_lines_of(key_of(name))
  local n = 0
  for i, l in ipairs(lines) do
    if l == "message from cedar:" then
      n = n + 1
      eq("> look at this", lines[i + 1], "quoted")
    end
  end
  eq(1, n, "once")
  srequest(
    "test/draftNotify",
    { session = name, id = "x", draft = { id = 7, from = "cedar", text = "look at this\nline 2" } }
  )
  vim.wait(200)
  local again = 0
  for _, l in ipairs(input_lines_of(key_of(name))) do
    again = again + (l == "message from cedar:" and 1 or 0)
  end
  eq(1, again, "told again (another editor took it): not twice")
  ok(history.draft(sroot .. "@" .. name):find("look at this", 1, true), "on disk at once")
  vim.api.nvim_buf_set_lines(input.buf(key_of(name)), 0, -1, false, {})
end)

test("sessions: rules: the daemon's always-allow told apart, its notes collapsed, :DevRules removes", function()
  local permission = require("dev.permission")
  eq(
    "always allow this exact command (dev rule)",
    permission.label({
      id = "dev:always",
      kind = "allow_always",
      name = "Always allow Bash: cargo test",
      dev_rule = { tool = "Bash", command = "cargo test" },
    }),
    "the daemon's"
  )
  eq("always allow", permission.label({ id = "always", kind = "allow_always", name = "Always allow" }), "an agent's")
  eq(
    "$ cargo test --all\nRun the tests\n\n--- /r/a.rs\n@@ -1 +1 @@\n-old\n+new",
    permission.text({
      title = "Bash",
      command = "cargo test --all",
      description = "Run the tests",
      content = { { type = "diff", path = "/r/a.rs", oldText = "old", newText = "new" } },
    }),
    "the command, its description, the diff"
  )
  eq(
    "Edit /r/a.rs\nedit the file",
    permission.text({ title = "Edit", tool_name = "Edit", path = "/r/a.rs", input = { toolSummary = "edit the file" } }),
    "agy's summary"
  )

  local name = sessions.current_name(sroot)
  for _ = 1, 3 do
    srequest("test/sessionUpdate", {
      session = name,
      update = {
        kind = "note",
        text = "allowed by rule: Bash: cargo test",
        rule = 1,
        description = "Bash: cargo test",
      },
    })
  end
  srequest("test/sessionUpdate", {
    session = name,
    update = { kind = "note", text = "allowed by rule: Read: /r/b", rule = 2, description = "Read: /r/b" },
  })
  wait(function()
    return vim.tbl_contains(conv_lines(name), "· allowed by rule: Read: /r/b")
  end, "the notes")
  ok(vim.tbl_contains(conv_lines(name), "· allowed by rule: Bash: cargo test ×3"), "consecutive ones on one line")

  srequest("test/rules", {
    rules = {
      {
        id = 1,
        home = sroot,
        agent = "opencode",
        tool = "Bash",
        command = "cargo test",
        created = 0,
        description = "Bash: cargo test",
      },
      {
        id = 2,
        home = sroot,
        agent = "opencode",
        tool = "Read",
        path = "/r/b",
        created = 0,
        description = "Read: /r/b",
      },
    },
  })
  selects.confirm = "yes"
  choose(function(items)
    return items[2]
  end)
  dev.rules(sroot)
  wait(function()
    return #sreceived("dev/rules/remove") > 0
  end, "removed")
  eq(2, sreceived("dev/rules/remove")[1].params.id, "the rule picked")
  ok(selects.session_shown.items[1]:find("Bash: cargo test", 1, true), "listed by what they allow")
  choose(item("clear", true))
  dev.rules(sroot)
  wait(function()
    return #sreceived("dev/rules/clear") > 0
  end, "cleared")
  eq(true, sreceived("dev/rules/clear")[1].params.confirm, "once confirmed")
  selects.confirm = nil
end)

test("sessions: :DevArchives lists the archives; one is read in an editor window, or gone on from", function()
  local picked = { action = 1 }
  selects.session = function(items, opts)
    if opts.kind == "dev.session.archive" then
      picked.list = vim.tbl_map(opts.format_item, items)
      return items[1]
    end
    picked.prompt, picked.actions = opts.prompt, vim.tbl_map(opts.format_item, items)
    return items[picked.action]
  end
  local w = editor_win()
  vim.api.nvim_set_current_win(w)
  local before = vim.api.nvim_get_current_buf()
  vim.cmd("DevArchives")
  wait(function()
    return vim.b.dev_archive
  end, "the archive shown")
  eq({
    "2026-12-17 19:10  3 of /gone/project  look at the parser",
    "2026-12-16 18:25  main of /gone/project  ",
  }, picked.list, "when, the session, its workspace, its first prompt")
  eq("3 of /gone/project> ", picked.prompt, "the archive in the prompt")
  eq("read it", picked.actions[1], "to read")
  ok(picked.actions[2]:match("^go on from it in a new session of ") ~= nil, "or to go on: " .. picked.actions[2])
  local buf = vim.api.nvim_get_current_buf()
  eq(w, vim.api.nvim_get_current_win(), "in the editor window")
  eq("dev://archive/gone/project#3", vim.api.nvim_buf_get_name(buf), "named after what it shows")
  local shown = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  ok(vim.tbl_contains(shown, "It parses."), "the conversation: " .. vim.inspect(shown))
  ok(shown[1]:match("look at the parser") ~= nil, "from its first prompt: " .. shown[1])
  eq(false, vim.bo[buf].modifiable, "read only")
  eq({ root = "/gone/project", session = "3" }, sreceived("dev/archive/read")[1].params, "read by where it was")
  vim.api.nvim_feedkeys("q", "mx", false)
  wait(function()
    return not vim.api.nvim_buf_is_valid(buf)
  end, "q closes it")
  eq(before, vim.api.nvim_win_get_buf(w), "the window is back on its buffer")

  picked.action = 2
  local creates = #sreceived("dev/session/create")
  local shown_before = panel.key()
  vim.cmd("DevArchives")
  wait(function()
    return #sreceived("dev/session/create") == creates + 1 and panel.key() ~= shown_before
  end, "a session made and shown")
  local sent = sreceived("dev/session/create")
  eq(
    { root = sroot, mode = "archive", from = "/gone/project", source = "3" },
    sent[#sent].params,
    "from the archive, in this workspace"
  )
  local name = sessions.name_of(panel.key())
  wait(function()
    return vim.tbl_contains(conv_lines(name), "· goes on from 3 of /gone/project, read back from its archive")
  end, "the note of where it comes from: " .. vim.inspect(conv_lines(name)))
  selects.session = nil
  srequest("dev/session/delete", { session = name, confirm = true })
  wait(function()
    return panel.key() ~= key_of(name)
  end, "the session deleted")
end)

test("sessions: an older daemon without sessions works as before, with main alone", function()
  local oroot = base .. "/old"
  vim.fn.mkdir(oroot .. "/.git", "p")
  vim.fn.writefile({ "o1" }, oroot .. "/o.lua")
  editor_win()
  vim.cmd.edit(oroot .. "/o.lua")
  wait(function()
    local c = dev_client.get(oroot)
    return c and c.initialized
  end, "client")
  local c = dev_client.get(oroot)
  assert(c:request_sync("test/nosessions", {}, 2000))
  dev_client.subscribe(oroot)
  wait(function()
    return sessions.supported(oroot) == false
  end, "no sessions")
  dev.toggle()
  wait(function()
    local buf = vim.fn.bufnr("dev://agents" .. oroot)
    return buf > 0 and vim.api.nvim_buf_get_lines(buf, 0, -1, false)[1] == "○ main"
  end, "the strip with main")
  local before = #notifications
  vim.api.nvim_feedkeys(vim.keycode("\\an"), "x", false)
  eq("dev: this daemon has no sessions: update it and :DevRestart", messages()[#messages()], "said once")
  eq(before + 1, #notifications, "one line")
  local res = assert(c:request_sync("test/received", {}, 2000)).result
  ok(not vim.iter(res):any(function(m)
    return m.method:match("^dev/session/")
  end), "no session request")
  dev.ask("hi")
  wait(function()
    return vim.tbl_contains(vim.api.nvim_buf_get_lines(activity.buf(oroot), 0, -1, false), "answer")
  end, "a turn as before")
  vim.cmd("DevSessionNext")
  eq(oroot, panel.key(), "main stays")
  for _, l in ipairs(vim.api.nvim_buf_get_lines(activity.buf(oroot), 0, -1, false)) do
    ok(not l:find("error", 1, true) or l == "✗ error: something went wrong", "no session error: " .. l)
  end
  before = #notifications
  sessions.isolate(oroot, "oak")
  dev.tell(oroot, "oak", "hi")
  wait(function()
    return #notifications >= before + 2
  end, "said")
  eq({
    "dev: this daemon cannot isolate sessions: update it and :DevRestart",
    "dev: this daemon cannot send messages between sessions: update it and :DevRestart",
  }, vim.list_slice(messages(), before + 1), "one line each")
end)

test(":DevTop lists the sessions of a context under it, their subagents indented", function()
  editor_win()
  vim.cmd.edit(main)
  set_top({
    {
      root = root,
      agent = "opencode",
      state = "working",
      turns = 1,
      queued = 0,
      sessions = {
        { name = "main", agent = "opencode", state = "working", turns = 1, queued = 0, tools = 3, subagents = {} },
        {
          name = "oak",
          agent = "claude",
          state = "waiting",
          turns = 0,
          queued = 0,
          tools = 1,
          subagents = { { id = "s1", name = "lucky-bison", task = "map it", tools = 2 } },
          shells = { { id = "c1", command = "cargo watch", since = os.time() - 65 } },
        },
        { name = "cedar", state = "closed", turns = 2, queued = 0, subagents = {} },
      },
    },
  })
  vim.cmd("DevTop")
  local buf = vim.api.nvim_get_current_buf()
  wait(function()
    return vim.api.nvim_buf_line_count(buf) == 6
  end, "rows")
  local rows = vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  ok(rows[2]:match("^~?%S+%s+main%s+OpenCode%s+%-%s+working") ~= nil, "main first, with the root: " .. rows[2])
  ok(rows[3]:match("^%s+oak%s+Claude Code%s+%-%s+waiting.*waiting for permission$") ~= nil, "oak: " .. rows[3])
  ok(rows[4]:match("^%s+  lucky%-bison%s") ~= nil, "its subagent indented: " .. rows[4])
  ok(rows[5]:match("^%s+  shell%s+background%s+1m%S*%s+cargo watch$") ~= nil, "what it left running: " .. rows[5])
  ok(rows[6]:match("^%s+cedar%s+%-%s+%-%s+closed") ~= nil, "cedar: " .. rows[6])
  vim.cmd("DevTop")
  set_top({})
end)

test("permission options: always allow offered, labelled, ordered allow once / always allow / reject", function()
  local permission = require("dev.permission")
  local real, asked = vim.ui.select, {}
  vim.ui.select = function(items, opts, cb)
    asked[#asked + 1] = { items = items, opts = opts, cb = cb }
  end
  local replies = #received("dev/permissionReply")
  -- As Claude Code's adapter names them, the rejection first (its `defaultToNo` order).
  local options = {
    { id = "reject", name = "No", kind = "reject_once" },
    { id = "allow-with-updates", name = "Yes, and don't ask again for git commands", kind = "allow_always" },
    { id = "allow-once", name = "Yes", kind = "allow_once" },
    { id = "never", name = "Reject always", kind = "reject_always" },
  }
  permission.push({ root = root, id = "pal", title = "git push", options = options })
  vim.cmd("DevPermission")
  wait(function()
    return #asked == 1
  end, "prompted")
  eq("dev: git push", asked[1].opts.prompt, "prompt")
  eq(
    { "allow-once", "allow-with-updates", "reject", "never" },
    vim.tbl_map(function(o)
      return o.id
    end, asked[1].items),
    "order"
  )
  eq(
    { "allow once", "always allow  don't ask again for git commands", "reject", "always reject" },
    vim.tbl_map(asked[1].opts.format_item, asked[1].items),
    "labels"
  )
  asked[1].cb(asked[1].items[2])
  wait(function()
    return #received("dev/permissionReply") == replies + 1
  end, "answered")
  eq(
    { root = root, id = "pal", option_id = "allow-with-updates" },
    received("dev/permissionReply")[replies + 1].params,
    "always allow replied"
  )
  ok(has_line("✓ permission: Yes, and don't ask again for git commands")(), "its line says so")

  -- Names of other agents that say only their kind; one without a kind as the agent names it.
  options = {
    { id = "r", name = "Reject", kind = "reject_once" },
    { id = "a", name = "Always allow", kind = "allow_always" },
    { id = "o", name = "Allow once", kind = "allow_once" },
    { id = "x", name = "Something else" },
  }
  permission.push({ root = root, id = "pom", title = "edit", options = options })
  vim.cmd("DevPermission")
  wait(function()
    return #asked == 2
  end, "prompted again")
  eq(
    { "allow once", "always allow", "Something else", "reject" },
    vim.tbl_map(asked[2].opts.format_item, asked[2].items),
    "bare names"
  )
  asked[2].cb(asked[2].items[1])

  -- A request to open a link (an MCP server's sign-in, from Codex): allowing it opens nothing,
  -- so the link is shown, opened from the prompt, and the request asked again.
  local open, opened = vim.ui.open, {}
  vim.ui.open = function(url)
    opened[#opened + 1] = url
  end
  options = {
    { id = "accept", name = "Allow", kind = "allow_once" },
    { id = "decline", name = "Deny", kind = "reject_once" },
    { id = "cancel", name = "Cancel", kind = "reject_once" },
  }
  local url = "https://example.com/connect?app=github"
  local input = { serverName = "codex_apps", description = "Sign in to GitHub", url = url }
  permission.push({
    root = root,
    id = "url",
    title = "Open MCP server URL?",
    description = input.description,
    options = options,
    input = input,
  })
  vim.cmd("DevPermission")
  wait(function()
    return #asked == 3
  end, "prompted for the link")
  eq("dev: Open MCP server URL?\nSign in to GitHub\n" .. url, asked[3].opts.prompt, "the link is shown")
  eq(
    { "open the link     in the browser, then answer here", "allow once", "reject", "reject        Cancel" },
    vim.tbl_map(asked[3].opts.format_item, asked[3].items),
    "labels of a link request"
  )
  replies = #received("dev/permissionReply")
  asked[3].cb(asked[3].items[1])
  wait(function()
    return #asked == 4
  end, "asked again once the link is opened")
  eq({ url }, opened, "opened")
  eq(replies, #received("dev/permissionReply"), "not answered by opening")
  asked[4].cb(asked[4].items[2])
  wait(function()
    return #received("dev/permissionReply") == replies + 1
  end, "answered")
  eq("accept", received("dev/permissionReply")[replies + 1].params.option_id, "allowed")
  -- No link to open in what is not one.
  eq(nil, permission.link({ input = { url = "file:///etc/passwd" } }), "only what a browser opens")
  vim.ui.open = open
  vim.ui.select = real
end)

test("permission prompt in fzf-lua: sized to its text, a long command wrapped, a tall one in a preview", function()
  local permission = require("dev.permission")
  local shown = {}
  package.loaded["fzf-lua"] = {
    fzf_exec = function(items, opts)
      shown[#shown + 1] = { items = items, opts = opts }
    end,
    actions = {
      act = function(selected, opts)
        opts.actions.default(selected)
      end,
    },
  }
  local columns, rows = vim.o.columns, vim.o.lines
  vim.o.columns, vim.o.lines = 100, 30
  local options = {
    { id = "reject", name = "No", kind = "reject_once" },
    { id = "always", name = "Yes, and don't ask again for git commands", kind = "allow_always" },
    { id = "once", name = "Yes", kind = "allow_once" },
  }
  local replies = #received("dev/permissionReply")
  local function ask(id, title)
    permission.push({ root = root, id = id, title = title, options = options })
    local n = #shown
    vim.cmd("DevPermission")
    wait(function()
      return #shown == n + 1
    end, "prompted: " .. id)
    return shown[#shown]
  end
  local function answer(s, i)
    local n = #received("dev/permissionReply")
    s.opts.fn_selected(i and { s.items[i] }, s.opts)
    wait(function()
      return #received("dev/permissionReply") == n + 1
    end, "answered")
    return received("dev/permissionReply")[n + 1].params.option_id
  end
  local always = "always allow  don't ask again for git commands"

  local s = ask("fs", "git status")
  eq({ "1 allow once", "2 " .. always, "3 reject" }, s.items, "options, labelled and ordered")
  eq("git status", s.opts.fzf_opts["--header"], "the title as the header")
  eq(#always + 5, s.opts.winopts.width, "as wide as the longest line, plus fzf's columns")
  eq(4 + 1 + 3, s.opts.winopts.height, "border, prompt, separator, one header line, three options")
  eq("always", answer(s, 2), "always allow answered")

  local long = ("word "):rep(40):sub(1, -2)
  s = ask("fl", "cat > f <<'EOF'\n" .. long .. "\nEOF")
  local header = vim.split(s.opts.fzf_opts["--header"], "\n")
  local room = vim.o.columns - 2 - 5
  local widest = 0
  for _, line in ipairs(header) do
    ok(vim.api.nvim_strwidth(line) <= room, "fits: " .. line)
    widest = math.max(widest, vim.api.nvim_strwidth(line))
  end
  eq(widest + 5, s.opts.winopts.width, "as wide as its widest wrapped line")
  ok(s.opts.winopts.width <= vim.o.columns - 2, "within the editor")
  eq("cat > f <<'EOF'", header[1], "first line")
  eq("EOF", header[#header], "last line")
  ok(#header > 3, "the long line wrapped")
  eq(long, table.concat(vim.list_slice(header, 2, #header - 1), " "), "nothing lost")
  eq(4 + #header + 3, s.opts.winopts.height, "as tall as its lines")
  eq("once", answer(s, 1), "allow once answered")

  local tall = {}
  for i = 1, 40 do
    tall[i] = "echo " .. i
  end
  s = ask("ft", table.concat(tall, "\n"))
  eq(nil, s.opts.fzf_opts["--header"], "no header")
  eq(vim.o.lines - vim.o.cmdheight - 2, s.opts.winopts.height, "as tall as the editor allows")
  local file = s.opts.preview:match("^cat '(.*)'$")
  eq(tall, vim.fn.readfile(file), "the whole command in the preview")
  s.opts.fn_selected(nil, s.opts)
  wait(function()
    return permission.unprompted(root)
  end, "dismissed")
  eq(0, vim.fn.filereadable(file), "its file removed")
  eq("reject", answer(ask("ft"), 3), "asked again, rejected")
  eq(replies + 3, #received("dev/permissionReply"), "one reply each")

  vim.o.columns, vim.o.lines = columns, rows
  package.loaded["fzf-lua"] = nil
end)

local plugins = require("dev.plugins")

--- A `dev/plugins` answer: `hippo` connected to claude, not to opencode, unsupported by gone,
--- unknown to pi; `other` unsupported by claude, unknown elsewhere.
local function plugin_snapshot(opts)
  opts = opts or {}
  local function h(harness, state, extra)
    return vim.tbl_extend("force", {
      harness = harness,
      plugin_harness = harness,
      state = state,
      declined = false,
      offer = state == "not_connected",
      unsupported_shown = false,
    }, extra or {})
  end
  local function plugin(name, statusline, harnesses)
    return {
      name = name,
      list = { name, "list" },
      connect = { name, "connect", "{harness}" },
      connect_args = vim.empty_dict(),
      harness_names = vim.empty_dict(),
      statusline = statusline or vim.NIL,
      error = vim.NIL,
      harnesses = harnesses,
    }
  end
  return {
    config = base .. "/config.toml",
    error = opts.error or vim.NIL,
    plugins = opts.none and {} or {
      plugin("hippo", opts.statusline, {
        h("claude", "connected"),
        h("opencode", opts.opencode or "not_connected", opts.opencode_extra),
        h("gone", "unsupported"),
        h("pi", "unknown"),
      }),
      plugin("other", opts.other_statusline, {
        h("claude", "unsupported"),
        h("opencode", "unknown"),
        h("gone", "unknown"),
        h("pi", "unknown"),
      }),
    },
  }
end

local function set_plugins(snapshot)
  assert(client():request_sync("test/plugins", { snapshot = snapshot, changed = true }, 2000))
  wait(function()
    return plugins.snapshot
      and vim.deep_equal(plugins.snapshot.plugins, snapshot.plugins)
      and plugins.snapshot.error == snapshot.error
  end, "the plugins")
end

local function offer(plugin, harness)
  assert(
    client():request_sync("test/offer", { root = root, session = "main", plugin = plugin, harness = harness }, 2000)
  )
end

--- Records `vim.ui.select` calls instead of answering them; `done()` puts the stub back.
local function recording()
  local real, asked = vim.ui.select, {}
  vim.ui.select = function(items, opts, cb)
    asked[#asked + 1] = { items = items, opts = opts, cb = cb }
  end
  return asked, function()
    vim.ui.select = real
  end
end

local function said(msg)
  return function()
    return vim.iter(notifications):any(function(n)
      return n.msg == msg
    end)
  end
end

test("plugins: an older daemon knows none: :DevPlugins says one line, no marks, Claude Code's status line", function()
  vim.api.nvim_set_current_win(editor_win())
  vim.cmd.edit(main)
  eq(false, plugins.supported, "dev/plugins refused")
  local before = #notifications
  vim.cmd("DevPlugins")
  eq(before + 1, #notifications, "one line")
  eq("dev: this daemon has no plugins: update it and :DevRestart", notifications[#notifications].msg, "said")
  eq(nil, plugins.marks("claude"), "no marks")
  eq({}, plugins.statuslines(), "no plugin status line: Claude Code's is used")
end)

test("plugins: the agent picker marks the plugins connected to each harness, missing or unsupported", function()
  set_plugins(plugin_snapshot())
  eq(true, plugins.supported, "known")
  selects.agent_shown = nil
  dev.pick_agent_for(root, function() end)
  wait(function()
    return selects.agent_shown ~= nil
  end, "the picker")
  local shown = selects.agent_shown
  ok(shown[1]:find("Claude Code.*  hippo ✓  other ✗ unsupported$"), shown[1])
  ok(shown[2]:find("OpenCode.*  hippo ·not connected$"), "nothing for unknown: " .. shown[2])
  selects.agent_shown = nil
end)

test("plugins: an offer is asked once the user paused, once; yes connects and says the restart", function()
  local permission = require("dev.permission")
  local asked, done = recording()
  set_plugins(plugin_snapshot())
  local connects = #received("dev/plugin/connect")
  offer("hippo", "opencode")
  offer("hippo", "opencode")
  wait(function()
    return #asked == 1
  end, "the offer")
  vim.wait(permission.PAUSE + 100)
  eq(1, #asked, "asked once")
  eq("dev.plugin", asked[1].opts.kind, "kind")
  eq("dev: connect hippo to OpenCode? it edits OpenCode's own config (y/n)", asked[1].opts.prompt, "question")
  eq({ "yes", "no" }, asked[1].items, "answers")
  asked[1].cb("yes")
  wait(function()
    return #received("dev/plugin/connect") == connects + 1
  end, "connect")
  eq(
    { plugin = "hippo", harness = "opencode", confirm = true },
    received("dev/plugin/connect")[connects + 1].params,
    "confirmed"
  )
  wait(said("dev: hippo connected to OpenCode; its agents restart with your next prompt"), "the result")
  wait(function()
    return plugins.marks("opencode") == "hippo ✓"
  end, "the state follows")
  done()
end)

test("plugins: no declines and says how to ask again; a failed connect says the plugin's error and hint", function()
  local asked, done = recording()
  set_plugins(plugin_snapshot())
  local declines, connects = #received("dev/plugin/decline"), #received("dev/plugin/connect")
  offer("hippo", "opencode")
  wait(function()
    return #asked == 1
  end, "the offer")
  asked[1].cb("no")
  wait(function()
    return #received("dev/plugin/decline") == declines + 1
  end, "decline")
  eq({ plugin = "hippo", harness = "opencode" }, received("dev/plugin/decline")[declines + 1].params, "declined")
  wait(said("dev: hippo stays off OpenCode; :DevPlugins connects it, or asks again when its agents start"), "line")
  eq(connects, #received("dev/plugin/connect"), "nothing connected")

  set_plugins(plugin_snapshot({ opencode_extra = { fails = { "no such harness", "try fake" } } }))
  offer("hippo", "opencode")
  wait(function()
    return #asked == 2
  end, "asked again")
  asked[2].cb("yes")
  wait(function()
    return vim.iter(notifications):any(function(n)
      return n.msg == "dev: hippo not connected to OpenCode: no such harness · try fake"
        and n.level == vim.log.levels.ERROR
    end)
  end, "error and hint")
  -- Dismissed: neither yes nor no, nothing told.
  offer("hippo", "opencode")
  wait(function()
    return #asked == 3
  end, "asked")
  asked[3].cb(nil)
  vim.wait(100)
  eq(declines + 1, #received("dev/plugin/decline"), "a dismiss declines nothing")
  done()
end)

test("plugins: an offer waits while the user types and while a permission prompt is open", function()
  local permission = require("dev.permission")
  local asked, done = recording()
  set_plugins(plugin_snapshot())
  local get_mode = vim.api.nvim_get_mode
  vim.api.nvim_get_mode = function()
    return { mode = "i", blocking = false }
  end
  offer("hippo", "opencode")
  vim.wait(permission.PAUSE + 150)
  eq(0, #asked, "not while typing")
  vim.api.nvim_get_mode = get_mode
  vim.api.nvim_feedkeys(vim.keycode("<Esc>"), "x", false)
  wait(function()
    return #asked == 1
  end, "asked once back in normal mode")
  asked[1].cb(nil)

  local options = { { id = "allow", name = "Allow once", kind = "allow_once" } }
  permission.push({ root = root, id = "plug-perm", title = "Edit", options = options })
  wait(function()
    return #asked == 2
  end, "the permission prompt")
  eq("dev.permission", asked[2].opts.kind, "a permission first")
  offer("hippo", "opencode")
  vim.wait(permission.PAUSE + 150)
  eq(2, #asked, "not over a permission prompt")
  asked[2].cb(options[1])
  wait(function()
    return #asked == 3
  end, "asked once the permission is answered")
  eq("dev.plugin", asked[3].opts.kind, "the offer")
  asked[3].cb(nil)
  done()
end)

test("plugins: another editor answered meanwhile: an offer put off is dropped, a yes connects nothing", function()
  local permission = require("dev.permission")
  local asked, done = recording()
  set_plugins(plugin_snapshot())
  local connects = #received("dev/plugin/connect")
  local get_mode = vim.api.nvim_get_mode
  vim.api.nvim_get_mode = function()
    return { mode = "i", blocking = false }
  end
  offer("hippo", "opencode")
  vim.wait(50)
  set_plugins(plugin_snapshot({ opencode = "connected" }))
  vim.api.nvim_get_mode = get_mode
  vim.api.nvim_feedkeys(vim.keycode("<Esc>"), "x", false)
  vim.wait(permission.PAUSE + 150)
  eq(0, #asked, "connected by another editor: not asked")

  set_plugins(plugin_snapshot())
  offer("hippo", "opencode")
  wait(function()
    return #asked == 1
  end, "asked")
  set_plugins(plugin_snapshot({ opencode = "connected" }))
  asked[1].cb("yes")
  wait(said("dev: hippo already connected to OpenCode"), "already")
  eq(connects, #received("dev/plugin/connect"), "nothing run again")

  set_plugins(plugin_snapshot())
  offer("hippo", "opencode")
  wait(function()
    return #asked == 2
  end, "asked again")
  set_plugins(plugin_snapshot({ opencode_extra = { declined = true, offer = false } }))
  local declines = #received("dev/plugin/decline")
  asked[2].cb("no")
  vim.wait(100)
  eq(declines, #received("dev/plugin/decline"), "declined by another editor: not again")
  done()
end)

test("plugins: the status pane runs the plugins' status lines without a shell, once, over Claude Code's", function()
  local sl = require("dev.statusline")
  local script, runs = base .. "/plugin-status", base .. "/plugin-status-runs"
  vim.fn.writefile({
    "#!/bin/sh",
    "cat > /dev/null",
    ('echo "$1" >> %s'):format(runs),
    'echo "$1 ${FAKE_PIXEL:-none}"',
  }, script)
  vim.fn.setfperm(script, "rwxr-xr-x")
  local dir = base .. "/claude-dup"
  vim.fn.mkdir(dir, "p")
  -- The same command as the hippo plugin's.
  vim.fn.writefile(
    { vim.json.encode({ statusLine = { type = "command", command = ("FAKE_PIXEL=1 %s a"):format(script) } }) },
    dir .. "/settings.json"
  )
  local env = vim.env.CLAUDE_CONFIG_DIR
  vim.env.CLAUDE_CONFIG_DIR = dir
  set_plugins(plugin_snapshot({
    statusline = { command = { script, "a" }, env = { FAKE_PIXEL = "1" } },
    other_statusline = { command = { script, "b" }, env = vim.empty_dict() },
  }))
  local hippo_line = { cmd = { script, "a" }, env = { FAKE_PIXEL = "1" } }
  local other_line = { cmd = { script, "b" } }
  eq({ { hippo_line, other_line }, 1 }, { dev.status_resolver(nil)(root) }, "the plugins', in their order")
  eq({ "mine", 1 }, { dev.status_resolver({ command = "mine" })(root) }, "an explicit command first")
  eq({}, { dev.status_resolver({ opencode = false })(root) }, "none for this harness")
  eq({ { hippo_line, other_line }, 5 }, { dev.status_resolver({ interval = 5 })(root) }, "its interval")
  eq({ { hippo_line, other_line }, 1 }, { dev.status_resolver({ claude = { command = "x" } })(root) }, "another's set")

  local resolve = dev.status_resolver(nil)
  sl.opts = {
    interval = 1,
    resolve = resolve,
    context = dev.status_context,
    working = function()
      return false
    end,
  }
  panel.close()
  panel.open(root)
  local function pane_lines()
    for _, win in ipairs(vim.api.nvim_tabpage_list_wins(0)) do
      local l = vim.api.nvim_buf_get_lines(vim.api.nvim_win_get_buf(win), 0, -1, false)
      if l[1] and l[1]:match("^a ") then
        return l
      end
    end
  end
  wait(function()
    return vim.deep_equal({ "a 1", "b none" }, pane_lines())
  end, "one line per plugin, its env, no shell")
  eq({ "a", "b" }, vim.fn.sort(vim.fn.readfile(runs)), "each run once, side by side")

  -- No plugin status line: Claude Code's, the same command, run once.
  set_plugins(plugin_snapshot())
  wait(function()
    return vim.deep_equal({ "a 1" }, pane_lines())
  end, "Claude Code's")
  vim.wait(200)
  eq({ "a", "a", "b" }, vim.fn.sort(vim.fn.readfile(runs)), "run once more")
  set_plugins(plugin_snapshot({ statusline = { command = { script, "a" }, env = { FAKE_PIXEL = "1" } } }))
  vim.wait(300)
  eq({ "a", "a", "a", "b" }, vim.fn.sort(vim.fn.readfile(runs)), "the plugin's again: one run, not one each")
  ok(vim.deep_equal({ "a 1" }, pane_lines()), "once in the pane")

  vim.env.CLAUDE_CONFIG_DIR = env
  sl.opts = { interval = 1, context = sl.opts.context }
  input.refresh()
  panel.close()
end)

test(":DevPlugins lists plugins by harness and acts per line: connect once confirmed, ask again, refresh", function()
  vim.api.nvim_set_current_win(editor_win())
  vim.cmd.edit(main)
  set_plugins(plugin_snapshot({ opencode_extra = { declined = true, offer = false } }))
  vim.cmd("DevPlugins")
  local buf = vim.api.nvim_get_current_buf()
  local function view()
    return vim.api.nvim_buf_get_lines(buf, 0, -1, false)
  end
  wait(function()
    return vim.tbl_contains(view(), "↻ refresh")
  end, "the view")
  eq({
    "config  " .. vim.fn.fnamemodify(base .. "/config.toml", ":~"),
    "",
    "hippo  Claude Code  ✓ connected",
    "hippo  OpenCode     · not connected, declined   <CR> connect · a ask again later",
    "hippo  Gone         ✗ unsupported",
    "hippo  pi           ? unknown",
    "other  Claude Code  ✗ unsupported",
    "other  OpenCode     ? unknown",
    "other  Gone         ? unknown",
    "other  pi           ? unknown",
    "",
    "↻ refresh",
  }, view(), "plugins by harness")
  local forgets, connects, lists =
    #received("dev/plugin/forget"), #received("dev/plugin/connect"), #received("dev/plugins")
  vim.api.nvim_win_set_cursor(0, { 3, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  vim.api.nvim_feedkeys("a", "x", false)
  vim.wait(100)
  eq(connects, #received("dev/plugin/connect"), "nothing to do for a connected one")
  vim.api.nvim_win_set_cursor(0, { 4, 0 })
  vim.api.nvim_feedkeys("a", "x", false)
  wait(function()
    return #received("dev/plugin/forget") == forgets + 1
  end, "forget")
  eq({ plugin = "hippo", harness = "opencode" }, received("dev/plugin/forget")[forgets + 1].params, "asked again later")
  wait(function()
    return view()[4] == "hippo  OpenCode     · not connected   <CR> connect"
  end, "live")
  selects.confirm, selects.confirm_shown = "no", nil
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  eq("dev: connect hippo to OpenCode? it edits OpenCode's own config", selects.confirm_shown[1], "confirmation")
  vim.wait(100)
  eq(connects, #received("dev/plugin/connect"), "not without a yes")
  selects.confirm = "yes"
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return view()[4] == "hippo  OpenCode     ✓ connected"
  end, "connected, live")
  eq(connects + 1, #received("dev/plugin/connect"), "connected once")
  vim.api.nvim_win_set_cursor(0, { 5, 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  vim.wait(100)
  eq(connects + 1, #received("dev/plugin/connect"), "nothing for unsupported")
  vim.api.nvim_feedkeys("r", "x", false)
  wait(function()
    return #received("dev/plugins") > lists
  end, "refresh")
  eq({ refresh = true }, received("dev/plugins")[#received("dev/plugins")].params, "read again")
  vim.api.nvim_win_set_cursor(0, { #view(), 0 })
  vim.api.nvim_feedkeys(vim.keycode("<CR>"), "x", false)
  wait(function()
    return #received("dev/plugins") > lists + 1
  end, "the refresh line")

  set_plugins({ config = base .. "/config.toml", error = base .. "/config.toml: bad toml", plugins = {} })
  wait(function()
    return view()[1] == "config  " .. base .. "/config.toml: bad toml"
  end, "the config's error")
  vim.api.nvim_feedkeys("q", "x", false)
  ok(not vim.api.nvim_buf_is_valid(buf), "closed")
  selects.confirm = nil
end)

-- Last: the session it makes stays shown.
test(":DevTakeover takes over a mirrored session of a peer in the local workspace, once confirmed", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(vim.fn.fnameescape(main))
  selects.session = function(items)
    return items[1]
  end
  selects.session_shown, selects.confirm, selects.confirm_shown = nil, "take over", nil
  local before = #received("dev/session/create")
  vim.cmd("DevTakeover")
  wait(function()
    return #received("dev/session/create") == before + 1
  end, "asked: " .. vim.inspect(selects.session_shown))
  eq({ "home  /srv/proj  oak  unreachable" }, selects.session_shown.items)
  eq(
    "dev: take over oak of home:/srv/proj here? The one there is closed once home is reached",
    selects.confirm_shown[1]
  )
  local sent = received("dev/session/create")
  eq({ root = root, mode = "takeover", peer = "home", from = "/srv/proj", source = "oak" }, sent[#sent].params)
  selects.confirm = nil
end)

test("a tree of a workspace is not subscribed to as a conversation of its own", function()
  local home = base .. "/spanning"
  local tree = home .. "/tree"
  vim.fn.mkdir(tree .. "/.git", "p")
  home, tree = vim.uv.fs_realpath(home), vim.uv.fs_realpath(tree)
  require("dev.workspace").changed({
    workspaces = { { name = "spanning", kind = "made", home = home, trees = { { path = tree } } } },
  })
  eq(home, dev_client.home(tree))
  local c = assert(dev_client.ensure(tree))
  wait(function()
    return c.initialized
  end, "its client")
  local function asked()
    return vim.tbl_filter(function(m)
      return m.method == "dev/subscribe"
    end, assert(c:request_sync("test/received", {}, 2000)).result)
  end
  -- What it asks at its start is in by the time this is answered.
  assert(c:request_sync("dev/agents", {}, 2000))
  eq({}, asked(), "its workspace's conversation is the home's")
  require("dev.workspace").changed({ workspaces = {} })
end)

-- Last: the session it makes on the peer stays.
test("a tree cut from a branch of another host says when that branch moved, and is rebased onto it", function()
  local ws = require("dev.workspace")
  local function tree(origin)
    origin = vim.tbl_extend("force", { host = "home", branch = "feat/x", start = ("a"):rep(40) }, origin)
    return { path = root, branch = "feat/x-mac", origin = origin }
  end
  eq(nil, ws.base_moved(tree({})), "on top of it")
  eq(nil, ws.base_moved({ path = root }), "cut from nothing elsewhere")
  eq("base moved on home · 3 behind", ws.base_moved(tree({ behind = 3, rewritten = false })))
  eq("base rewritten on home", ws.base_moved(tree({ behind = 1, rewritten = true })))
  eq("base feat/x gone on home", ws.base_moved(tree({ gone = true })))
  eq("base moved · 1 behind", ws.base_moved(tree({ host = vim.NIL, behind = 1 })), "a host not reached")
  eq({ "[base moved on home · 3 behind]" }, ws.marks(tree({ behind = 3 })))
  notifications = {}
  ws.rebase(tree({ behind = 3 }))
  wait(function()
    return (messages()[#messages()] or ""):find("2 commits now on top of feat/x of home", 1, true) ~= nil
  end, "rebased: " .. vim.inspect(messages()))
  local asked = received("dev/tree/rebase")
  eq(root, asked[#asked].params.path)
end)

test("a session on another host works there in a tree of its own, on a new branch that targets the one here", function()
  vim.api.nvim_set_current_win(main_win)
  vim.cmd.edit(vim.fn.fnameescape(main))
  panel.open(root)
  vim.api.nvim_set_current_win(main_win)
  local remote = "dev://home/srv/proj"
  local here = { { name = "proj", home = root, trees = { { path = root, repo = "o/r", branch = "feat/x" } } } }
  assert(client():request_sync("test/workspaces", { here = here }, 2000))
  local ui_input, asked = vim.ui.input, nil
  vim.ui.input = function(opts, cb)
    asked = opts
    cb(opts.default)
  end
  local function there(method)
    local all = assert(dev_client.get(remote):request_sync("test/received", {}, 2000)).result
    return vim.tbl_filter(function(m)
      return m.method == method
    end, all)
  end
  local function ran()
    local last = messages()[#messages()] or ""
    return dev_client.pinned == remote and last:find("runs on home", 1, true) ~= nil
  end

  -- Where its branch starts is asked: the default branch of each repository, then the trees.
  local pick_session, start = selects.session, 2
  selects.session = function(items, opts)
    return opts.kind == "dev.session.tree" and items[start] or nil
  end
  notifications = {}
  require("dev.peers").elsewhere(root, { blank = true })
  wait(ran, "a blank one: " .. vim.inspect(messages()))
  eq(
    { "o/r  its default branch, as GitHub has it", vim.fs.basename(root) .. "  feat/x" },
    selects.session_shown.items,
    "the starts offered"
  )
  eq("dev: new branch on home, from feat/x: ", asked.prompt)
  local head = received("dev/tree/head")
  eq({ path = root, bundle = true }, head[#head].params, "what the tree here has, with what GitHub lacks")
  local made = received("dev/workspace/create")
  eq(
    { host = "home", name = "proj", of = { host = "feedbeef", home = root, name = "proj" } },
    made[#made].params,
    "its workspace there, made for the one here"
  )
  local linked = received("dev/workspace/satellite")
  eq(
    { workspace = "proj", satellite = { host = "feedbeef", home = "/srv/proj" } },
    linked[#linked].params,
    "the one here is told where its sessions there are"
  )
  local added = received("dev/workspace/addTree")
  eq({
    host = "home",
    workspace = "proj",
    repo = "o/r",
    branch = "feat/x-home",
    base = "feat/x",
    start = ("a"):rep(40),
    bundle = "QlVORExF",
    from = { host = "feedbeef", tree = root, branch = "feat/x" },
  }, added[#added].params, "with what it is cut from, for the other host to follow it")
  local created = there("dev/session/create")
  eq({ root = remote, mode = "blank" }, created[#created].params)
  ok(
    messages()[#messages()]:find(" runs on home, in /srv/proj/r on feat/x-home, which targets feat/x", 1, true),
    messages()[#messages()]
  )
  vim.cmd("DevPeer!")

  notifications = {}
  require("dev.peers").elsewhere(root, {})
  wait(ran, "a fork: " .. vim.inspect(messages()))
  local got = there("dev/session/receive")
  local params = got[#got].params
  ok(params.fork, "the one here goes on")
  ok(vim.startswith(params.seed, "SEED\n\n[This session is a fork"), "where it works is told: " .. params.seed)
  ok(params.seed:find("feat/x-home", 1, true), "its branch: " .. params.seed)
  vim.cmd("DevPeer!")

  -- From the default branch of the repository: GitHub's, nothing of this host goes along.
  start = 1
  notifications = {}
  require("dev.peers").elsewhere(root, { blank = true })
  wait(ran, "from the default branch: " .. vim.inspect(messages()))
  eq("dev: new branch on home, from main: ", asked.prompt)
  head = received("dev/tree/head")
  eq({ path = root, bundle = false }, head[#head].params, "no bundle asked")
  added = received("dev/workspace/addTree")
  eq(
    { host = "home", workspace = "proj", repo = "o/r", branch = "main-home", base = "main" },
    added[#added].params,
    "its branch starts at main as GitHub has it and targets it"
  )
  vim.cmd("DevPeer!")
  vim.ui.input = ui_input
  selects.session = pick_session

  -- The sessions that run there, in the workspace made for this one: a workspace of that host
  -- that only has its name is another one.
  local theirs = {
    { name = "proj", home = "/srv/other", trees = {} },
    { name = "proj-2", home = "/srv/proj", trees = {}, of = { host = "feedbeef", home = root, name = "proj" } },
  }
  assert(client():request_sync("test/workspaces", { here = here, home = theirs }, 2000))
  local ui_select, offered = vim.ui.select, nil
  vim.ui.select = function(items, opts, cb)
    offered = vim.tbl_map(opts.format_item, items)
    cb(items[#items])
  end
  require("dev.peers").sessions(root)
  wait(function()
    return offered ~= nil and dev_client.pinned == remote
  end, "one of them shown: " .. vim.inspect(offered))
  ok(offered[1]:find("^home  main  "), "by host and name: " .. offered[1])
  vim.ui.select = ui_select
  vim.cmd("DevPeer!")
  assert(client():request_sync("test/workspaces", { off = true }, 2000))
end)

for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
  c:stop(true)
end

io.stdout:write(("%d passed, %d failed\n"):format(passed, #failures))
vim.fn.delete(base, "rf")
os.exit(#failures == 0 and 0 or 1)
