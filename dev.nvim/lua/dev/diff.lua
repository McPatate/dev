--- The whole diff of a file, inline: the buffer as it is against the file at the base its tree's
--- branch is reviewed from (the PR's), whatever was viewed or approved since. Asked for per
--- buffer, it follows what is typed there until it is asked off; a review's walk shows nothing
--- of its own in such a buffer.
local api = vim.api
local conn = require("dev.client")

local M = {}

local ns = api.nvim_create_namespace("dev.diff")

--- How long after a change of the buffer its diff is made again, in ms.
M.DELAY = 60

--- The buffers that show their diff: `{ base, timer? }`, `base` the text at the base.
local shown = {}

local function notify(msg)
  vim.notify("dev: " .. msg)
end

function M.on(buf)
  return shown[buf] ~= nil
end

local function draw(buf)
  local s = shown[buf]
  if not (s and api.nvim_buf_is_valid(buf)) then
    return
  end
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  local lines = api.nvim_buf_get_lines(buf, 0, -1, false)
  local text = table.concat(lines, "\n") .. "\n"
  local before = vim.split(s.base, "\n", { plain = true })
  local width, tab = vim.o.columns, (" "):rep(vim.bo[buf].tabstop)
  for _, h in ipairs(vim.text.diff(s.base, text, { result_type = "indices", algorithm = "histogram" })) do
    local a, ac, b, bc = unpack(h)
    for row = b, b + bc - 1 do
      api.nvim_buf_set_extmark(buf, ns, row - 1, 0, { line_hl_group = "DevReviewAdd", strict = false })
    end
    if ac > 0 then
      local gone = {}
      for l = a, a + ac - 1 do
        local line = (before[l] or ""):gsub("\t", tab)
        gone[#gone + 1] = { { line .. (" "):rep(width - api.nvim_strwidth(line)), "DevReviewDelete" } }
      end
      -- Lines only removed stand after line `b`, those replaced above the first that replaces them.
      local above = bc > 0 or b == 0
      local row = above and math.max(b, 1) or b
      api.nvim_buf_set_extmark(buf, ns, row - 1, 0, { virt_lines = gone, virt_lines_above = above, strict = false })
    end
  end
end

local function off(buf)
  local s = shown[buf]
  shown[buf] = nil
  if s and s.timer then
    s.timer:stop()
    s.timer:close()
  end
  if api.nvim_buf_is_valid(buf) then
    api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  end
  require("dev.review").redraw()
end

local function on(buf, base)
  shown[buf] = { base = base }
  api.nvim_buf_attach(buf, false, {
    on_lines = function()
      local s = shown[buf]
      if not s then
        return true
      end
      s.timer = s.timer or assert(vim.uv.new_timer())
      s.timer:stop()
      s.timer:start(
        M.DELAY,
        0,
        vim.schedule_wrap(function()
          draw(buf)
        end)
      )
    end,
    on_detach = function()
      off(buf)
    end,
    on_reload = function()
      vim.schedule(function()
        draw(buf)
      end)
    end,
  })
  draw(buf)
  require("dev.review").redraw()
end

--- Shows the whole diff of the file in the current buffer, or hides it.
function M.toggle()
  local buf = api.nvim_get_current_buf()
  if shown[buf] then
    return off(buf)
  end
  if not conn.is_file_buf(buf) then
    return notify("no file here to diff")
  end
  local root = conn.tree(buf)
  local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
  if not (root and conn.under(root, name)) then
    return notify("this file is in no tree to diff it in")
  end
  conn.request(root, "dev/pr/baseFile", { root = root, path = name:sub(#root + 2) }, function(err, res)
    if err or not res then
      local message = err and err.message or "no answer"
      if message:find("unknown method", 1, true) then
        message = "this daemon cannot give a file at its base: update it and :DevRestart"
      end
      return notify("no diff: " .. message)
    end
    local skipped = conn.val(res.skipped)
    if skipped then
      return notify(("no diff: the file at the base is %s"):format(skipped == "large" and "too large" or "not text"))
    end
    if not api.nvim_buf_is_valid(buf) or shown[buf] then
      return
    end
    -- A file the branch adds has nothing at the base: all of it is new.
    on(buf, conn.val(res.base) or "")
  end, true)
end

return M
