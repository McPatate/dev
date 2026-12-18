--- The files open in a workspace of several trees are listed by tree: those of the tree the
--- editor is in (its working directory) are in the buffer list, those of the workspace's other
--- trees stay open out of it, and come back in it when the editor goes to their tree. A session
--- keeps them all; they go with their tree.
local api = vim.api
local conn = require("dev.client")

local M = {}

--- The buffers taken out of the list for being of another tree.
local parked = {}

local function relist(buf)
  parked[buf] = nil
  if api.nvim_buf_is_valid(buf) then
    vim.bo[buf].buflisted = true
  end
end

--- Lists the files of the tree the editor is in and takes those of the workspace's other trees
--- out of the list: but for the ones a window shows or that have unsaved changes, which stay in
--- sight. Outside a tree of a workspace, every file is listed.
function M.follow()
  local ws = require("dev.workspace")
  local cwd = vim.fn.getcwd(-1, -1)
  cwd = vim.fs.normalize(vim.uv.fs_realpath(cwd) or cwd)
  local w = ws.of(cwd)
  local at = w and ws.tree_at(w, cwd)
  local function tree_of(buf)
    local t = ws.tree_at(w, vim.fs.normalize(api.nvim_buf_get_name(buf)))
    return t and t.path
  end
  for buf in pairs(parked) do
    if not (at and api.nvim_buf_is_valid(buf)) or tree_of(buf) == at.path then
      relist(buf)
    end
  end
  if not at then
    return
  end
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if
      vim.bo[buf].buflisted
      and vim.bo[buf].buftype == ""
      and api.nvim_buf_get_name(buf) ~= ""
      and not vim.bo[buf].modified
      and #vim.fn.win_findbuf(buf) == 0
    then
      local tree = tree_of(buf)
      if tree and tree ~= at.path then
        parked[buf] = true
        vim.bo[buf].buflisted = false
      end
    end
  end
  vim.cmd.redrawtabline()
end

--- Runs `fn` with every file in the list, those of the other trees too: what a session keeps.
function M.with_all(fn)
  for buf in pairs(parked) do
    relist(buf)
  end
  local out = { pcall(fn) }
  M.follow()
  if not out[1] then
    error(out[2], 0)
  end
  return unpack(out, 2)
end

local group = api.nvim_create_augroup("dev.tabs", { clear = true })
api.nvim_create_autocmd("DirChanged", {
  group = group,
  pattern = "global",
  callback = function()
    vim.schedule(M.follow)
  end,
})
api.nvim_create_autocmd("BufWipeout", {
  group = group,
  callback = function(ev)
    parked[ev.buf] = nil
  end,
})

return M
