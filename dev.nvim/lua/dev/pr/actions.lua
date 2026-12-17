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

local STATES =
  { APPROVED = "approved", CHANGES_REQUESTED = "changes requested", COMMENTED = "commented", DISMISSED = "dismissed" }

local function day(at)
  return tostring(val(at) or ""):sub(1, 10)
end

local function body_of(text)
  local body = vim.trim((val(text) or ""):gsub("\r", ""))
  return body == "" and {} or vim.split(body, "\n", { plain = true })
end

--- The line of the conversation that ends with what the PR adds and deletes.
local STAT = 3
local ns = api.nvim_create_namespace("dev.pr.describe")

--- The lines of the conversation of `pr` and what lies on them: `marks[row]` is the thread
--- whose header row `row` is. A resolved thread is its header alone unless `open[id]`.
local function conversation(pr, number, open)
  local state = val(pr.draft) and "draft" or tostring(val(pr.state) or ""):lower()
  local added, deleted = tonumber(val(pr.additions)), tonumber(val(pr.deletions))
  local lines = {
    ("# %s"):format(val(pr.title) or ""),
    "",
    ("#%s · %s · %s · %s into %s%s"):format(
      val(pr.number) or number,
      state,
      val(pr.author) or "?",
      val(pr.branch) or "?",
      val(pr.base) or "?",
      added and deleted and (" · +%d/-%d"):format(added, deleted) or ""
    ),
    val(pr.url) or "",
    "",
  }
  local marks = {}
  vim.list_extend(lines, body_of(pr.body))
  local function add(more)
    vim.list_extend(lines, more)
  end
  local function thread(t)
    local line, start = tonumber(val(t.line)), tonumber(val(t.start_line))
    local at = not line and t.path
      or start and ("%s:L%d-%d"):format(t.path, start, line)
      or ("%s:L%d"):format(t.path, line)
    local tags = {}
    if val(t.resolved) then
      tags[#tags + 1] = "resolved"
    end
    if val(t.outdated) then
      tags[#tags + 1] = "outdated"
    end
    local folded = val(t.resolved) and not open[t.id]
    if folded then
      tags[#tags + 1] = ("%d comment%s"):format(#t.comments, #t.comments == 1 and "" or "s")
    end
    add({
      "",
      ("### thread · %s · %s%s"):format(at, t.author, #tags > 0 and " · " .. table.concat(tags, ", ") or ""),
    })
    marks[#lines] = t
    if folded then
      return
    end
    if #(val(t.hunk) or {}) > 0 then
      add({ "```diff" })
      add(t.hunk)
      add({ "```" })
    end
    for _, c in ipairs(t.comments) do
      add({ ("**%s** · %s"):format(c.author, day(c.at)) })
      add(body_of(c.body))
      add({ "" })
    end
    lines[#lines] = nil
  end
  for _, e in ipairs(val(pr.entries) or {}) do
    if e.kind == "thread" then
      thread(e)
    elseif e.kind == "review" then
      local said = STATES[val(e.state)] or tostring(val(e.state) or ""):lower()
      add({ "", ("## review · %s · %s · %s"):format(e.author, said, day(e.at)) })
      add(body_of(e.body))
      for _, t in ipairs(val(e.threads) or {}) do
        thread(t)
      end
    else
      add({ "", ("## comment · %s · %s"):format(e.author, day(e.at)) })
      add(body_of(e.body))
    end
  end
  if val(pr.truncated) then
    add({ "", "_GitHub has more than is shown here._" })
  end
  return lines, marks
end

--- Shows the PR of `node` in a float, the cursor in it: what it says of itself, then what was
--- said of it in the order of time, the threads a review opened under it. `<CR>` on a
--- thread goes to its line with its conversation open, `<Tab>` opens or folds it (a resolved
--- one starts folded), `gx` opens the PR in the browser, `q` closes.
--- The lines of the stack `stack` (`dev/pr/stack`'s answer), bottom first: its place, its number,
--- its title and its branch for each PR, the ones in `here` (by number) marked, and what is not
--- an open PR up for review said after it. Returns the lines and, by line, the PR.
local function stack_lines(stack, here)
  local prs = val(stack.prs) or {}
  local lines = { ("Stack #%s · %d PRs · on %s"):format(stack.number, #prs, val(stack.base) or "?"), "" }
  local at, digits = {}, #tostring(#prs)
  local wide = 0
  for _, pr in ipairs(prs) do
    wide = math.max(wide, #tostring(pr.number))
  end
  for i, pr in ipairs(prs) do
    local said = pr.state ~= "open" and pr.state or (val(pr.draft) and "draft" or nil)
    lines[#lines + 1] = ("%s %" .. digits .. "d  #%-" .. wide .. "s  %s%s"):format(
      here[pr.number] and "●" or " ",
      i,
      pr.number,
      val(pr.title) or "",
      said and ("  · " .. said) or ""
    )
    at[#lines] = pr
    lines[#lines + 1] = ("%s  %s"):format((" "):rep(digits + wide + 5), val(pr.branch) or "")
    at[#lines] = pr
  end
  return lines, at
end

--- Shows the stack of GitHub's the PR of `node` is in: every PR of it from the bottom, with its
--- title and its branch, those of the workspace marked. `gx` opens the one under the cursor.
function M.stack(node)
  ask(node, "dev/pr/stack", nil, function(stack)
    if not val(stack.prs) then
      return util.notify(("PR #%d is in no stack on GitHub"):format(node.link.pr))
    end
    local here = {}
    for _, n in ipairs(require("dev.review").nodes(node.home)) do
      if n.link and n.link.pr and n.repo == node.repo then
        here[n.link.pr] = true
      end
    end
    local lines, at = stack_lines(stack, here)
    local buf = api.nvim_create_buf(false, true)
    vim.bo[buf].buftype, vim.bo[buf].bufhidden, vim.bo[buf].swapfile = "nofile", "wipe", false
    api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    vim.bo[buf].modifiable = false
    api.nvim_buf_set_extmark(buf, ns, 0, 0, { end_col = #lines[1], hl_group = "Title" })
    local width = 0
    for row, line in ipairs(lines) do
      width = math.max(width, vim.fn.strdisplaywidth(line))
      local pr = at[row]
      -- The branch under each PR, and a PR that is not up for review, dimmed.
      if pr and (line:match("^%s+%S+$") or pr.state ~= "open" or val(pr.draft)) then
        api.nvim_buf_set_extmark(buf, ns, row - 1, 0, { end_col = #line, hl_group = "Comment" })
      end
    end
    width = math.min(width + 2, vim.o.columns - 8)
    local height = math.max(1, math.min(#lines, vim.o.lines - 6))
    local win = api.nvim_open_win(buf, true, {
      relative = "editor",
      row = math.floor((vim.o.lines - height) / 2) - 1,
      col = math.floor((vim.o.columns - width) / 2),
      width = width,
      height = height,
      border = vim.o.winborder == "" and "rounded" or nil,
      title = (" stack #%s "):format(stack.number),
      title_pos = "center",
    })
    for option, value in pairs({
      wrap = false,
      number = false,
      relativenumber = false,
      signcolumn = "no",
      cursorline = true,
    }) do
      api.nvim_set_option_value(option, value, { scope = "local", win = win })
    end
    -- On the PR the stack was asked from.
    for row, pr in pairs(at) do
      if pr.number == node.link.pr and lines[row]:find("#" .. pr.number, 1, true) then
        api.nvim_win_set_cursor(win, { row, 0 })
      end
    end
    util.transient(win)
    local function close()
      if api.nvim_win_is_valid(win) then
        api.nvim_win_close(win, true)
      end
    end
    for _, lhs in ipairs({ "q", "<Esc>" }) do
      vim.keymap.set("n", lhs, close, { buf = buf, nowait = true, desc = "dev: close" })
    end
    vim.keymap.set("n", "gx", function()
      local pr = at[api.nvim_win_get_cursor(win)[1]]
      if pr and node.repo then
        vim.ui.open(("https://github.com/%s/pull/%s"):format(node.repo, pr.number))
      end
    end, { buf = buf, nowait = true, desc = "dev: open the PR of the line in the browser" })
  end)
end

function M.describe(node)
  local root = target(node)
  ask(node, "dev/pr/describe", nil, function(pr)
    local name = ("dev://pr/%s#%s"):format(node.repo or "", node.link.pr)
    local old = vim.fn.bufnr(name)
    if old > 0 then
      api.nvim_buf_delete(old, { force = true })
    end
    local buf = api.nvim_create_buf(false, true)
    api.nvim_buf_set_name(buf, name)
    vim.bo[buf].buftype, vim.bo[buf].bufhidden, vim.bo[buf].swapfile = "nofile", "wipe", false
    vim.bo[buf].filetype = "markdown"
    pcall(vim.treesitter.start, buf, "markdown")
    local open, marks = {}, {}
    local function render()
      local lines
      lines, marks = conversation(pr, node.link.pr, open)
      vim.bo[buf].modifiable = true
      api.nvim_buf_set_lines(buf, 0, -1, false, lines)
      vim.bo[buf].modifiable = false
      -- What the PR adds in green, what it deletes in red.
      api.nvim_buf_clear_namespace(buf, ns, 0, -1)
      local from, slash, to = lines[STAT]:match("()%+%d+()/%-%d+()$")
      if from then
        api.nvim_buf_set_extmark(buf, ns, STAT - 1, from - 1, { end_col = slash - 1, hl_group = "DevCheckPassed" })
        api.nvim_buf_set_extmark(buf, ns, STAT - 1, slash, { end_col = to - 1, hl_group = "DevCheckFailed" })
      end
      return #lines
    end
    local count = render()
    local width = math.min(100, vim.o.columns - 8)
    local height = math.max(1, math.min(count + 2, vim.o.lines - 6))
    local win = api.nvim_open_win(buf, true, {
      relative = "editor",
      row = math.floor((vim.o.lines - height) / 2) - 1,
      col = math.floor((vim.o.columns - width) / 2),
      width = width,
      height = height,
      border = vim.o.winborder == "" and "rounded" or nil,
      title = (" PR #%s "):format(node.link.pr),
      title_pos = "center",
    })
    for option, value in pairs({
      wrap = true,
      linebreak = true,
      conceallevel = 2,
      number = false,
      relativenumber = false,
      signcolumn = "no",
      foldcolumn = "0",
      statuscolumn = "",
      spell = false,
      winfixbuf = true,
    }) do
      api.nvim_set_option_value(option, value, { scope = "local", win = win })
    end
    local function close()
      if api.nvim_win_is_valid(win) then
        api.nvim_win_close(win, true)
      end
    end
    util.transient(win)
    local function map(lhs, fn, desc)
      vim.keymap.set("n", lhs, fn, { buf = buf, nowait = true, desc = "dev: " .. desc })
    end
    local function on_thread(what, fn)
      local t = marks[api.nvim_win_get_cursor(win)[1]]
      if not t then
        return util.notify(what .. ": put the cursor on a thread's line")
      end
      fn(t)
    end
    map("q", close, "close")
    map("<Esc>", close, "close")
    map("gx", function()
      if val(pr.url) then
        vim.ui.open(pr.url)
      end
    end, "open the PR in the browser")
    map("c", function()
      M.say(node, function()
        close()
        M.describe(node)
      end)
    end, "comment on the PR's conversation")
    map("<Tab>", function()
      on_thread("<Tab> opens or folds a thread", function(t)
        if not val(t.resolved) then
          return
        end
        open[t.id] = not open[t.id] or nil
        local row = api.nvim_win_get_cursor(win)[1]
        render()
        api.nvim_win_set_cursor(win, { row, 0 })
      end)
    end, "open or fold the resolved thread on the line")
    map("<CR>", function()
      on_thread("<CR> goes to a thread", function(t)
        require("dev.pr.threads").go(root, t.id, function(found)
          if found then
            return close()
          end
          util.notify("this PR is not the one checked out here: its threads are answered from its own tree")
        end)
      end)
    end, "go to the thread on the line, its conversation open")
  end)
end

--- Opens the editor for a comment on the conversation of the PR of `node`: the one of its page
--- on GitHub, which belongs to no line and to no review. Saved, it is posted once confirmed;
--- `done()` then, if given.
function M.say(node, done)
  local root, params = target(node)
  local number = node.link.pr
  require("dev.pr.editor").open({
    root = root,
    key = ("say:%s#%s"):format(node.repo or "", number),
    title = ("comment on PR #%s"):format(number),
    send = function(body, sent)
      local question = { prompt = ("dev: post this comment on PR #%s?"):format(number), kind = "dev.confirm" }
      require("dev.permission").select({ "post", "cancel" }, question, function(choice)
        if choice ~= "post" then
          return sent("not posted")
        end
        local with = vim.tbl_extend("force", params, { body = body, confirm = true })
        conn.request(root, "dev/pr/say", with, function(err)
          if err then
            local message = err.message or vim.inspect(err)
            if message:find("unknown method", 1, true) then
              message = "this daemon cannot comment on a PR: update it and :DevRestart"
            end
            return sent(message)
          end
          sent()
          util.notify(("commented on PR #%s"):format(number))
          if done then
            done()
          end
        end, true)
      end)
    end,
  })
end

--- Brings the tree the PR of `node` is checked out in to the head GitHub has, as after a push
--- or a rebase there. Commits of the tree that the PR has not are only left behind once
--- confirmed, and kept under a ref.
function M.sync(node, force)
  local number = node.link.pr
  local function commits(n)
    return ("%d commit%s"):format(n, n == 1 and "" or "s")
  end
  ask(node, "dev/pr/sync", { force = force or nil }, function(res)
    local state = val(res.state)
    if state == "diverged" then
      local question = ("dev: %s of this tree %s not in PR #%d as GitHub has it. Take GitHub's and leave %s behind?"):format(
        commits(res.mine),
        res.mine == 1 and "is" or "are",
        number,
        res.mine == 1 and "it" or "them"
      )
      return util.confirm(question, "take GitHub's", function()
        M.sync(node, true)
      end)
    end
    local said = ({
      current = "is at the head GitHub has",
      ahead = ("has %s GitHub has not: nothing to take"):format(commits(val(res.commits) or 0)),
      forwarded = ("took %s"):format(commits(val(res.commits) or 0)),
      reset = ("follows its head on GitHub, rewritten there; what this tree had is kept at %s"):format(
        val(res.backup) or "?"
      ),
    })[state] or tostring(state)
    util.notify(("PR #%d %s"):format(number, said))
    if state == "forwarded" or state == "reset" then
      vim.cmd("checktime")
      require("dev.pr.checks").fetch(node)
      -- The review is of what the PR is now: its files that changed are to view again.
      if node.root then
        require("dev.review").context_changed(node.root)
      end
    end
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
