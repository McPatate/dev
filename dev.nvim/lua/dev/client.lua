local api = vim.api

local M = {}

--- Per-root state: session (as reported by the daemon), seq of the last update applied,
--- agent id used for the last send, `vim.uv.now()` at the start of the running turn when it
--- was seen live, bytes of text the agent streamed in the running turn, the latest context
--- usage (`{ used, size, cost? }`), the session's config options (`{ id, name, category?,
--- value, options }[]`), the live subagents (`{ id, name, task?, tools, model?, effort? }[]`), the
--- slash commands (`{ name, description?, hint? }[]`), whether a compaction runs, the numbers of
--- hunks and of files waiting for review, and requests queued until the client is initialized.
---@type table<string, {session?: table, seq?: integer, agent?: string, turn_started?: integer, streamed: integer, usage?: table, config?: table[], subagents: table[], commands?: table[], compacting?: boolean, review?: integer, files?: integer, queue: function[]}>
M.states = {}

--- Called with `(root, update)` for each live update, before it is rendered; set by `dev`.
---@type fun(root: string, u: table)
M.on_update = function() end

--- Called with `(root, agent)` when the conversation of `root` goes on with another agent.
M.on_switch = function() end

--- Called with each entry of a `dev/roots` notification; set by `dev`.
---@type fun(entry: table)
M.on_roots = function() end

--- Called with the whole list of each `dev/roots` notification, after `on_roots`; set by `dev`.
---@type fun(roots: table[])
M.on_roots_changed = function() end

--- Called with the root of a client that exited, once no other client runs for it; set by `dev`.
---@type fun(root: string)
M.on_exit = function() end

--- Every root the daemon has something going on for, as `dev/roots` reports them:
--- `{ root, agent?, state, turns, queued, model?, effort?, subagents?, review?, review_files? }[]`.
---@type table[]
M.roots = {}

--- Agents from the last `dev/agents` answer, by id.
---@type table<string, table>
M.agents = {}

local function val(x)
  if x == vim.NIL then
    return nil
  end
  return x
end
M.val = val

function M.state(root)
  local st = M.states[root]
  if not st then
    st = { queue = {}, streamed = 0, subagents = {} }
    M.states[root] = st
  end
  return st
end

function M.notify_error(msg)
  vim.notify("dev: " .. msg, vim.log.levels.ERROR)
end

--- Whether `buf` is a normal file buffer the client should attach to.
function M.is_file_buf(buf)
  return api.nvim_buf_is_valid(buf) and vim.bo[buf].buftype == "" and api.nvim_buf_get_name(buf) ~= ""
end

local root_cache = {}

--- `dir` with its symbolic links resolved, as the daemon keys roots and lists contexts.
local function resolved(dir)
  return vim.fs.normalize(vim.uv.fs_realpath(dir) or dir)
end

local cwd_cache = {}

local function cwd()
  local dir = vim.fn.getcwd()
  if cwd_cache.dir ~= dir then
    cwd_cache = { dir = dir, root = resolved(dir) }
  end
  return cwd_cache.root
end

--- Workspace root of `buf` (default: current buffer): nearest `.git` ancestor, else cwd; resolved.
function M.root(buf)
  if buf == nil or buf == 0 then
    buf = api.nvim_get_current_buf()
  end
  local fixed = vim.b[buf].dev_root
  if fixed then
    return fixed
  end
  local name = api.nvim_buf_get_name(buf)
  local cached = root_cache[buf]
  if cached and cached.name == name then
    return cached.root
  end
  local ok, root = pcall(vim.fs.root, buf, ".git")
  if not ok or not root then
    return cwd()
  end
  root = resolved(root)
  -- Cached because status() calls this on every statusline redraw.
  root_cache[buf] = { name = name, root = root }
  return root
end

--- Whether `path` lies under `root`.
function M.under(root, path)
  return path:sub(1, #root + 1) == root .. "/"
end

function M.get(root)
  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    if c.root_dir == root and not c:is_stopped() then
      return c
    end
  end
end

-- Updates that leave the state shown in the bar and the statusline as it is.
local STREAMED = {
  message = true,
  thought = true,
  tool_call = true,
  tool_call_update = true,
  plan = true,
  compaction_summary = true,
}

local function on_update(_, params)
  local root = params.root
  local st = M.state(root)
  if params.seq and st.seq and params.seq <= st.seq then
    return
  end
  st.seq = params.seq or st.seq
  local u = params.update
  local kind = u.kind
  if kind == "message" or kind == "thought" then
    -- The bar shows it at its next redraw.
    st.streamed = st.streamed + #(u.text or "")
  elseif kind == "usage" then
    st.usage = u
    return
  elseif kind == "config" then
    st.config = val(u.options)
    require("dev.input").hint(root)
    return
  elseif kind == "commands" then
    st.commands = val(u.commands)
    return
  elseif kind == "compaction" then
    st.compacting = u.status == "started"
  elseif kind == "note" and val(u.switch) then
    M.on_switch(root, val(u.switch.to))
  elseif kind == "turn_started" then
    st.session = st.session or { agent = st.agent, turns = 0 }
    st.session.agent = val(u.agent) or st.session.agent
    st.session.state = "working"
    st.turn_started = vim.uv.now()
    st.streamed = 0
  elseif kind == "turn_ended" then
    st.turn_started = nil
    if st.session then
      st.session.state = "idle"
      st.session.turns = (st.session.turns or 0) + 1
    end
    require("dev.permission").drop(root)
    require("dev.review").refresh(root)
  end
  M.on_update(root, u)
  require("dev.activity").apply(root, u, true)
  if kind == "turn_ended" or ((kind == "tool_call" or kind == "tool_call_update") and u.status == "completed") then
    pcall(vim.cmd.checktime)
  end
  if not STREAMED[kind] then
    require("dev.input").refresh()
    vim.cmd.redrawstatus()
    if kind == "turn_started" or kind == "turn_ended" then
      require("dev.statusline").update(root)
    end
  end
end

local function on_roots(_, params)
  M.roots = val(params.roots) or {}
  for _, r in ipairs(M.roots) do
    local st = M.state(r.root)
    st.subagents = val(r.subagents) or {}
    st.compacting = val(r.compacting) == true
    M.on_roots(r)
  end
  M.on_roots_changed(M.roots)
  require("dev.input").refresh()
end

local function on_permission(_, params)
  require("dev.permission").push(params)
end

--- Subscribes to `root` and rebuilds the activity view from the replayed events.
function M.subscribe(root)
  M.request(root, "dev/subscribe", { root = root }, function(err, result)
    if err or not result then
      return
    end
    local st = M.state(root)
    local session = val(result.session)
    st.review = session and tonumber(val(session.review)) or st.review
    st.files = session and tonumber(val(session.review_files)) or st.files
    -- Without an agent, the session only carries the review count.
    st.session = session and val(session.agent) and session or nil
    st.turn_started = nil
    st.usage = st.session and val(st.session.usage)
    st.config = st.session and val(st.session.config)
    st.subagents = st.session and val(st.session.subagents) or {}
    st.commands = st.session and val(st.session.commands)
    st.compacting = st.session and val(st.session.compacting) == true
    local events = val(result.events) or {}
    st.seq = nil
    st.streamed = 0
    for _, ev in ipairs(events) do
      if type(ev.seq) == "number" then
        st.seq = math.max(st.seq or ev.seq, ev.seq)
      end
      local u = ev.update or ev
      if u.kind == "turn_started" then
        st.streamed = 0
      elseif u.kind == "message" or u.kind == "thought" then
        st.streamed = st.streamed + #(u.text or "")
      end
    end
    require("dev.activity").rebuild(root, events)
    local live = {}
    for _, a in ipairs(st.subagents) do
      live[a.id] = true
    end
    require("dev.activity").live(root, live)
    for _, p in ipairs(val(result.permissions) or {}) do
      p.root, p.replayed = p.root or root, true
      require("dev.permission").push(p)
    end
    require("dev.input").refresh()
    require("dev.input").hint(root)
    require("dev.statusline").update(root)
    vim.cmd.redrawstatus()
  end)
end

local function on_init(client)
  local st = M.state(client.root_dir)
  M.subscribe(client.root_dir)
  client:request("dev/agents", {}, function(err, result)
    if not err and result then
      for _, a in ipairs(result.agents or {}) do
        M.agents[a.id] = a
      end
    end
  end)
  client:request("dev/watch", {}, function(err, result)
    if not err and result then
      on_roots(nil, result)
    end
  end)
  local queue = st.queue
  st.queue = {}
  for _, fn in ipairs(queue) do
    fn(client)
  end
  -- For the labels: which roots are contexts; and the PR list subscription, if its connection went.
  require("dev.pr.context").client_ready(client)
end

local warned = false

local function runnable(cmd)
  if type(cmd) == "table" and vim.fn.executable(cmd[1]) ~= 1 then
    if not warned then
      warned = true
      M.notify_error(("%s not found in PATH"):format(cmd[1]))
    end
    return false
  end
  return true
end

--- Base `dev` server config, served by `lsp/dev.lua` so that `vim.lsp.config("dev", ...)`
--- from the user takes precedence whatever the load order.
function M.config()
  return {
    cmd = { "dev-ls" },
    root_dir = function(buf, on_dir)
      if M.is_file_buf(buf) and runnable(vim.lsp.config.dev.cmd) then
        on_dir(M.root(buf))
      end
    end,
    handlers = {
      ["dev/update"] = on_update,
      ["dev/permission"] = on_permission,
      ["dev/roots"] = on_roots,
      ["dev/prs/changed"] = function(_, params)
        require("dev.pr.context").prs_changed(params)
      end,
      ["dev/contexts/changed"] = function(_, params)
        require("dev.pr.context").contexts_changed(params)
      end,
      ["dev/context/changed"] = function(_, params)
        require("dev.pr.context").changed(params)
      end,
      ["dev/clone/progress"] = function(_, params)
        require("dev.pr.context").clone_progress(params)
      end,
    },
    on_init = on_init,
    on_exit = function(_, _, client_id)
      local client = vim.lsp.get_client_by_id(client_id)
      local root = client and client.root_dir
      vim.schedule(function()
        require("dev.pr.context").client_gone(client_id)
        if root and not M.get(root) then
          M.state(root).session = nil
          M.state(root).compacting = nil
          M.on_exit(root)
          require("dev.input").refresh()
          vim.cmd.redrawstatus()
        end
      end)
    end,
  }
end

--- Enables the `dev` config, so every normal file buffer with a filetype gets the client of
--- its root. `cmd` overrides the configured command when given.
function M.setup(cmd)
  if cmd then
    vim.lsp.config("dev", { cmd = cmd })
  end
  vim.lsp.enable("dev")
end

--- Returns the running client for `root`, starting it if needed; attaches `buf` when given.
--- Used where no file buffer triggered the start (commands, restart).
function M.ensure(root, buf)
  local client = M.get(root)
  if client and not buf then
    return client
  end
  local config = vim.deepcopy(vim.lsp.config.dev)
  if not runnable(config.cmd) then
    return nil
  end
  config.name = "dev"
  config.root_dir = root
  local id = vim.lsp.start(config, { bufnr = buf, attach = buf ~= nil })
  return id and vim.lsp.get_client_by_id(id)
end

--- Sends `method` to the client of `root` (started on demand, deferred until initialized).
--- Errors are notified unless `quiet`; `cb(err, result)` is called either way, with an `err`
--- of the same shape when the request could not be made at all.
function M.request(root, method, params, cb, quiet)
  local function failed(message)
    if not quiet then
      M.notify_error(message)
    end
    if cb then
      cb({ message = message })
    end
  end
  local client = M.ensure(root)
  if not client then
    return failed(method .. ": no dev client")
  end
  local function go(c)
    local ok = c:request(method, params, function(err, result)
      if err and not quiet then
        M.notify_error(err.message or vim.inspect(err))
      end
      if cb then
        cb(err, result)
      end
    end)
    if not ok then
      failed(method .. ": client is not running")
    end
  end
  if client.initialized then
    go(client)
  else
    table.insert(M.state(root).queue, go)
  end
end

return M
