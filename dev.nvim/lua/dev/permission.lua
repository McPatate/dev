local M = {}

-- Requests are prompted one at a time: `vim.ui.select` UIs do not stack well. `queue` holds the
-- waiting requests in the order they are asked; a dismissed one goes to its end and is asked
-- again only by `M.ask`, so that `:DevPermission` reaches each waiting request in turn.
local queue = {}
local active
-- Whether the prompt of `active` is open: it waits for the user to pause otherwise.
local shown = false

local function same(a, b)
  return a and a.root == b.root and a.id == b.id
end

--- The requests waiting for an answer, the one being asked first.
local function waiting()
  return active and { active, unpack(queue) } or queue
end

--- Whether request `p` waits for the user to ask for it: dismissed, or no prompt is open.
local function unprompted(p)
  return p.dismissed or not shown
end

local key

--- The keys that ask a waiting request again, as the user would write them; looked up again
--- whenever the waiting requests change.
function M.key()
  if key then
    return key
  end
  key = ":DevPermission"
  local leader = vim.g.mapleader or "\\"
  for _, m in ipairs(vim.api.nvim_get_keymap("n")) do
    if m.rhs and m.rhs:find("DevPermission", 1, true) then
      local lhs = m.lhs
      if leader ~= "" and vim.startswith(lhs, leader) then
        key = "<leader>" .. vim.fn.keytrans(lhs:sub(#leader + 1))
      else
        key = vim.fn.keytrans(lhs)
      end
      break
    end
  end
  return key
end

--- Shows on the line of every waiting request whether it waits for the user to ask for it.
local function sync()
  key = nil
  for _, p in ipairs(waiting()) do
    local hint = unprompted(p)
    if p.hinted ~= hint then
      p.hinted = hint
      require("dev.activity").permission_hint(p.root, p.id, hint and M.key())
    end
  end
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
end

local ask

local function prompt(p)
  p.asked = (p.asked or 0) + 1
  local asked = p.asked
  shown = true
  vim.ui.select(p.options or {}, {
    prompt = "dev: " .. (p.title or "permission"),
    kind = "dev.permission",
    format_item = function(o)
      return o.name
    end,
  }, function(choice)
    -- A prompt another picker replaced may never answer, or answer after it was asked again.
    if active ~= p or p.asked ~= asked then
      return
    end
    active, shown = nil, false
    if choice then
      require("dev.client").request(p.root, "dev/permissionReply", { root = p.root, id = p.id, option_id = choice.id })
      require("dev.activity").permission_done(p.root, p.id, choice)
    else
      p.dismissed = true
      queue[#queue + 1] = p
    end
    vim.schedule(function()
      ask(false)
    end)
  end)
end

--- Milliseconds without a key before a waiting request is prompted for: a picker opening while
--- the user types or moves would take the keys.
M.PAUSE = 400

local keys = vim.api.nvim_create_namespace("dev.permission.keys")
-- Runs only while a request waits to be prompted for: restarted by every key.
local timer

local function unwatch()
  if timer then
    vim.on_key(nil, keys)
    timer:close()
    timer = nil
  end
end

local function normal()
  local mode = vim.api.nvim_get_mode()
  return mode.mode == "n" and not mode.blocking
end

--- Prompts for the active request once the user paused in normal mode; one the editor found
--- waiting when it subscribed also waits for the panel of its root.
local function paused()
  if not active or shown then
    return unwatch()
  end
  if normal() and (not active.replayed or require("dev.panel").is_open(active.root)) then
    unwatch()
    prompt(active)
    sync()
  end
end

local on_pause = vim.schedule_wrap(paused)

local function watch()
  if not timer then
    timer = assert(vim.uv.new_timer())
    vim.on_key(function()
      timer:start(M.PAUSE, 0, on_pause)
    end, keys)
  end
  timer:start(M.PAUSE, 0, on_pause)
end

--- Prompts for the active request, else for the first waiting one that was not dismissed, or
--- any waiting one when `explicit`; false when there is none. Unless `explicit`, the prompt
--- waits for the user to pause (see `paused`).
function ask(explicit)
  if not active then
    for i, p in ipairs(queue) do
      if explicit or not p.dismissed then
        active = table.remove(queue, i)
        active.dismissed = nil
        break
      end
    end
  end
  if active and explicit and normal() then
    unwatch()
    prompt(active)
  elseif active and not shown then
    watch()
  else
    unwatch()
  end
  sync()
  return active ~= nil
end

--- Prompts for the request being asked (another picker may have replaced its prompt), else for
--- the oldest waiting one, dismissed or not; false when none waits.
function M.ask()
  return ask(true)
end

--- For a picker of dev's own about to open over the permission prompt, if one is open: returns
--- the function to call once that picker is done, which asks the permission again (once); with
--- `idle`, once the user paused: a picker opening while another one settles may not show.
function M.displace()
  local replaced = active
  if replaced then
    -- The replaced picker may answer nil when closed: that is not the user dismissing it.
    replaced.asked = (replaced.asked or 0) + 1
  end
  return function(idle)
    if replaced and active == replaced then
      if idle then
        shown = false
        ask(false)
      else
        vim.schedule(M.ask)
      end
    end
    replaced = nil
  end
end

--- `vim.ui.select` for dev's own questions: a permission prompt it replaced comes back once
--- it is answered.
function M.select(items, opts, on_choice)
  local closed = M.displace()
  vim.ui.select(items, opts, function(...)
    on_choice(...)
    closed()
  end)
end

--- Queues a `dev/permission` request; one already waiting is ignored (resubscribe replays them).
function M.push(p)
  local fresh = require("dev.activity").permission(p.root, p)
  for _, q in ipairs(waiting()) do
    if same(q, p) then
      if fresh then
        -- A rebuilt view lost the hint.
        q.hinted = nil
        sync()
      end
      return
    end
  end
  queue[#queue + 1] = p
  if active then
    sync()
  else
    ask(false)
  end
end

--- Drops the requests of `root` not being asked (its turn is over); their lines say so.
function M.drop(root)
  queue = vim.tbl_filter(function(p)
    if p.root == root then
      require("dev.activity").permission_done(root, p.id, { name = "not answered", kind = "reject" })
    end
    return p.root ~= root
  end, queue)
end

--- Number of requests of `root` waiting for an answer.
function M.pending(root)
  local n = (active and active.root == root) and 1 or 0
  for _, p in ipairs(queue) do
    if p.root == root then
      n = n + 1
    end
  end
  return n
end

--- Whether a request of `root` waits for the user to ask for it (see `M.key`).
function M.unprompted(root)
  for _, p in ipairs(waiting()) do
    if p.root == root and unprompted(p) then
      return true
    end
  end
  return false
end

return M
