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
    fail(("%s:\nexpected: %s\nactual:   %s"):format(what or "values differ", vim.inspect(expected), vim.inspect(actual)))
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
    print("ok   " .. name)
  else
    failures[#failures + 1] = name
    print("FAIL " .. name .. "\n" .. err)
  end
end

local notifications = {}
vim.notify = function(msg, level)
  notifications[#notifications + 1] = { msg = msg, level = level }
end

-- Agent questions answer "opencode" at once; permission questions answer after a delay, the
-- first with its first option and the second dismissed.
local selects = { agent = 0, permission = {} }
local open_selects, overlapped = 0, false
vim.ui.select = function(items, opts, cb)
  if opts.kind == "dev.agent" then
    selects.agent = selects.agent + 1
    cb(items[2])
    return
  end
  local perms = selects.permission
  perms[#perms + 1] = opts.prompt
  open_selects = open_selects + 1
  overlapped = overlapped or open_selects > 1
  local first = #perms == 1
  vim.defer_fn(function()
    open_selects = open_selects - 1
    cb(first and items[1] or nil)
  end, 50)
end

local dev = require("dev")
local dev_client = require("dev.client")
local activity = require("dev.activity")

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

-- Every line the activity buffer ever held, to check transient states.
local seen = {}

local main = root .. "/src/main.lua"
local main_buf

local turn1 = {
  "── sketch  fix it  (1 file, +2 -0)",
  "Let me think.",
  "Ok.",
  "Hello world",
  "second line",
  "✓ edit  src/main.lua:2",
  "✗ execute  cargo test --all  failed",
  "  ✓ read",
  "  ✓ edit",
  "  ● test",
  "after plan",
  "✓ permission: Allow once",
  "✗ permission: dismissed",
  "── end_turn",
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
  eq("src/main.lua:1:1: error: bad\nsrc/main.lua:2:5: warning: unused value [lua_ls]", params.diagnostics, "diagnostics")
  eq({ "local x = 2 -- sketch", "return x" }, vim.fn.readfile(main), "buffer written before sending")
  ok(not vim.bo[main_buf].modified, "buffer not modified after send")
  eq(1, selects.agent, "agent asked once")
  eq({ "opencode" }, vim.fn.readfile(vim.fn.stdpath("state") .. "/dev/agent"), "agent choice persisted")
end)

test("activity view streams the turn and updates lines in place", function()
  wait(function()
    return activity.visible(root)
  end, "activity window opened")
  eq(main_buf, vim.api.nvim_get_current_buf(), "focus stays in the file")
  eq("OpenCode working", dev.status(), "status while working")
  wait(function()
    return #selects.permission >= 1
  end, "permission prompt")
  eq("OpenCode waiting for permission", dev.status(), "status while waiting")
  wait(has_line("── end_turn"), "turn end", 8000)
  eq(turn1, lines(), "activity buffer")
  ok(seen["○ edit  src/main.lua:2  pending"] and seen["● edit  src/main.lua:2  in_progress"], "tool call states were shown")
  ok(seen["Hel"] and seen["Hello wor"], "chunks were streamed")
  eq("OpenCode idle", dev.status(), "status after the turn")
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
  ok(dimmed(1) and dimmed(2), "thought lines highlighted")
  ok(not dimmed(3), "message line not highlighted")
end)

test("permission requests queue and round trip", function()
  ok(not overlapped, "two permission prompts were open at once")
  eq({ "dev: Run tests", "dev: Write file" }, selects.permission, "prompts")
  local replies = vim.tbl_map(function(m)
    return m.params
  end, received("dev/permissionReply"))
  eq({
    { root = root, id = "p1", option_id = "allow" },
    { root = root, id = "p2", option_id = vim.NIL },
  }, replies, "replies")
end)

test("buffers edited by the agent are reloaded", function()
  wait(function()
    return vim.api.nvim_buf_get_lines(main_buf, 0, 1, false)[1] == "edited by agent"
  end, "reload")
end)

test("<CR> on a tool call opens its location in the previous window", function()
  local win = vim.fn.win_findbuf(activity.buf(root))[1]
  vim.api.nvim_set_current_win(win)
  local row = vim.fn.index(lines(), "✓ edit  src/main.lua:2") + 1
  vim.api.nvim_win_set_cursor(win, { row, 0 })
  vim.fn.maparg("<CR>", "n", false, true).callback()
  eq(main_buf, vim.api.nvim_get_current_buf(), "buffer")
  eq(2, vim.api.nvim_win_get_cursor(0)[1], "line")
  ok(vim.api.nvim_get_current_win() ~= win, "left the activity window")
end)

test("resubscribing rebuilds the view from the replayed events", function()
  dev_client.subscribe(root)
  wait(function()
    return #received("dev/subscribe") == 2 and #lines() == #turn1 - 2
  end, "rebuild")
  local expected = vim.tbl_filter(function(l)
    return not l:find("permission")
  end, turn1)
  eq(expected, lines(), "rebuilt activity buffer")
  eq("OpenCode idle", dev.status(), "status from the subscribed session")
end)

test("ask sends a raw prompt with the saved agent", function()
  local before = #lines()
  dev.ask("what?")
  wait(has_line("✗ error: something went wrong"), "error line")
  wait(function()
    return lines()[#lines()] == "── end_turn" and #lines() > before + 1
  end, "turn end")
  eq({ "", "── ask  what?", "answer", "✗ error: something went wrong", "── end_turn" }, vim.list_slice(lines(), before + 1), "ask turn")
  local params = received("dev/send")[2].params
  eq({ root = root, note = "what?", raw = true, agent = "opencode" }, params, "params")
  eq(1, selects.agent, "agent not asked again")
end)

test("ask without text composes in a buffer and sends on write", function()
  local origin = vim.api.nvim_get_current_win()
  local n = #received("dev/send")
  dev.ask()
  local buf = vim.api.nvim_get_current_buf()
  eq("dev://ask", vim.api.nvim_buf_get_name(buf), "compose buffer is current")
  vim.cmd.stopinsert()
  vim.api.nvim_buf_set_lines(buf, 0, -1, false, { "why?", "", "```rs", "fn f() {}", "```" })
  vim.cmd.write()
  eq(0, #vim.fn.win_findbuf(buf), "compose window closed")
  eq(origin, vim.api.nvim_get_current_win(), "focus back on the origin window")
  wait(function()
    return #received("dev/send") == n + 1
  end, "compose send")
  local note = "why?\n\n```rs\nfn f() {}\n```"
  eq(note, received("dev/send")[n + 1].params.note, "multi-line note")
  wait(has_line("```rs"), "multi-line question shown in the activity view")
  wait(function()
    return lines()[#lines()] == "── end_turn"
  end, "compose turn end")
end)

test("request errors are notified", function()
  notifications = {}
  dev.send("nothing")
  wait(function()
    return #notifications > 0
  end, "notification")
  eq({ msg = "dev: nothing to send", level = vim.log.levels.ERROR }, notifications[1], "notification")
end)

test("reset drops the session", function()
  vim.cmd("DevReset")
  wait(function()
    return dev.status() == ""
  end, "status cleared")
end)

test("toggle closes and reopens the activity window", function()
  vim.cmd("DevActivity")
  ok(not activity.visible(root), "closed")
  vim.cmd("DevActivity")
  ok(activity.visible(root), "opened")
end)

test("status pane renders the command's coloured output under the activity view", function()
  local sl = require("dev.statusline")
  sl.opts = {
    command = [[cat; printf '\n\033[38;2;255;0;0mred\033[0m plain']],
    interval = 1,
    context = function(r)
      return { cwd = r }
    end,
  }
  vim.cmd("DevActivity")
  vim.cmd("DevActivity")
  local pane
  wait(function()
    for _, w in ipairs(vim.api.nvim_list_wins()) do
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
  vim.cmd("DevActivity")
  wait(function()
    return not vim.api.nvim_win_is_valid(pane)
  end, "pane closes with the activity window")
  sl.opts.command = nil
  vim.cmd("DevActivity")
end)

test("restart stops the daemon and resubscribes with a new client", function()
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

for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
  c:stop(true)
end

print(("%d passed, %d failed"):format(passed, #failures))
vim.fn.delete(base, "rf")
os.exit(#failures == 0 and 0 or 1)
