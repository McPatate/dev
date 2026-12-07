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
-- How `dev/cancel` reports the sends it drops: "updates" before the failed `dev/send`s,
-- "errors" after them, or "mixed".
local cancel_order = "updates"
-- Merged into the session `dev/subscribe` returns.
local session_extra = {}
-- What `dev/top` answers; set by `test/top`.
local top = { roots = {} }
local exit = false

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

local function update(root, u)
  if u.kind == "turn_started" then
    u.queue_id, u.client_id = queue_id, client_id
    queue_id, client_id = nil, nil
  end
  seq = seq + 1
  local params = { root = root, seq = seq, update = u }
  retained[#retained + 1] = params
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

-- Change sets for the tour: an agent turn, then an edit of the user. `toured` is the number of
-- segments reviewed so far.
local a0 = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\n"
local a1 = "l1\nTWO\nl3\nl4\nl6\nl7\nl8\nNEW\nl9\nl10\n"
local segments = {
  {
    id = "s1",
    author = "agent",
    agent = "claude",
    turn = 4,
    title = "fix the flaky test",
    time = 1700000000,
    files = {
      { path = "src/a.lua", status = "M" },
      { path = "src/img.png", status = "M" },
      { path = "src/gone.lua", status = "M" },
    },
  },
  {
    id = "s2",
    author = "user",
    time = 1700000100,
    files = { { path = "src/a.lua", status = "M" }, { path = "src/c.lua", status = "A" } },
  },
}
local contents = {
  ["s1 src/a.lua"] = { before = a0, after = a1 },
  ["s1 src/img.png"] = { before = vim.NIL, after = vim.NIL, skipped = "binary" },
  ["s1 src/gone.lua"] = { before = "x\n", after = "y\n" },
  ["s2 src/a.lua"] = { before = a1, after = "top1\ntop2\n" .. a1 },
  ["s2 src/c.lua"] = { before = vim.NIL, after = "c1\nc2\n" },
}
local toured = 0

local requests = {
  ["dev/changes"] = function()
    return { segments = vim.list_slice(segments, toured + 1) }
  end,
  ["dev/changeFile"] = function(params)
    return contents[params.id .. " " .. params.path]
  end,
  ["dev/toured"] = function(params)
    for i, s in ipairs(segments) do
      if s.id == params.id then
        toured = i
      end
    end
    return vim.empty_dict()
  end,
  ["test/untour"] = function()
    toured = 0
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
    local session = vim.NIL
    if #retained > 0 then
      session =
        vim.tbl_extend("force", { agent = "opencode", state = busy and "working" or "idle", turns = 1 }, session_extra)
    end
    return { session = session, events = retained, permissions = {} }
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
    local k = release
    release = nil
    if k then
      vim.schedule(k)
    end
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
    end
    return vim.empty_dict()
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
  ["dev/reset"] = function()
    retained = {}
    return vim.empty_dict()
  end,
  ["dev/permissionReply"] = function(params)
    local k = permission_waiters[params.id]
    permission_waiters[params.id] = nil
    if k then
      vim.schedule(k)
    end
    return vim.empty_dict()
  end,
  ["dev/shutdown"] = function()
    vim.defer_fn(function()
      exit = true
    end, 10)
    return vim.empty_dict()
  end,
}

local function start_turn(msg)
  local params = msg.params
  busy = true
  client_id = params.client_id
  local turn = params.raw and raw_turn or sketch_turn
  turn(params.root, params, function()
    busy = false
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
  if msg.method == "dev/send" then
    local params = msg.params
    if params.note == "nothing" then
      return respond_error(msg.id, "nothing to send")
    end
    -- A raw `steer:` prompt goes into the running turn when nothing is queued.
    if busy and params.raw and #queued == 0 and vim.startswith(params.note, "steer:") then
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
  local fn = requests[msg.method]
  if fn then
    local result, err = fn(msg.params)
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
