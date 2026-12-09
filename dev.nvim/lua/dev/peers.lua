--- Workspaces of the other hosts' daemons (the local daemon's peers, see `dev peer`): their
--- conversations are had from here, relayed by the local daemon. Such a workspace goes by
--- `dev://NAME/path`, `/path` being its directory on that host; its files are not here.
local conn = require("dev.client")

local val = conn.val

local M = {}

local function notify(msg, level)
  vim.notify("dev: " .. msg, level or vim.log.levels.INFO)
end

--- The host and the path there of the workspace `root` of a peer; nil for a local one.
function M.parse(root)
  local host, path = tostring(root):match("^dev://([^/]+)(/.*)$")
  return host, path
end

--- What a peer's workspace `root` is called: `home:/srv/proj`; nil for a local one.
function M.label(root)
  local host, path = M.parse(root)
  return host and ("%s:%s"):format(host, path) or nil
end

--- Shows the conversation of the peer's workspace `root` and makes it the one the editor's
--- commands act on, whatever file is open, until `M.leave`.
function M.open(root)
  if not M.parse(root) then
    return notify("not a workspace of a peer: " .. tostring(root), vim.log.levels.WARN)
  end
  conn.pinned = root
  conn.ensure(root)
  require("dev.panel").open(root)
  notify(("in %s · :DevPeer! to come back to the local workspace"):format(M.label(root)))
end

--- Back to the workspace of the files open here.
function M.leave()
  local was = conn.pinned
  if not was then
    return notify("in no workspace of a peer")
  end
  conn.pinned = nil
  local panel = require("dev.panel")
  if panel.is_open(was) then
    panel.open(conn.root())
  end
  notify("back in the local workspace")
end

--- Makes a workspace on peer `host`, asking its name then the directory the work happens in
--- (made there when it does not exist), and goes to it.
local function create(host)
  vim.ui.input({ prompt = ("dev: name of the new workspace on %s: "):format(host) }, function(name)
    name = name and vim.trim(name) or ""
    if name == "" then
      return
    end
    local opts = { prompt = ("dev: its directory on %s: "):format(host), default = "~/Documents/work/" .. name }
    vim.ui.input(opts, function(dir)
      dir = dir and vim.trim(dir) or ""
      if dir == "" then
        return
      elseif not (dir:sub(1, 1) == "/" or dir:sub(1, 2) == "~/") then
        return notify("an absolute path there is needed, or one under ~/", vim.log.levels.WARN)
      end
      local params = { host = host, name = name, adopt = dir, make = true }
      conn.request(M.local_root(), "dev/workspace/create", params, function(err, made)
        if err then
          return notify(err.message or vim.inspect(err), vim.log.levels.ERROR)
        end
        M.open(("dev://%s%s"):format(host, val(made.home)))
      end, true)
    end)
  end)
end

--- Asks each reachable peer for its workspaces, then `cb(items)`: `{ host, root?, name?, state? }`,
--- one without a root for each peer, to make a workspace there.
local function list(peers, cb)
  local items, waiting = {}, #peers
  local function done()
    waiting = waiting - 1
    if waiting == 0 then
      cb(items)
    end
  end
  for _, p in ipairs(peers) do
    local seen = {}
    local function add(root, name, state)
      if not seen[root] then
        seen[root] = true
        items[#items + 1] = { host = p.name, root = root, name = name, state = state }
      end
    end
    -- The workspaces it has, then the directories with a conversation going on.
    conn.request(M.local_root(), "dev/workspaces", { host = p.name }, function(_, listed)
      for _, w in ipairs(listed and val(listed.workspaces) or {}) do
        add(("dev://%s%s"):format(p.name, w.home), val(w.name))
      end
      conn.request(M.local_root(), "dev/roots", { host = p.name }, function(err, res)
        for _, r in ipairs(not err and res and val(res.roots) or {}) do
          add(r.root, val(r.name), val(r.state))
        end
        items[#items + 1] = { host = p.name }
        done()
      end, true)
    end, true)
  end
end

--- The local workspace of the current buffer, whatever workspace of a peer the editor is in:
--- what is asked of the local daemon about its peers goes through its client.
function M.local_root()
  return conn.home(conn.tree())
end

--- Picks a workspace of a peer to go to, or makes one there.
function M.pick()
  conn.request(M.local_root(), "dev/peers", {}, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon has no peers: update it and :DevRestart"
      end
      return notify(message, vim.log.levels.WARN)
    end
    local all = val(res.peers) or {}
    local up = vim.tbl_filter(function(p)
      return p.state == "connected"
    end, all)
    if #up == 0 then
      return notify(#all == 0 and "no peer declared: see `dev peer add`" or "no peer is reachable: see `dev peer list`")
    end
    list(up, function(items)
      require("dev.sessions").choose(items, {
        prompt = "dev peer workspaces> ",
        kind = "dev.peers",
        format_item = function(item)
          if not item.root then
            return ("%s  new workspace…"):format(item.host)
          end
          local _, path = M.parse(item.root)
          local name = item.name and item.name .. "  " or ""
          return ("%s  %s%s%s"):format(item.host, name, path or item.root, item.state and "  " .. item.state or "")
        end,
      }, function(item)
        if not item then
          return
        elseif item.root then
          return M.open(item.root)
        end
        create(item.host)
      end)
    end)
  end, true)
end

return M
