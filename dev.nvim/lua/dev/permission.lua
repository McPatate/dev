local M = {}

-- Requests are prompted one at a time: `vim.ui.select` UIs do not stack well.
local queue = {}
local active

local function same(a, b)
  return a and a.root == b.root and a.id == b.id
end

local function prompt(p)
  p.asked = (p.asked or 0) + 1
  local asked = p.asked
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
    active = nil
    require("dev.client").request(p.root, "dev/permissionReply", {
      root = p.root,
      id = p.id,
      option_id = choice and choice.id or vim.NIL,
    })
    require("dev.activity").permission_done(p.root, p.id, choice)
    vim.cmd.redrawstatus()
    vim.schedule(M.ask)
  end)
end

local deferred = false

--- Prompts for the request being asked again (another picker may have replaced its prompt),
--- else for the next waiting one; false when none waits. Outside normal mode the prompt waits
--- for it: a picker opening while the user types would take the keys.
function M.ask()
  active = active or table.remove(queue, 1)
  if not active then
    return false
  end
  if vim.api.nvim_get_mode().mode:sub(1, 1) == "n" then
    prompt(active)
  elseif not deferred then
    deferred = true
    vim.api.nvim_create_autocmd("ModeChanged", {
      pattern = "*:n",
      once = true,
      callback = function()
        deferred = false
        vim.schedule(M.ask)
      end,
    })
  end
  return true
end

--- `vim.ui.select` for dev's own questions: a permission prompt it replaced comes back once
--- it is answered.
function M.select(items, opts, on_choice)
  local waiting = active
  vim.ui.select(items, opts, function(...)
    on_choice(...)
    if waiting and active == waiting then
      vim.schedule(M.ask)
    end
  end)
end

--- Queues a `dev/permission` request; one already pending is ignored (resubscribe replays them).
function M.push(p)
  require("dev.activity").permission(p.root, p)
  if same(active, p) then
    return
  end
  for _, q in ipairs(queue) do
    if same(q, p) then
      return
    end
  end
  queue[#queue + 1] = p
  vim.cmd.redrawstatus()
  if not active then
    M.ask()
  end
end

--- Drops the not yet prompted requests of `root` (its turn is over).
function M.drop(root)
  queue = vim.tbl_filter(function(p)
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

return M
