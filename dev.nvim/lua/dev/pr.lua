local api = vim.api

local M = {}

--- A short label of the context at `root` (default: the current one): `acme/widget#12`,
--- `acme/widget:branch` for a branch without a PR, else nil.
function M.label(root)
  local context = require("dev.pr.context")
  if root then
    return context.label(root)
  end
  local c = context.current()
  return c and context.label(c.path)
end

function M.highlights()
  local links = {
    DevThread = "DiagnosticInfo",
    DevThreadResolved = "Comment",
    DevThreadPending = "DiagnosticHint",
    DevThreadOld = "Comment",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

--- Lines `first`..`last` of the visual selection, ending visual mode.
local function selected()
  local first, last = vim.fn.line("v"), vim.fn.line(".")
  vim.cmd("normal! \27")
  return math.min(first, last), math.max(first, last)
end

local function commands()
  local context = require("dev.pr.context")
  local threads = require("dev.pr.threads")
  local cmd = api.nvim_create_user_command
  cmd("DevPR", function(o)
    require("dev.pr.picker").pick(o.args)
  end, {
    nargs = "?",
    desc = "dev: pick a workspace, tree or PR; with owner/name#123 or a PR URL, open that PR",
  })
  cmd("DevPRCreate", function()
    require("dev.pr.create").create()
  end, { desc = "dev: push the branch of this branch context and open a draft PR, once confirmed" })
  cmd("DevPRRemove", function(o)
    context.remove(o.args)
  end, {
    nargs = "?",
    complete = function()
      local listed = require("dev.pr.context").lists() or {}
      local out = {}
      for _, c in ipairs(listed) do
        if c.kind ~= "local" or c.legacy then
          out[#out + 1] = c.number and ("%s#%d"):format(c.repo, c.number) or c.path
        end
      end
      return out
    end,
    desc = "dev: remove the context [path or owner/name#123] (default: the current one), once confirmed",
  })
  cmd("DevPRSweep", context.sweep, { desc = "dev: remove the contexts of merged or closed PRs that hold no work" })
  cmd("DevPRRefresh", context.refresh, { desc = "dev: fetch the PR list, the contexts and the threads anew" })
  cmd("DevPRThreads", threads.list, { desc = "dev: pick a review thread of the PR" })
  cmd("DevPRThread", threads.open_at_cursor, { desc = "dev: the conversation on the cursor line" })
  cmd("DevPRComment", function(o)
    threads.comment(o.line1, o.line2)
  end, { range = true, desc = "dev: write a comment on the line or range, for the pending review" })
  cmd("DevPRSuggest", function(o)
    threads.comment(o.line1, o.line2, true)
  end, { range = true, desc = "dev: write a suggestion for the line or range, for the pending review" })
  cmd("DevPRReady", function()
    context.ready()
  end, { desc = "dev: mark the PR ready for review, or a draft again, once confirmed" })
  cmd("DevPRSubmit", function()
    require("dev.pr.submit").submit()
  end, { desc = "dev: post the pending review, once confirmed" })
end

local function keymaps()
  local threads = require("dev.pr.threads")
  local map = function(lhs, fn, desc)
    vim.keymap.set("n", lhs, fn, { desc = desc })
  end
  map("<leader>aP", "<Cmd>DevPR<CR>", "dev: workspaces and PRs")
  map("<leader>aC", "<Cmd>DevPRCreate<CR>", "dev: create the draft PR")
  map("<leader>ao", threads.open_at_cursor, "dev: PR thread on the line")
  map("<leader>aw", function()
    local line = api.nvim_win_get_cursor(0)[1]
    threads.comment(line, line)
  end, "dev: PR comment on the line")
  vim.keymap.set("x", "<leader>aw", function()
    threads.comment(selected())
  end, { desc = "dev: PR comment on the lines" })
  map("<leader>aO", threads.old, "dev: the lines the PR deleted here, to comment on")
  map("<leader>aW", function()
    local line = api.nvim_win_get_cursor(0)[1]
    threads.comment(line, line, true)
  end, "dev: PR suggestion for the line")
  vim.keymap.set("x", "<leader>aW", function()
    local first, last = selected()
    threads.comment(first, last, true)
  end, { desc = "dev: PR suggestion for the lines" })
  map("<leader>ar", function()
    threads.jump(1)
  end, "dev: next PR thread")
  map("<leader>aR", function()
    threads.jump(-1)
  end, "dev: previous PR thread")
  map("<leader>aT", threads.list, "dev: PR threads")
  map("<leader>aV", "<Cmd>DevPRSubmit<CR>", "dev: submit the PR review")
end

--- Registers the PR commands, keys (unless dev's `keys` is off), highlights and autocmds.
function M.setup(group)
  M.highlights()
  api.nvim_create_autocmd("ColorScheme", { group = group, callback = M.highlights })
  require("dev.pr.threads").setup(group)
  require("dev.pr.editor").setup(group)
  local context = require("dev.pr.context")
  api.nvim_create_autocmd("VimLeavePre", {
    group = group,
    callback = function()
      -- Without a UI there is no layout to keep.
      if #api.nvim_list_uis() > 0 then
        context.keep()
      end
    end,
  })
  commands()
  if require("dev").opts.keys then
    keymaps()
  end
end

return M
