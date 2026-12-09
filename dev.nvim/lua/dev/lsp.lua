--- Language servers for the files of a peer (see `dev.files`): a server needs the files, so it
--- runs on their host, started by the daemon there, and its messages are carried through the
--- local daemon. The editor names a file `dev://NAME/path` and the server `file:///path`:
--- the addresses are rewritten both ways here.
---
--- The servers started for a file are those enabled here for its filetype
--- (`vim.lsp.enable()`), with their command run on the peer; `M.servers` adds to them.
local api = vim.api
local conn = require("dev.client")

local val = conn.val

local M = {}

--- Servers by filetype for the files of a peer, beside those enabled here: `{ name, cmd }`
--- each. For what starts its server without `vim.lsp.enable()`.
---@type table<string, { name: string, cmd: string[] }[]>
M.servers = { rust = { { name = "rust-analyzer", cmd = { "rust-analyzer" } } } }

--- The transports of the servers running, by `host:id`.
local running = {}

--- `value` with every string `fix` changes replaced, keys included.
local function rewritten(value, fix)
  if type(value) == "string" then
    return fix(value) or value
  elseif type(value) ~= "table" then
    return value
  end
  local out = {}
  for k, v in pairs(value) do
    out[type(k) == "string" and fix(k) or k] = rewritten(v, fix)
  end
  -- An empty table stays the object or the array it was.
  return setmetatable(out, getmetatable(value))
end

--- What turns the addresses of the editor into the server's on `host`, and back.
local function fixes(host)
  local prefix = ("dev://%s/"):format(host)
  local function out(s)
    if s:sub(1, #prefix) == prefix then
      return vim.uri_from_fname(s:sub(#prefix))
    end
  end
  local function back(s)
    if s:sub(1, 8) == "file:///" then
      return prefix:sub(1, -2) .. vim.uri_to_fname(s)
    end
  end
  return out, back
end

--- The transport of a server run with `command` in `root`, a root of a peer: what
--- `vim.lsp.start()` takes as `cmd`.
local function transport(root, command)
  local host, dir = require("dev.peers").parse(root)
  local out, back = fixes(host)
  return function(dispatchers)
    local t = { ids = 0, n = 0, callbacks = {}, replied = {}, queue = {}, closed = false }

    local function exited()
      if not t.closed then
        t.closed = true
        if t.id then
          running[host .. ":" .. t.id] = nil
        end
        dispatchers.on_exit(0, 0)
      end
    end

    local function post(payload)
      conn.request(root, "dev/lsp/send", { root = root, id = t.id, n = t.n, message = payload }, nil, true)
      t.n = t.n + 1
    end

    local function send(message)
      if t.closed then
        return false
      end
      message.jsonrpc = "2.0"
      local payload = vim.json.encode(rewritten(message, out))
      if t.id then
        post(payload)
      else
        t.queue[#t.queue + 1] = payload
      end
      return true
    end

    --- A message of the server, as the daemon told it.
    function t.receive(text)
      local ok, m = pcall(vim.json.decode, text)
      if not ok or type(m) ~= "table" then
        return
      end
      m = rewritten(m, back)
      if type(m.method) == "string" and m.id ~= nil and m.id ~= vim.NIL then
        local done, result, err = pcall(dispatchers.server_request, m.method, m.params)
        if not done then
          err = vim.lsp.rpc_response_error(vim.lsp.protocol.ErrorCodes.InternalError, result)
          result = nil
        end
        if err then
          send({ id = m.id, error = err })
        else
          send({ id = m.id, result = result == nil and vim.NIL or result })
        end
      elseif type(m.method) == "string" then
        dispatchers.notification(m.method, m.params)
      elseif type(m.id) == "number" then
        local replied, callback = t.replied[m.id], t.callbacks[m.id]
        t.replied[m.id], t.callbacks[m.id] = nil, nil
        if replied then
          replied(m.id)
        end
        local failed = m.error ~= nil and m.error ~= vim.NIL
        if callback and failed then
          if m.error.code ~= vim.lsp.protocol.ErrorCodes.RequestCancelled then
            callback(m.error)
          end
        elseif callback and m.result ~= nil then
          callback(nil, m.result)
        end
      end
    end

    t.exited = exited

    conn.request(root, "dev/lsp/start", { root = root, command = command }, function(err, res)
      if err or not res then
        local why = err and err.message or "no answer"
        vim.notify(("dev: %s was not started on %s: %s"):format(command[1], host, why), vim.log.levels.WARN)
        return exited()
      end
      t.id = val(res.id)
      if t.closed then
        return conn.request(root, "dev/lsp/stop", { root = root, id = t.id }, nil, true)
      end
      running[host .. ":" .. t.id] = t
      for _, payload in ipairs(t.queue) do
        post(payload)
      end
      t.queue = {}
    end, true)

    return {
      request = function(method, params, callback, replied)
        t.ids = t.ids + 1
        local id = t.ids
        if method == "initialize" and type(params) == "table" then
          -- The editor is on another host: no process there to watch, and a path of its own.
          params.processId, params.rootPath = vim.NIL, dir
        end
        if not send({ id = id, method = method, params = params }) then
          return false
        end
        t.callbacks[id], t.replied[id] = callback, replied
        return true, id
      end,
      notify = function(method, params)
        return send({ method = method, params = params })
      end,
      is_closing = function()
        return t.closed
      end,
      terminate = function()
        if t.id and not t.closed then
          conn.request(root, "dev/lsp/stop", { root = root, id = t.id }, nil, true)
        end
        exited()
      end,
    }
  end
end

--- `dev/lsp/message`: what a server wrote.
function M.message(params)
  local t = running[("%s:%s"):format(val(params.host), val(params.id))]
  if t then
    t.receive(params.message)
  end
end

--- `dev/lsp/exit`: a server is gone.
function M.exit(params)
  local t = running[("%s:%s"):format(val(params.host), val(params.id))]
  if t then
    t.exited()
  end
end

--- `dev/peer/lost`: the servers of that host are gone with the connection to it.
function M.lost(params)
  local prefix = tostring(val(params.host)) .. ":"
  for key, t in pairs(running) do
    if key:sub(1, #prefix) == prefix then
      t.exited()
    end
  end
end

--- The servers to run for a file of filetype `ft`: `{ name, config }` each.
local function wanted(ft)
  local out, seen = {}, {}
  for _, config in ipairs(vim.lsp.get_configs({ enabled = true, filetype = ft })) do
    if config.name ~= "dev" and type(config.cmd) == "table" then
      seen[config.name] = true
      out[#out + 1] = vim.deepcopy(config)
    end
  end
  for _, server in ipairs(M.servers[ft] or {}) do
    if not seen[server.name] then
      out[#out + 1] = vim.deepcopy(server)
    end
  end
  return out
end

--- Starts, for the file of a peer in `buf`, the servers of its filetype on that peer.
function M.attach(buf)
  local name = api.nvim_buf_get_name(buf)
  local files = require("dev.files")
  if not files.is(name) or vim.bo[buf].buftype ~= "acwrite" then
    return
  end
  local root = files.root_of(name)
  for _, config in ipairs(wanted(vim.bo[buf].filetype)) do
    config.cmd = transport(root, config.cmd)
    config.root_dir, config.root_markers, config.cmd_cwd, config.cmd_env = root, nil, nil, nil
    config.workspace_folders = { { uri = root, name = vim.fs.basename(root) } }
    -- The files are on the server's host: it watches them itself, the editor cannot.
    config.capabilities = vim.tbl_deep_extend(
      "force",
      vim.lsp.protocol.make_client_capabilities(),
      config.capabilities or {},
      { workspace = { didChangeWatchedFiles = { dynamicRegistration = false } } }
    )
    vim.lsp.start(config, { bufnr = buf })
  end
end

function M.setup()
  api.nvim_create_autocmd("FileType", {
    group = api.nvim_create_augroup("dev.lsp", { clear = true }),
    callback = function(ev)
      M.attach(ev.buf)
    end,
  })
end

return M
