--- What is done to a PR from its line of the review tree, besides its review, its checks and
--- its merge (see `dev.pr.checks`): reading what it says of itself, closing it, asking its
--- reviewers again.
local api = vim.api
local conn = require("dev.client")
local util = require("dev.pr.util")

local val = conn.val

local M = {}

--- Where a request about the PR of `node` goes, and what names the PR.
local function target(node)
  local root = node.root or node.tree.path
  return root, { root = root, number = node.link.pr, repo = node.repo }
end

--- Asks `method` about the PR of `node`, then `cb(result)`; a failure is told.
local function ask(node, method, extra, cb)
  local root, params = target(node)
  conn.request(root, method, vim.tbl_extend("force", params, extra or {}), function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon cannot do that to a PR: update it and :DevRestart"
      end
      return util.notify(message, vim.log.levels.WARN)
    end
    cb(res)
  end, true)
end

--- Shows what the PR of `node` says of itself, its title and description, in a buffer.
function M.describe(node)
  ask(node, "dev/pr/describe", nil, function(pr)
    local state = val(pr.draft) and "draft" or tostring(val(pr.state) or ""):lower()
    local lines = {
      ("# %s"):format(val(pr.title) or ""),
      "",
      ("#%s · %s · %s · %s into %s"):format(
        val(pr.number) or node.link.pr,
        state,
        val(pr.author) or "?",
        val(pr.branch) or "?",
        val(pr.base) or "?"
      ),
      val(pr.url) or "",
      "",
    }
    local body = (val(pr.body) or ""):gsub("\r", "")
    vim.list_extend(lines, vim.split(body, "\n", { plain = true }))
    local name = ("dev://pr/%s#%s"):format(node.repo or "", node.link.pr)
    local buf = vim.fn.bufnr(name)
    if buf < 0 then
      buf = api.nvim_create_buf(false, true)
      api.nvim_buf_set_name(buf, name)
      vim.bo[buf].buftype, vim.bo[buf].bufhidden, vim.bo[buf].swapfile = "nofile", "wipe", false
      vim.bo[buf].filetype = "markdown"
    end
    vim.bo[buf].modifiable = true
    api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    vim.bo[buf].modifiable = false
    require("dev.panel").show_in_editor(buf)
  end)
end

--- Closes the PR of `node` without merging it, once confirmed.
function M.close(node)
  local number = node.link.pr
  util.confirm(("dev: close PR #%d of %s without merging it?"):format(number, node.repo or "?"), "close", function()
    ask(node, "dev/pr/close", { confirm = true }, function()
      util.notify(("PR #%d closed"):format(number))
      require("dev.pr.checks").fetch(node)
    end)
  end)
end

--- Asks those who reviewed the PR of `node` to review it again.
function M.rerequest(node)
  ask(node, "dev/pr/rerequest", nil, function(res)
    local who = table.concat(val(res.reviewers) or {}, ", ")
    util.notify(("PR #%d: a review is asked of %s again"):format(node.link.pr, who))
  end)
end

return M
