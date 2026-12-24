-- Fake dev-ls for the tests: speaks the `dev/*` protocol over stdio with canned behaviour.
-- Run as `nvim --clean -l tests/fake_server.lua`. `test/received` returns the params of every
-- request and notification received so far.

local uv = vim.uv

local stdin = uv.new_pipe(false)
local stdout = uv.new_pipe(false)
stdin:open(0)
stdout:open(1)

local received = {}
local seq = 0
local busy = false
local retained = {}
local permission_waiters = {}
-- Sends waiting for the running turn: `{ id, msg }` in order; `queue_id` and `client_id` are
-- those of the turn being started.
local queued = {}
local next_queue_id = 0
local queue_id, client_id
local release
local cancelled = false
-- A cancel came while the turn it stops was on its way to its wait: it is taken there.
local cancelling = false
-- How `dev/cancel` reports the sends it drops: "updates" before the failed `dev/send`s,
-- "errors" after them, or "mixed".
local cancel_order = "updates"
-- Merged into the session `dev/subscribe` returns.
local session_extra = {}
-- What `dev/switch` answers; set by `test/switch`.
local switching
-- What `dev/top` answers; set by `test/top`.
local top = { roots = {} }
local exit = false
-- The answers to the methods `test/hold` names wait for `test/flush`, which sends them last first.
local holding, held = {}, {}

-- The `dev/plugins` answer; nil for an older daemon, which knows no plugins.
local plugins

local function plugin_row(plugin, harness)
  for _, p in ipairs(plugins and plugins.plugins or {}) do
    if p.name == plugin then
      for _, h in ipairs(p.harnesses) do
        if h.harness == harness then
          return h
        end
      end
    end
  end
end

local function write(msg)
  local body = vim.json.encode(msg)
  stdout:write(("Content-Length: %d\r\n\r\n%s"):format(#body, body))
end

local function respond(id, result)
  write({ jsonrpc = "2.0", id = id, result = result == nil and vim.NIL or result })
end

local function respond_error(id, message)
  write({ jsonrpc = "2.0", id = id, error = { code = -32000, message = message } })
end

local function notify(method, params)
  write({ jsonrpc = "2.0", method = method, params = params })
end

-- The sessions of the root besides `main`, in the order they were made: `{ name, agent, turns,
-- closed?, created, origin, retained, seq, busy?, release?, waiters, perms }`. `test/nosessions`
-- makes the fake an older daemon, which knows no session.
local others = {}
local sessions_on = true

-- A session is named by its name or its id.
local next_session_id = 0
-- The always-allow rules `dev/rules` lists.
local rules = {}
local function other(name)
  for i, o in ipairs(others) do
    if o.name == name or o.id == name then
      return o, i
    end
  end
end

local function session_list()
  local main = {
    id = "main",
    name = "main",
    agent = #retained > 0 and "opencode" or vim.NIL,
    state = busy and "working" or "idle",
    turns = 1,
    queued = #queued,
    subagents = {},
  }
  local list = { main }
  for _, o in ipairs(others) do
    list[#list + 1] = {
      id = o.id,
      name = o.name,
      agent = o.agent,
      state = o.closed and "closed" or next(o.waiters) and "waiting" or o.busy and "working" or "idle",
      since = o.busy and o.since or nil,
      turns = o.turns,
      queued = 0,
      subagents = o.subagents or {},
      created = o.created,
      origin = o.origin,
      isolated = o.isolated,
      held = o.held and #o.held > 0 and #o.held or nil,
      attention = o.held and #o.held > 0 and "held" or nil,
      drafts = o.drafts and #o.drafts > 0 and #o.drafts or nil,
    }
  end
  return list
end

local function sessions_changed(root, event)
  if sessions_on and (event or #others > 0) then
    notify("dev/sessions/changed", { root = root, sessions = session_list(), event = event })
  end
end

local function update(root, u)
  if u.kind == "turn_started" then
    u.queue_id, u.client_id = queue_id, client_id
    queue_id, client_id = nil, nil
  end
  seq = seq + 1
  local params = { root = root, seq = seq, update = u, session = sessions_on and "main" or nil }
  retained[#retained + 1] = params
  notify("dev/update", params)
  if u.kind == "turn_started" or u.kind == "turn_ended" then
    sessions_changed(root)
  end
end

local function session_update(root, o, u)
  o.seq = o.seq + 1
  local params = { root = root, session = o.name, seq = o.seq, update = u }
  o.retained[#o.retained + 1] = params
  notify("dev/update", params)
end

-- Runs `steps` one per event-loop tick, so that the editor sees separate messages.
local function script(steps, done)
  local i = 0
  local function step()
    i = i + 1
    local s = steps[i]
    if not s then
      return done and done()
    end
    if type(s) == "table" then
      s.wait(function()
        vim.schedule(step)
      end)
    else
      s()
      if steps[i + 1] then
        vim.defer_fn(step, 5)
      elseif done then
        done()
      end
    end
  end
  step()
end

local function wait_permission(id)
  return {
    wait = function(k)
      permission_waiters[id] = k
    end,
  }
end

local function sketch_turn(root, params, reply)
  local file = root .. "/src/main.lua"
  local s = {
    function()
      update(root, { kind = "turn_started", mode = "sketch", note = params.note, diff_stat = "1 file, +2 -0" })
    end,
    function()
      update(root, { kind = "thought", text = "Let me th" })
    end,
    function()
      update(root, { kind = "thought", text = "ink.\nOk." })
    end,
    function()
      update(root, { kind = "message", text = "Hel" })
    end,
    function()
      update(root, { kind = "message", text = "lo wor" })
    end,
    function()
      update(root, { kind = "message", text = "ld\nsecond li" })
    end,
    function()
      update(root, { kind = "message", text = "ne\n" })
    end,
    function()
      update(root, {
        kind = "tool_call",
        id = "t1",
        title = "Edit main",
        tool_kind = "edit",
        status = "pending",
        locations = { { path = file, line = 2 } },
      })
    end,
    function()
      update(root, {
        kind = "tool_call",
        id = "t2",
        title = "cargo test\n--all",
        tool_kind = "execute",
        status = "pending",
        locations = {},
      })
    end,
    function()
      update(root, { kind = "tool_call_update", id = "t1", status = "in_progress" })
    end,
    function()
      update(root, {
        kind = "plan",
        entries = { { content = "read", status = "completed" }, { content = "edit", status = "pending" } },
      })
    end,
    function()
      update(root, { kind = "message", text = "after plan" })
    end,
    function()
      vim.fn.writefile({ "edited by agent", "line 2" }, file)
      update(root, { kind = "tool_call_update", id = "t1", status = "completed" })
    end,
    function()
      update(root, {
        kind = "plan",
        entries = {
          { content = "read", status = "completed" },
          { content = "edit", status = "completed" },
          { content = "test", status = "in_progress" },
        },
      })
    end,
    function()
      update(root, { kind = "tool_call_update", id = "t2", status = "failed" })
    end,
    function()
      local options = {
        { id = "allow", name = "Allow once", kind = "allow_once" },
        { id = "reject", name = "Reject", kind = "reject_once" },
      }
      notify("dev/permission", { root = root, id = "p1", title = "Run tests", tool_call_id = "t2", options = options })
      notify("dev/permission", { root = root, id = "p2", title = "Write file", options = options })
    end,
    wait_permission("p1"),
    wait_permission("p2"),
    function()
      update(root, { kind = "turn_ended", stop_reason = "end_turn" })
    end,
  }
  script(s, reply)
end

-- A raw prompt `stop:<reason>` ends its turn with that stop reason; `hold` runs until
-- `test/release`.
local function raw_turn(root, params, reply)
  if params.note == "hold" then
    return script({
      function()
        update(root, { kind = "turn_started", mode = "raw", note = params.note })
      end,
      {
        wait = function(k)
          if cancelling then
            cancelling, cancelled = false, true
            return vim.schedule(k)
          end
          release = k
        end,
      },
      function()
        update(root, { kind = "turn_ended", stop_reason = cancelled and "cancelled" or "end_turn" })
        cancelled = false
      end,
    }, reply)
  end
  local stop = params.note:match("^stop:(%S+)$")
  if stop then
    return script({
      function()
        update(root, { kind = "turn_started", mode = "raw", note = params.note })
      end,
      function()
        update(root, { kind = "message", text = "partial" })
      end,
      function()
        update(root, { kind = "turn_ended", stop_reason = stop })
      end,
    }, reply)
  end
  script({
    function()
      update(root, { kind = "turn_started", mode = "raw", note = params.note })
    end,
    function()
      update(root, { kind = "message", text = "answer" })
    end,
    function()
      update(root, { kind = "error", message = "something\nwent wrong" })
    end,
    function()
      update(root, { kind = "turn_ended", stop_reason = "end_turn" })
    end,
  }, reply)
end

-- The net diff of the review: what the user approved (`before`) against the work tree (`after`),
-- whose snapshot `dev/review` takes for `dev/reviewFile`. `dev/approve` changes `before`;
-- `test/review` starts over, with the given files if any; `test/reviewEdit` changes the work tree.
local a0 = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n"
local a1 = "top1\ntop2\nl1\nTWO\nl3\nl4\nl6\nl7\nl8\nNEW\nNEW2\nl9\nl10\n"
local function review_files()
  return {
    {
      path = "src/a.lua",
      status = "M",
      before = a0,
      after = a1,
      -- Oldest to newest, as the daemon lists them.
      origins = {
        { author = "agent", agent = "Claude Code", turn = 4, tool = "t4" },
        { author = "agent", agent = "Claude Code", turn = 6, tool = "t6" },
        { author = "user" },
      },
      lines = {
        { start = 1, count = 2, origin = 2 },
        { start = 4, count = 1, origin = 0 },
        { start = 10, count = 1, origin = 0 },
        { start = 11, count = 1, origin = 1 },
      },
    },
    { path = "src/img.png", status = "M", skipped = "binary", before = "png0", after = "png1" },
    { path = "src/gone.lua", status = "M", before = "x\n", after = "y\n" },
    {
      path = "src/c.lua",
      status = "A",
      before = vim.NIL,
      after = "c1\nc2\n",
      origins = { { author = "agent", agent = "OpenCode", turn = 99 } },
      lines = { { start = 1, count = 2, origin = 0 } },
    },
    {
      path = "src/d.lua",
      status = "D",
      before = "d1\nd2\n",
      after = vim.NIL,
    },
  }
end
local reviewed = review_files()
local bases = {}

local function hunks_of(f)
  local before, after = f.before == vim.NIL and "" or f.before, f.after == vim.NIL and "" or f.after
  return #vim.text.diff(before, after, { result_type = "indices" })
end

-- Both review sources serve `files` the same way: the list (taking the snapshot the file
-- request reads), a file (taking one first when `fresh`), and the approval of contents or of
-- everything.
local function hunks_left(files)
  local n = 0
  for _, f in ipairs(files) do
    n = n + (f.skipped and 1 or hunks_of(f))
  end
  return n
end

local function list(files)
  local out = {}
  for _, f in ipairs(files) do
    f.snapshot = { after = f.after, origins = f.origins, lines = f.lines }
    if f.skipped or f.before ~= f.after then
      out[#out + 1] = { path = f.path, status = f.status, skipped = f.skipped, hunks = f.skipped and 0 or hunks_of(f) }
    end
  end
  return { files = out, hunks = hunks_left(files) }
end

local function file(files, params)
  if params.fresh then
    list(files)
  end
  for _, f in ipairs(files) do
    if f.path == params.path then
      local snapshot = f.snapshot or f
      return {
        before = f.before,
        after = snapshot.after,
        origins = snapshot.origins or {},
        lines = snapshot.lines or {},
        skipped = f.skipped,
      }
    end
  end
  return nil, "no such file"
end

local function approve(files, params)
  for _, f in ipairs(files) do
    if params.all then
      f.skipped = nil
      f.approved_from = f.before
      f.before = f.after
    end
    for _, a in ipairs(params.files or {}) do
      if a.path == f.path then
        f.approved_from = f.before
        f.before = a.content
      end
    end
  end
  return { hunks = hunks_left(files), files = #list(files).files }
end

-- Each file goes back to what it was before its last approval.
local function unapprove(files, params, never)
  local back, unchanged = {}, {}
  for _, path in ipairs(params.files) do
    local f = vim.iter(files):find(function(x)
      return x.path == path
    end)
    if not (f and f.approved_from ~= nil) then
      unchanged[#unchanged + 1] = { path = path, why = never }
    elseif f.before == f.approved_from then
      unchanged[#unchanged + 1] = { path = path, why = "already_back" }
    else
      f.before = f.approved_from
      back[#back + 1] = path
    end
  end
  return { hunks = hunks_left(files), files = #list(files).files, unapproved = back, unchanged = unchanged }
end

-- The GitHub diff of the root: its files against what was marked viewed (`before`), the commits
-- as origins; `test/pr` sets its `number` and `files`. Until then, there is none.
local pr
local function pr_of()
  return pr or { error = "not a context" }
end

local remote_files = { ["notes.md"] = "# notes\n\nfirst\n", ["src/main.rs"] = "fn main() {}" }

local requests = {
  -- One peer, `home`, with one workspace.
  ["dev/peers"] = function()
    return { peers = { { name = "home", id = "c0ffee", url = "ws://home:7420", prefer = true, state = "connected" } } }
  end,
  -- What the peer's sessions mirrored here are: one, of an unreachable peer.
  ["dev/mirror/kept"] = function()
    return { sessions = { { peer = "home", reached = false, root = "/srv/proj", name = "oak" } } }
  end,
  ["dev/roots"] = function(params)
    if params.host == "home" then
      return { roots = { { root = "dev://home/srv/proj", name = "proj", state = "idle" } } }
    end
    return { roots = {} }
  end,
  -- A language server run on the peer: it answers `initialize`, and reports one diagnostic
  -- on each file opened, at the address it was opened with.
  ["dev/lsp/start"] = function(params)
    if params.command[1] ~= "fake-ls" then
      return nil, ("cannot run %s here: No such file or directory"):format(params.command[1])
    end
    return { id = 7 }
  end,
  ["dev/lsp/send"] = function(params)
    local m = vim.json.decode(params.message)
    local function say(message)
      message.jsonrpc = "2.0"
      notify(
        "dev/lsp/message",
        { id = params.id, root = params.root, host = "home", message = vim.json.encode(message) }
      )
    end
    if m.method == "initialize" then
      say({ id = m.id, result = { capabilities = { textDocumentSync = 1, hoverProvider = true } } })
    elseif m.method == "textDocument/didOpen" then
      local range = { start = { line = 0, character = 0 }, ["end"] = { line = 0, character = 1 } }
      local diagnostic = { range = range, message = "from " .. m.params.textDocument.uri, severity = 1 }
      say({
        method = "textDocument/publishDiagnostics",
        params = { uri = m.params.textDocument.uri, diagnostics = { diagnostic } },
      })
    elseif m.method == "shutdown" then
      say({ id = m.id, result = vim.NIL })
    end
    return vim.empty_dict()
  end,
  ["dev/lsp/stop"] = function(params)
    notify("dev/lsp/exit", { id = params.id, root = params.root, host = "home" })
    return vim.empty_dict()
  end,
  -- A tree two commits ahead of what GitHub has.
  ["dev/tree/head"] = function()
    return { head = ("a"):rep(40), ahead = 2, branch = "feat/x", default = "main", repo = "o/r", bundle = "QlVORExF" }
  end,
  ["dev/host"] = function()
    return { id = "feedbeef" }
  end,
  ["dev/tree/rebase"] = function()
    return { head = ("b"):rep(40), rebased = 2 }
  end,
  -- A session moved to a peer: handed over here, received there, told here.
  ["dev/session/handover"] = function(params)
    return {
      session = params.session,
      from = params.session .. " of " .. params.root,
      agent = "opencode",
      seed = "SEED",
    }
  end,
  ["dev/session/receive"] = function()
    return { name = "main", origin = { how = "moved" } }
  end,
  ["dev/session/moved"] = function()
    return { closed = false }
  end,
  -- The files of the root, as a peer's are read and written; those of the review are there.
  ["dev/file/read"] = function(params)
    local text = remote_files[params.path]
    if text == nil then
      for _, f in ipairs(reviewed) do
        if f.path == params.path then
          text = f.after
        end
      end
    end
    return { text = text == nil and vim.NIL or text }
  end,
  ["dev/file/write"] = function(params)
    remote_files[params.path] = params.text
    return vim.empty_dict()
  end,
  ["dev/file/list"] = function()
    local files = vim.tbl_keys(remote_files)
    table.sort(files)
    return { files = files, truncated = false }
  end,
  ["dev/review"] = function()
    return list(reviewed)
  end,
  ["dev/reviewFile"] = function(params)
    return file(reviewed, params)
  end,
  ["dev/approve"] = function(params)
    return approve(reviewed, params)
  end,
  ["dev/pr/review"] = function(params)
    local p = pr_of(params.root)
    if p.error then
      return nil, p.error
    end
    return vim.tbl_extend("force", list(p.files), { base = "b45e", number = p.number, viewed = p.viewed })
  end,
  ["dev/pr/reviewFile"] = function(params)
    local p = pr_of(params.root)
    if p.error then
      return nil, p.error
    end
    return file(p.files, params)
  end,
  -- The file at the base of its review, as `test/base` set it: nil for one the branch adds.
  ["dev/pr/baseFile"] = function(params)
    return { base = bases[params.path] or vim.NIL }
  end,
  ["test/base"] = function(params)
    bases[params.path] = params.base
    return {}
  end,
  ["dev/pr/approve"] = function(params)
    return approve(pr_of(params.root).files, params)
  end,
  ["dev/unapprove"] = function(params)
    return unapprove(reviewed, params, "not_approved")
  end,
  ["dev/pr/unapprove"] = function(params)
    return unapprove(pr_of(params.root).files, params, "not_viewed")
  end,
  ["test/pr"] = function(params)
    pr = params
    return vim.empty_dict()
  end,
  ["test/hold"] = function(params)
    holding = {}
    for _, m in ipairs(params.methods) do
      holding[m] = true
    end
    return vim.empty_dict()
  end,
  ["test/flush"] = function()
    for i = #held, 1, -1 do
      respond(held[i].id, held[i].result)
    end
    holding, held = {}, {}
    return vim.empty_dict()
  end,
  ["test/review"] = function(params)
    reviewed = params.files or review_files()
    return vim.empty_dict()
  end,
  ["test/reviewEdit"] = function(params)
    local f = vim.iter(reviewed):find(function(x)
      return x.path == params.path
    end)
    if not f then
      f = { path = params.path, status = "M", before = params.before }
      reviewed[#reviewed + 1] = f
    end
    f.after, f.origins, f.lines = params.after, params.origins, params.lines
    return vim.empty_dict()
  end,
  ["dev/saved"] = function()
    return vim.empty_dict()
  end,
  initialize = function()
    return { capabilities = vim.empty_dict(), serverInfo = { name = "fake-dev-ls" } }
  end,
  shutdown = function()
    return vim.NIL
  end,
  ["dev/rules"] = function(params)
    return { root = params.root, rules = rules }
  end,
  ["dev/rules/remove"] = function(params)
    for i, r in ipairs(rules) do
      if r.id == params.id then
        table.remove(rules, i)
        return { removed = true }
      end
    end
    return nil, "no rule " .. params.id
  end,
  ["dev/rules/clear"] = function(params)
    if not params.confirm then
      return nil, "ask the user, then send confirm: true"
    end
    local n = #rules
    rules = {}
    return { cleared = n }
  end,
  ["test/rules"] = function(params)
    rules = params.rules
    return vim.empty_dict()
  end,
  ["test/received"] = function()
    return received
  end,
  ["dev/agents"] = function()
    return {
      agents = {
        { id = "claude", name = "Claude Code", command = { "claude" }, available = true },
        { id = "opencode", name = "OpenCode", command = { "opencode" }, available = true },
        { id = "gone", name = "Gone", command = { "gone" }, available = false },
      },
      default = "claude",
    }
  end,
  ["dev/subscribe"] = function(params)
    if sessions_on and params.session and params.session ~= "main" then
      local o = other(params.session)
      if not o then
        return nil, ("there is no session %s in %s"):format(params.session, params.root)
      end
      local session = o.agent ~= vim.NIL
          and { agent = o.agent, state = o.busy and "working" or "idle", turns = o.turns, subagents = {} }
        or vim.NIL
      local perms = {}
      for _, p in pairs(o.perms) do
        perms[#perms + 1] = p
      end
      return { session = session, events = o.retained, permissions = perms, sessions = session_list() }
    end
    local session = vim.NIL
    if session_extra.only then
      session = session_extra.only
    elseif #retained > 0 then
      session =
        vim.tbl_extend("force", { agent = "opencode", state = busy and "working" or "idle", turns = 1 }, session_extra)
    end
    return { session = session, events = retained, permissions = {}, sessions = sessions_on and session_list() or nil }
  end,
  ["dev/watch"] = function()
    return { roots = {} }
  end,
  ["dev/top"] = function()
    return top
  end,
  ["test/top"] = function(params)
    top = params
    return vim.empty_dict()
  end,
  ["test/roots"] = function(params)
    notify("dev/roots", params)
    return vim.empty_dict()
  end,
  ["test/release"] = function()
    -- A turn that started gets to its wait a few milliseconds later: a release that comes
    -- first looks again, for a short while.
    local tries = 0
    local function go()
      local k = release
      release = nil
      if k then
        return vim.schedule(k)
      end
      tries = tries + 1
      if tries < 20 then
        vim.defer_fn(go, 5)
      end
    end
    go()
    return vim.empty_dict()
  end,
  ["dev/cancel"] = function(params)
    local dropped = queued
    queued = {}
    for i, q in ipairs(dropped) do
      local function fail()
        respond_error(q.msg.id, "removed from the queue")
      end
      local errors_first = cancel_order == "errors" or (cancel_order == "mixed" and i % 2 == 0)
      if errors_first then
        fail()
      end
      update(params.root, { kind = "unqueued", id = q.id, client_id = q.msg.params.client_id })
      if not errors_first then
        fail()
      end
    end
    local k = release
    release = nil
    if k then
      cancelled = true
      vim.schedule(k)
    elseif busy then
      cancelling = true
    end
    return vim.empty_dict()
  end,
  -- What a test that timed out shows of the turn it waited for.
  ["test/state"] = function()
    return { busy = busy, held = release ~= nil, queued = #queued, cancelled = cancelled }
  end,
  ["test/cancel_order"] = function(params)
    cancel_order = params.order
    return vim.empty_dict()
  end,
  -- Sends `params.update` as a live update, kept for replays unless `params.live_only`.
  ["test/update"] = function(params)
    if params.live_only then
      notify("dev/update", { root = params.root, update = params.update })
    else
      update(params.root, params.update)
    end
    return vim.empty_dict()
  end,
  ["test/session"] = function(params)
    session_extra = params
    return vim.empty_dict()
  end,
  -- Sets the option of the session's config, which refuses values it does not list.
  ["dev/setConfig"] = function(params)
    local options = session_extra.config
    for _, o in ipairs(options or {}) do
      if o.id == params.id then
        local listed = vim.iter(o.options):any(function(c)
          return c.value == params.value
        end)
        if params.value == "haiku" then
          return nil, "haiku is not available on this plan"
        end
        if not listed then
          return nil, ("Invalid value for config option %s: %s"):format(params.id, params.value)
        end
        o.value = params.value
        notify("dev/update", { root = params.root, update = { kind = "config", options = options } })
      end
    end
    return vim.empty_dict()
  end,
  ["dev/seen"] = function()
    return {}
  end,
  ["dev/reset"] = function()
    retained = {}
    return vim.empty_dict()
  end,
  -- Answers as `test/switch` set: `{ from, handover?, error? }`; a real switch notes it.
  ["test/switch"] = function(params)
    switching = params
    return vim.empty_dict()
  end,
  ["dev/switch"] = function(params)
    local s = switching or {}
    if s.error then
      return nil, s.error
    end
    local result = { agent = params.agent, from = s.from or vim.NIL, handover = s.handover or vim.NIL }
    result.switched = not params.dry_run and s.from ~= params.agent
    if result.switched then
      update(params.root, {
        kind = "note",
        text = ("switched from %s to %s"):format(s.from, params.agent),
        switch = { from = s.from or vim.NIL, to = params.agent, handover = result.handover },
      })
    end
    return result
  end,
  ["dev/permissionReply"] = function(params)
    local k = permission_waiters[params.id]
    permission_waiters[params.id] = nil
    if k then
      vim.schedule(k)
    end
    return vim.empty_dict()
  end,
  -- Plugins: none until `test/plugins` gives the `dev/plugins` answer, an older daemon until then.
  ["test/plugins"] = function(params)
    plugins = params.snapshot
    if params.changed then
      notify("dev/plugins/changed", plugins)
    end
    return vim.empty_dict()
  end,
  ["test/offer"] = function(params)
    notify("dev/plugin/offer", params)
    return vim.empty_dict()
  end,
  ["dev/plugins"] = function()
    if not plugins then
      return nil, "unknown method dev/plugins"
    end
    return plugins
  end,
  -- Connects unless the harness's row has `fails = { error, hint }`.
  ["dev/plugin/connect"] = function(params)
    if not params.confirm then
      return nil, "ask the user, then send confirm: true"
    end
    local h = plugin_row(params.plugin, params.harness)
    if not h then
      return nil, "no such plugin or harness"
    end
    if h.fails then
      local outcome = { ok = false, error = h.fails[1], hint = h.fails[2] }
      return { plugin = params.plugin, harness = params.harness, ok = false, outcome = outcome, state = h.state }
    end
    h.state, h.declined, h.offer = "connected", false, false
    notify("dev/plugins/changed", plugins)
    return {
      plugin = params.plugin,
      harness = params.harness,
      ok = true,
      outcome = { ok = true },
      state = "connected",
      restart = true,
    }
  end,
  ["dev/plugin/decline"] = function(params)
    local h = plugin_row(params.plugin, params.harness)
    h.declined, h.offer = true, false
    notify("dev/plugins/changed", plugins)
    return vim.empty_dict()
  end,
  ["dev/plugin/forget"] = function(params)
    local h = plugin_row(params.plugin, params.harness)
    h.declined, h.offer = false, h.state == "not_connected"
    notify("dev/plugins/changed", plugins)
    return vim.empty_dict()
  end,
  ["dev/shutdown"] = function()
    vim.defer_fn(function()
      exit = true
    end, 10)
    return vim.empty_dict()
  end,
}
dofile(vim.fs.dirname(debug.getinfo(1, "S").source:sub(2)) .. "/fake_pr.lua")(requests, notify)

local TREES = { "oak", "cedar", "birch", "maple" }

local function session_requests()
  local function refuse_main(name, what)
    if name == "main" then
      return ("the main session cannot be %s"):format(what)
    end
  end
  local function entry(o)
    for _, e in ipairs(session_list()) do
      if e.name == o.name then
        return e
      end
    end
  end
  return {
    ["dev/archives"] = function()
      return {
        archives = {
          {
            root = "/gone/project",
            session = "3",
            files = 1,
            bytes = 120,
            first = "20261217T191045Z",
            last = "20261217T191045Z",
            title = "look at\nthe parser",
          },
          {
            root = "/gone/project",
            session = "main",
            live = "main",
            files = 2,
            bytes = 240,
            first = "20261209T041354Z",
            last = "20261216T182519Z",
          },
        },
      }
    end,
    ["dev/archive/read"] = function(params)
      return {
        root = params.root,
        session = params.session,
        earlier = params.session == "main",
        events = {
          { kind = "turn_started", mode = "raw", note = "look at the parser", turn = 1, seq = 1 },
          { kind = "message", text = "It parses.", turn = 1, seq = 2 },
          { kind = "turn_ended", stop_reason = "end_turn", turn = 1, seq = 3 },
        },
      }
    end,
    ["dev/session/list"] = function(params)
      return { root = params.root, sessions = session_list() }
    end,
    ["dev/session/create"] = function(params)
      local name = params.name
      if not name then
        for _, t in ipairs(TREES) do
          if not other(t) then
            name = t
            break
          end
        end
      elseif other(name) or name == "main" then
        return nil, ("a session of this context is named %s already"):format(name)
      end
      local from = params.source or "main"
      local origin = params.mode == "blank" and { how = "blank" }
        or { from = from, how = "as_is", chars = 40, tokens = 10, cut = false }
      next_session_id = next_session_id + 1
      local o = {
        id = tostring(next_session_id),
        name = name,
        agent = params.agent or "opencode",
        turns = 0,
        created = os.time(),
        origin = origin,
        retained = {},
        seq = 0,
        waiters = {},
        perms = {},
      }
      if params.isolated then
        o.isolated = {
          tree = (params.tree or params.root) .. "-" .. name,
          branch = "dev/" .. name,
          from = { tree = params.tree or params.root, branch = "main", commit = "abc123" },
        }
      end
      others[#others + 1] = o
      if params.mode == "archive" then
        origin.archive, origin.root = true, params.from
        session_update(params.root, o, {
          kind = "note",
          text = ("goes on from %s of %s, read back from its archive"):format(from, params.from),
          fork = origin,
        })
      elseif params.mode ~= "blank" then
        session_update(params.root, o, {
          kind = "note",
          text = ("forked from %s: its conversation goes ahead of the first prompt, ~10 tokens"):format(from),
          fork = origin,
        })
      end
      sessions_changed(params.root, { kind = "created", session = name })
      return entry(o)
    end,
    ["dev/session/rename"] = function(params)
      local refused = refuse_main(params.session, "renamed")
      if refused then
        return nil, refused
      end
      local o = other(params.session)
      if not o then
        return nil, "there is no session " .. params.session
      end
      o.name = params.name
      sessions_changed(params.root, { kind = "renamed", session = params.name, from = params.session })
      return vim.empty_dict()
    end,
    ["dev/session/close"] = function(params)
      local refused = refuse_main(params.session, "closed")
      if refused then
        return nil, refused
      end
      local o = other(params.session)
      if not o then
        return nil, ("there is no session %s in %s"):format(params.session, params.root)
      end
      if o.busy and not params.force then
        return nil, "a turn is running: cancel it first, or give force: true"
      end
      o.closed, o.busy = true, false
      sessions_changed(params.root, { kind = "closed", session = o.name })
      return vim.empty_dict()
    end,
    ["dev/session/open"] = function(params)
      local o = other(params.session)
      if not o then
        return nil, ("there is no session %s in %s"):format(params.session, params.root)
      end
      if o.closed then
        o.closed = nil
        sessions_changed(params.root, { kind = "opened", session = o.name })
      end
      return entry(o)
    end,
    ["dev/session/delete"] = function(params)
      if not params.confirm then
        return nil, "retiring the session removes it, its conversation archived: ask the user, then send confirm: true"
      end
      local refused = refuse_main(params.session, "deleted: reset it instead")
      if refused then
        return nil, refused
      end
      local o, i = other(params.session)
      if not o then
        return nil, ("there is no session %s in %s"):format(params.session, params.root)
      end
      if o.busy and not params.force then
        return nil, "a turn is running: cancel it first, or give force: true"
      end
      if o.dirty and not params.force then
        return nil,
          ("the session %s is kept: its worktree %s has uncommitted changes; land it, push it or commit it, or delete with force: true to lose that"):format(
            o.name,
            o.isolated and o.isolated.tree or "?"
          )
      end
      table.remove(others, i)
      sessions_changed(params.root, { kind = "deleted", session = o.name })
      return vim.empty_dict()
    end,
    ["dev/session/isolate"] = function(params)
      local refused = refuse_main(params.session, "isolated")
      if refused then
        return nil, refused
      end
      local o = assert(other(params.session))
      if o.isolated then
        return nil, ("the session %s has its own worktree already"):format(o.name)
      end
      o.isolated = {
        tree = (params.tree or params.root) .. "-" .. o.name,
        branch = "dev/" .. o.name,
        from = { tree = params.tree or params.root, branch = "main", commit = "abc123" },
      }
      sessions_changed(params.root, { kind = "isolated", session = o.name })
      return entry(o)
    end,
    ["dev/session/land"] = function(params)
      local o = assert(other(params.session))
      local i = o.isolated
      if o.refuse_land then
        return nil, o.refuse_land
      end
      if params.dry_run then
        return {
          dry_run = true,
          how = "rebase",
          branch = i.branch,
          into = "main",
          tree = i.from.tree,
          commits = 2,
          conflicts = o.conflicts or {},
        }
      end
      if not params.confirm then
        return nil, "landing moves main: ask the user, then send confirm: true"
      end
      return {
        landed = true,
        branch = i.branch,
        into = "main",
        tree = i.from.tree,
        how = params.squash and "squash" or "rebase",
        commit = "fedcba9876543210",
      }
    end,
    -- Keeps messages in session `session`: `held`, `drafts` (lists of messages), `dirty` (a
    -- worktree a delete without force refuses), `refuse_land`, `conflicts` (of a landing).
    ["test/kept"] = function(params)
      local o = assert(other(params.session))
      for _, k in ipairs({ "held", "drafts", "dirty", "refuse_land", "conflicts" }) do
        if params[k] ~= nil then
          o[k] = params[k]
        end
      end
      sessions_changed(params.root, { kind = "held", session = o.name })
      return vim.empty_dict()
    end,
    ["test/draftNotify"] = function(params)
      notify("dev/session/draft", params)
      return vim.empty_dict()
    end,
    ["dev/session/messages"] = function(params)
      local o = other(params.session)
      return { held = o and o.held or {}, drafts = o and o.drafts or {} }
    end,
    ["dev/session/release"] = function(params)
      local o = assert(other(params.session))
      for i, m in ipairs(o.held or {}) do
        if m.id == params.id then
          table.remove(o.held, i)
          session_update(params.root, o, { kind = "message_released", message = m.id })
          sessions_changed(params.root, { kind = "released", session = o.name, message = m.id })
          return { delivery = "started" }
        end
      end
      return nil, ("the session %s has no held message %s"):format(o.name, params.id)
    end,
    ["dev/session/drop"] = function(params)
      local o = assert(other(params.session))
      for i, m in ipairs(o.held or {}) do
        if m.id == params.id then
          table.remove(o.held, i)
          session_update(params.root, o, { kind = "message_dropped", message = m.id })
          sessions_changed(params.root, { kind = "dropped", session = o.name, message = m.id })
          return vim.empty_dict()
        end
      end
      return nil, ("the session %s has no held or drafted message %s"):format(o.name, params.id)
    end,
    ["dev/session/takeDraft"] = function(params)
      local o = assert(other(params.session))
      for i, m in ipairs(o.drafts or {}) do
        if m.id == params.id then
          table.remove(o.drafts, i)
          session_update(params.root, o, { kind = "draft_taken", message = m.id })
          sessions_changed(params.root, { kind = "draft_taken", session = o.name, message = m.id })
          return { draft = m }
        end
      end
      return nil, ("the session %s has no drafted message %s"):format(o.name, params.id)
    end,
    ["dev/session/tell"] = function(params)
      local o = assert(other(params.session))
      return { delivery = "queued", message = 1, text = ("queued in %s, which is at work"):format(o.name) }
    end,
    -- An update in session `session`, kept for its replays.
    ["test/sessionUpdate"] = function(params)
      session_update(params.root, assert(other(params.session)), params.update)
      return vim.empty_dict()
    end,
    -- Renames, closes or deletes a session as another editor or the CLI would.
    ["test/sessionEvent"] = function(params)
      local o, i = other(params.session)
      if params.kind == "renamed" then
        o.name = params.name
        -- Told to no one: as while the editor was not connected.
        if not params.quiet then
          sessions_changed(params.root, { kind = "renamed", session = params.name, from = params.session })
        end
      elseif params.kind == "deleted" then
        table.remove(others, i)
        sessions_changed(params.root, { kind = "deleted", session = params.session })
      elseif params.kind == "closed" then
        o.closed = true
        sessions_changed(params.root, { kind = "closed", session = params.session })
      end
      return vim.empty_dict()
    end,
    ["test/nosessions"] = function()
      sessions_on = false
      return vim.empty_dict()
    end,
  }
end

-- A turn of session `o`: a raw prompt `hold` runs until `dev/cancel` or `test/release` names
-- the session, `perm` asks a permission first, anything else answers at once.
local function session_turn(msg, o)
  local params, root = msg.params, msg.params.root
  if o.closed then
    o.closed = nil
    sessions_changed(root, { kind = "opened", session = o.name })
  end
  o.busy, o.since = true, os.time()
  local steps = {
    function()
      session_update(root, o, { kind = "turn_started", mode = "raw", note = params.note, client_id = params.client_id })
      sessions_changed(root)
    end,
    function()
      session_update(root, o, { kind = "message", text = "answer in " .. o.name })
    end,
  }
  if params.note == "hold" then
    steps[#steps + 1] = {
      wait = function(k)
        -- Cancelled or released on its way here.
        if o.early then
          o.early = nil
          return vim.schedule(k)
        end
        o.release = k
      end,
    }
  elseif params.note == "perm" then
    steps[#steps + 1] = function()
      local p = {
        root = root,
        session = o.name,
        id = 1,
        title = "Edit in " .. o.name,
        options = {
          { id = "allow", name = "Allow once", kind = "allow_once" },
          { id = "reject", name = "Reject", kind = "reject_once" },
        },
      }
      o.perms[1] = p
      notify("dev/permission", p)
    end
    steps[#steps + 1] = {
      wait = function(k)
        o.waiters[1] = k
        sessions_changed(root)
      end,
    }
  end
  steps[#steps + 1] = function()
    o.busy, o.since, o.early = false, nil, nil
    o.turns = o.turns + 1
    session_update(root, o, { kind = "turn_ended", stop_reason = "end_turn" })
    sessions_changed(root)
  end
  script(steps, function()
    respond(msg.id, { stop_reason = "end_turn" })
  end)
end

local function start_turn(msg)
  local params = msg.params
  busy = true
  client_id = params.client_id
  local turn = params.raw and raw_turn or sketch_turn
  turn(params.root, params, function()
    busy, cancelling = false, false
    respond(msg.id, { stop_reason = "end_turn" })
    local next = table.remove(queued, 1)
    if next then
      queue_id = next.id
      start_turn(next.msg)
    end
  end)
end

local function handle(msg)
  if msg.method then
    received[#received + 1] = { method = msg.method, params = msg.params }
  end
  if msg.id == nil then
    if msg.method == "exit" then
      exit = true
    end
    return
  end
  local session = sessions_on and type(msg.params) == "table" and msg.params.session
  -- An archive's session is one that is gone.
  if session and session ~= "main" and msg.method ~= "dev/archive/read" then
    local o = other(session)
    if not o then
      return respond_error(msg.id, ("there is no session %s in %s"):format(session, msg.params.root))
    end
    if msg.method == "dev/send" then
      return session_turn(msg, o)
    elseif msg.method == "dev/cancel" or msg.method == "test/release" then
      local k = o.release
      o.release = nil
      if k then
        vim.schedule(k)
      elseif o.busy then
        o.early = true
      end
      return respond(msg.id, vim.empty_dict())
    elseif msg.method == "dev/permissionReply" then
      local k = o.waiters[msg.params.id]
      o.waiters[msg.params.id], o.perms[msg.params.id] = nil, nil
      if k then
        vim.schedule(k)
      end
      return respond(msg.id, vim.empty_dict())
    end
  end
  if msg.method == "dev/send" then
    local params = msg.params
    if params.note == "nothing" then
      return respond_error(msg.id, "nothing to send")
    end
    -- A raw prompt sent with `steer` goes into the running turn when nothing is queued.
    if busy and params.raw and params.steer and #queued == 0 then
      update(params.root, { kind = "steered", note = params.note, client_id = params.client_id })
      return respond(msg.id, { steered = true })
    end
    if busy then
      next_queue_id = next_queue_id + 1
      queued[#queued + 1] = { id = next_queue_id, msg = msg }
      update(params.root, {
        kind = "queued",
        id = next_queue_id,
        mode = params.raw and "raw" or "sketch",
        note = params.note,
        client_id = params.client_id,
      })
      return
    end
    return start_turn(msg)
  end
  if msg.method == "dev/unqueue" then
    for i, q in ipairs(queued) do
      if q.id == msg.params.id then
        table.remove(queued, i)
        respond_error(q.msg.id, "removed from the queue")
        update(msg.params.root, { kind = "unqueued", id = q.id, client_id = q.msg.params.client_id })
        return respond(msg.id, vim.empty_dict())
      end
    end
    return respond_error(msg.id, "no such queued send")
  end
  local fn = requests[msg.method] or sessions_on and session_requests()[msg.method]
  if not sessions_on and msg.method:match("^test/session") then
    fn = session_requests()[msg.method]
  end
  if fn then
    local result, err = fn(msg.params)
    if holding[msg.method] then
      held[#held + 1] = { id = msg.id, result = result }
      return
    end
    if err then
      return respond_error(msg.id, err)
    end
    respond(msg.id, result)
  else
    respond_error(msg.id, "unknown method " .. msg.method)
  end
end

local buffer = ""
stdin:read_start(function(err, chunk)
  if err or not chunk then
    exit = true
    return
  end
  buffer = buffer .. chunk
  while true do
    local header_end = buffer:find("\r\n\r\n", 1, true)
    if not header_end then
      break
    end
    local len = tonumber(buffer:sub(1, header_end):match("Content%-Length: (%d+)"))
    local body_start = header_end + 4
    if #buffer < body_start + len - 1 then
      break
    end
    local body = buffer:sub(body_start, body_start + len - 1)
    buffer = buffer:sub(body_start + len)
    local msg = vim.json.decode(body)
    vim.schedule(function()
      handle(msg)
    end)
  end
end)

vim.wait(10 * 60 * 1000, function()
  return exit
end, 10)
