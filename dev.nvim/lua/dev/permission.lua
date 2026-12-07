local M = {}

-- Requests are prompted one at a time: `vim.ui.select` UIs do not stack well.
local queue = {}
local active

local function same(a, b)
  return a and a.root == b.root and a.id == b.id
end

local function next_request()
  if active or #queue == 0 then
    return
  end
  active = table.remove(queue, 1)
  local p = active
  vim.ui.select(p.options or {}, {
    prompt = "dev: " .. (p.title or "permission"),
    kind = "dev.permission",
    format_item = function(o)
      return o.name
    end,
  }, function(choice)
    active = nil
    require("dev.client").request(p.root, "dev/permissionReply", {
      root = p.root,
      id = p.id,
      option_id = choice and choice.id or vim.NIL,
    })
    require("dev.activity").permission_done(p.root, p.id, choice)
    vim.cmd.redrawstatus()
    vim.schedule(next_request)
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
  next_request()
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
