local api = vim.api

local M = {}

--- Per-conversation state, by conversation key (see `dev.sessions`; the root for `main`, whose
--- state also holds what belongs to the root): session (as reported by the daemon), seq of the
--- last update applied,
--- agent id used for the last send, `vim.uv.now()` at the start of the running turn when it
--- was seen live, bytes of text the agent streamed in the running turn, the latest context
--- usage (`{ used, size, cost? }`), the session's config options (`{ id, name, category?,
--- value, options }[]`), the live subagents (`{ id, name, task?, tools, model?, effort? }[]`), the commands running in
--- the background (`shells`: `{ id, command, since }[]`), the
--- slash commands (`{ name, description?, hint? }[]`), whether a compaction runs, the numbers of
--- hunks and of files waiting for review, and requests queued until the client is initialized.
---@type table<string, {session?: table, seq?: integer, agent?: string, turn_started?: integer, streamed: integer, usage?: table, config?: table[], subagents: table[], commands?: table[], compacting?: boolean, review?: integer, files?: integer, queue: function[]}>
M.states = {}

--- Called with `(key, update)` for each live update, before it is rendered; set by `dev`.
---@type fun(key: string, u: table)
M.on_update = function() end

--- Called with `(key, agent)` when the conversation `key` goes on with another agent.
M.on_switch = function() end

--- Called with each entry of a `dev/roots` notification; set by `dev`.
---@type fun(entry: table)
M.on_roots = function() end

--- The agent a prompt of a session that has none yet goes to, if the user chose one; set by
--- `dev`. Told to the daemon, for the options it lists to be that agent's.
---@type fun(): string?
M.wanted_agent = function() end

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
    st = { queue = {}, streamed = 0, subagents = {}, shells = {} }
    M.states[root] = st
  end
  return st
end

function M.notify_error(msg)
  vim.notify("dev: " .. msg, vim.log.levels.ERROR)
end

--- Whether `buf` is a normal file buffer the client should attach to.
function M.is_file_buf(buf)
  if not api.nvim_buf_is_valid(buf) then
    return false
  end
  local name, kind = api.nvim_buf_get_name(buf), vim.bo[buf].buftype
  -- A file of a peer is written by dev (see `dev.files`).
  return name ~= "" and (kind == "" or (kind == "acwrite" and require("dev.files").is(name)))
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

--- The home of the workspace of each tree of a named workspace (and of each review checkout
--- looked at from one), by resolved path; set by `dev.workspace`.
---@type table<string, string>
M.homes = {}

--- The home of the workspace whose tree (or home) `path` is: `path` itself for a tree that is
--- its own workspace.
function M.home(path)
  return M.homes[path] or path
end

--- The git tree of `buf` (default: current buffer): nearest `.git` ancestor, else cwd;
--- resolved. For a buffer of dev's own, the tree its workspace looks at.
function M.tree(buf)
  if buf == nil or buf == 0 then
    buf = api.nvim_get_current_buf()
  end
  local fixed = vim.b[buf].dev_root
  if fixed then
    return require("dev.workspace").focus(fixed)
  end
  local name = api.nvim_buf_get_name(buf)
  if vim.bo[buf].buftype == "acwrite" and require("dev.files").is(name) then
    return require("dev.files").root_of(name)
  end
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

--- The workspace of a peer the editor is in (see `dev.peers`): the conversation root of every
--- buffer but dev's own, whose files are here.
---@type string?
M.pinned = nil

--- The conversation root of `buf` (default: current buffer): the home of the workspace of its
--- tree, unless the editor is in a workspace of a peer.
function M.root(buf)
  if buf == nil or buf == 0 then
    buf = api.nvim_get_current_buf()
  end
  local fixed = vim.b[buf].dev_root
  if fixed then
    return fixed
  end
  if M.pinned then
    return M.pinned
  end
  return M.home(M.tree(buf))
end

--- `name`, a buffer's or a file's, as the paths under a root are spelled: normalized, the
--- file of a peer (`dev://NAME/path`, see `dev.files`) as it is.
function M.normal(name)
  return name:find("^dev://") and name or vim.fs.normalize(name)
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
  local sessions = require("dev.sessions")
  local root = params.root
  local key = sessions.key(root, val(params.session))
  -- Sent to a connection that sent to a session it does not show: nothing shows it.
  if key ~= root and not sessions.is_subscribed(key) then
    return
  end
  local st = M.state(key)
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
    require("dev.input").hint(key)
    return
  elseif kind == "commands" then
    st.commands = val(u.commands)
    return
  elseif kind == "compaction" then
    st.compacting = u.status == "started"
  elseif kind == "note" and val(u.switch) then
    M.on_switch(key, val(u.switch.to))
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
    sessions.turn_ended(key)
    require("dev.permission").drop(key)
    require("dev.review").refresh(root)
  end
  M.on_update(key, u)
  require("dev.activity").apply(key, u, true)
  if kind == "turn_ended" or ((kind == "tool_call" or kind == "tool_call_update") and u.status == "completed") then
    pcall(vim.cmd.checktime)
    require("dev.files").refresh()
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
    st.shells = val(r.shells) or {}
    st.compacting = val(r.compacting) == true
    M.on_roots(r)
  end
  M.on_roots_changed(M.roots)
  require("dev.input").refresh()
end

local function on_permission(_, params)
  local sessions = require("dev.sessions")
  params.key = sessions.key(params.root, val(params.session))
  if params.key ~= params.root and not sessions.is_subscribed(params.key) then
    return
  end
  require("dev.permission").push(params)
end

--- Subscribes to the conversation `key` and rebuilds its view from the replayed events; then
--- calls `done()`, if given.
function M.subscribe(key, done)
  local sessions = require("dev.sessions")
  local root, name = sessions.split(key)
  -- An older daemon would answer with `main`'s conversation.
  if name ~= sessions.MAIN and sessions.supported(root) == false then
    return
  end
  sessions.set_subscribed(key, true)
  local params = sessions.params(key, {})
  -- By its id when known: renamed while this editor did not hear it, it is still the same.
  params.session = name ~= sessions.MAIN and sessions.id(key) or params.session
  params.agent = M.wanted_agent()
  M.request(root, "dev/subscribe", params, function(err, result)
    if err or not result then
      if name == sessions.MAIN then
        return
      elseif err and (err.message or ""):find("there is no session", 1, true) then
        sessions.lost(key)
      else
        sessions.set_subscribed(key, false)
        M.notify_error(err and err.message or "dev/subscribe: no answer")
      end
      return
    end
    if val(result.sessions) then
      sessions.set_list(root, result.sessions)
    elseif name == sessions.MAIN then
      sessions.unsupported(root)
    end
    local st = M.state(key)
    local session = val(result.session)
    if key == root then
      st.review = session and tonumber(val(session.review)) or st.review
      st.files = session and tonumber(val(session.review_files)) or st.files
    end
    -- Without an agent, the session only carries the review count.
    st.session = session and val(session.agent) and session or nil
    st.turn_started = nil
    st.usage = st.session and val(st.session.usage)
    -- Before its agent ran, the options are those that agent last listed elsewhere.
    st.config = st.session and val(st.session.config) or val(result.config)
    st.subagents = st.session and val(st.session.subagents) or {}
    st.shells = st.session and val(st.session.shells) or {}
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
    require("dev.activity").rebuild(key, events)
    local live = {}
    for _, a in ipairs(st.subagents) do
      live[a.id] = true
    end
    require("dev.activity").live(key, live)
    for _, p in ipairs(val(result.permissions) or {}) do
      p.root, p.replayed = p.root or root, true
      p.key = key
      require("dev.permission").push(p)
    end
    require("dev.input").refresh()
    require("dev.input").hint(key)
    require("dev.statusline").update(root)
    vim.cmd.redrawstatus()
    if done then
      done()
    end
  end, name ~= sessions.MAIN)
end

local function on_init(client)
  local st = M.state(client.root_dir)
  -- After a restart, again the sessions this editor looked at. A tree of a workspace has no
  -- conversation of its own: asked as one, it would get its workspace's whole conversation in
  -- a view nothing shows, so the workspaces are known first.
  local function again()
    if M.home(client.root_dir) == client.root_dir then
      for _, key in ipairs(require("dev.sessions").subscribed(client.root_dir)) do
        M.subscribe(key)
      end
    end
  end
  local workspace = require("dev.workspace")
  if workspace.list() then
    again()
  else
    workspace.load(again)
  end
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
  require("dev.workspace").ensure_loaded()
  require("dev.plugins").client_ready(client)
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
        -- Its files are here whatever workspace the editor is in.
        on_dir(M.home(M.tree(buf)))
      end
    end,
    handlers = {
      ["dev/update"] = on_update,
      ["dev/permission"] = on_permission,
      ["dev/questionDone"] = function(_, params)
        local key = require("dev.sessions").key(params.root, val(params.session))
        require("dev.permission").resolved(key, params.id)
      end,
      ["dev/roots"] = on_roots,
      ["dev/sessions/changed"] = function(_, params)
        require("dev.sessions").changed(params)
      end,
      ["dev/session/draft"] = function(_, params)
        require("dev.sessions").draft(params)
      end,
      ["dev/prs/changed"] = function(_, params)
        require("dev.pr.context").prs_changed(params)
      end,
      ["dev/workspaces/changed"] = function(_, params)
        require("dev.workspace").changed(params)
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
      ["dev/lsp/message"] = function(_, params)
        require("dev.lsp").message(params)
      end,
      ["dev/lsp/exit"] = function(_, params)
        require("dev.lsp").exit(params)
      end,
      ["dev/peer/lost"] = function(_, params)
        require("dev.lsp").lost(params)
      end,
      ["dev/plugins/changed"] = function(_, params)
        require("dev.plugins").changed(params)
      end,
      ["dev/plugin/offer"] = function(_, params)
        require("dev.plugins").offer(params)
      end,
    },
    on_init = on_init,
    on_exit = function(_, _, client_id)
      local client = vim.lsp.get_client_by_id(client_id)
      local root = client and client.root_dir
      vim.schedule(function()
        require("dev.pr.context").client_gone(client_id)
        if root and not M.get(root) then
          for key, st in pairs(M.states) do
            if require("dev.sessions").root_of(key) == root then
              st.session, st.compacting = nil, nil
            end
          end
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
