--- The checks of a PR (its CI): counted and listed in the review tree, a job of GitHub
--- Actions shown in a buffer that follows it: its steps while it runs, its log once done.
--- GitHub serves no log of a job that runs.
local api = vim.api
local conn = require("dev.client")

local val = conn.val

local M = {}

--- How often the checks of a PR are asked again while some run, and a job that runs, in ms;
--- and how often the checks when none runs: a push starts them again.
M.EVERY, M.FOLLOW, M.IDLE = 15000, 5000, 60000

--- How long after a merge in a stack its commits are looked at, in ms: GitHub rebases the
--- branches left in it a moment after the merge.
M.RESIGN_AFTER = 8000

M.MARKS = {
  failed = { "✗", "DevCheckFailed" },
  cancelled = { "⊘", "DevCheckCancelled" },
  running = { "◌", "DevCheckRunning" },
  passed = { "✓", "DevCheckPassed" },
  skipped = { "–", "DevTreeGone" },
}

--- The mark of the workflows that wait for an approval to run.
M.AWAITING = "◷"

--- What is known of the checks of each PR, by the key of its node: `{ checks, counts, draft,
--- review, loading, at }`.
local known = {}

local function notify(msg, level)
  vim.notify("dev: " .. msg, level or vim.log.levels.INFO)
end

--- Where a request about the PR of `node` goes, and what names the PR.
local function target(node)
  local root = node.root or node.tree.path
  return root, { root = root, number = node.link and node.link.pr, repo = node.repo }
end

--- The checks of the PR of `node` as last fetched; nil before.
function M.of(node)
  local s = known[node.key]
  return s and s.checks and s or nil
end

--- Asks the checks of the PR of `node` again, then redraws the tree.
function M.fetch(node)
  if not (node.link and node.link.pr) then
    return
  end
  local s = known[node.key] or {}
  known[node.key] = s
  -- Asked while an answer is on its way, which may be older than the question: asked after it.
  if s.loading then
    s.again = true
    return
  end
  s.loading = true
  local root, params = target(node)
  conn.request(root, "dev/pr/checks", params, function(err, res)
    s.loading, s.at = false, vim.uv.now()
    if s.again then
      s.again = nil
      vim.schedule(function()
        M.fetch(node)
      end)
    end
    if err or not res then
      s.error = err and err.message or "no answer"
      return
    end
    s.error, s.checks = nil, val(res.checks) or {}
    s.draft, s.review, s.merge = val(res.draft), val(res.review), val(res.merge)
    s.awaiting = val(res.awaiting) or {}
    s.stack = val(res.stack)
    s.behind = val(res.behind)
    s.counts = { failed = 0, cancelled = 0, running = 0, passed = 0, skipped = 0 }
    for _, c in ipairs(s.checks) do
      s.counts[c.state] = (s.counts[c.state] or 0) + 1
    end
    -- What GitHub says now, the workspace's list lagging behind it.
    if s.draft ~= nil then
      node.link.draft = s.draft
    end
    local tree = require("dev.tree")
    tree.refresh()
    vim.cmd.redrawstatus()
    -- Asked again as long as the tree shows them, sooner while some run.
    vim.defer_fn(function()
      if tree.is_open() then
        tree.refresh()
      end
    end, s.counts.running > 0 and M.EVERY or M.IDLE)
  end, true)
end

--- The checks of the PR of `node` for the tree, fetched when they are not known yet, and
--- again when they were last asked a while ago, a shorter one while some run.
function M.want(node)
  local s = known[node.key]
  local every = s and s.counts and s.counts.running > 0 and M.EVERY or M.IDLE
  local stale = s and s.at and vim.uv.now() - s.at >= every
  if not s or (stale and not s.loading) then
    M.fetch(node)
  end
  return M.of(node)
end

--- The counts of `s` for the line of a PR: ` ✗ 2 ◌ 3`, ` ✓ 12` when all passed; with the
--- highlight of each part as `{ text, group }`.
function M.summary(s)
  local parts = {}
  if not (s and s.counts) then
    return parts
  end
  -- Its place in its stack, whose line it stands under.
  if s.stack then
    parts[1] = { (" ⧉ %d/%d"):format(s.stack.position, s.stack.size), "DevTreeGone" }
  end
  -- Its tree is not at the head GitHub has: P takes it.
  if s.behind then
    local kind, n = val(s.behind.kind), tonumber(val(s.behind.commits))
    local text = kind == "rewritten" and " ↓ rewritten" or n and (" ↓%d"):format(n) or " ↓"
    parts[#parts + 1] = { text, "DevCheckRunning" }
  end
  local marked = #parts
  for _, state in ipairs({ "failed", "cancelled", "running" }) do
    if s.counts[state] > 0 then
      parts[#parts + 1] = { (" %s %d"):format(M.MARKS[state][1], s.counts[state]), M.MARKS[state][2] }
    end
  end
  if #(s.awaiting or {}) > 0 then
    parts[#parts + 1] = { (" %s %d"):format(M.AWAITING, #s.awaiting), "DevCheckRunning" }
  end
  if #parts == marked and s.counts.passed > 0 then
    parts[#parts + 1] = { (" %s %d"):format(M.MARKS.passed[1], s.counts.passed), M.MARKS.passed[2] }
  end
  local over = s.merge and (val(s.merge.why) == "merged" or val(s.merge.why) == "closed")
  -- What its reviewers decided, while it is open.
  if not over and s.review == "APPROVED" then
    parts[#parts + 1] = { " approved", "DevCheckPassed" }
  elseif not over and s.review == "CHANGES_REQUESTED" then
    parts[#parts + 1] = { " changes requested", "DevCheckFailed" }
  end
  -- As GitHub's merge button once it is lit: said only when it would merge.
  if s.merge and not over and val(s.merge.ready) then
    parts[#parts + 1] = { " ◆ merge", "DevCheckPassed" }
  end
  return parts
end

--- Where the PR of `s` is in a stack of GitHub's, which merges it with the PRs under it:
--- `stack #38, 2 of 5`; nil for a PR of no stack.
local function stacked(s)
  local k = s and s.stack
  return k and ("stack #%d, %d of %d"):format(k.number, k.position, k.size) or nil
end

--- Whether merging the PR of `s` merges others: those under it in its stack.
local function takes_others(s)
  return s and s.stack and s.stack.position > 1
end

--- What stands between the PR and its merge, in a line: `ready to merge`, `not ready: a review
--- is required`; nil before it is known.
function M.merge_line(s)
  local m = s and s.merge
  if not m then
    return nil
  end
  local why = val(m.why) or ""
  if why == "merged" or why == "closed" then
    return why, "DevTreeGone"
  end
  if val(m.ready) then
    return "◆ ready to merge" .. (why ~= "" and " · " .. why or ""), "DevCheckPassed"
  end
  return "◇ not ready to merge: " .. why, "DevTreeGone"
end

--- What is asked before the PR `number` of `s` is merged, which says what else merges with it:
--- the PRs under it in its stack, named when `under` lists those still open (`{ number, draft }`
--- each; none when all were merged).
function M.merge_question(number, s, under)
  local ready, why = val(s.merge.ready), val(s.merge.why) or ""
  local others = takes_others(s) and not (under and #under == 0)
  local named = ""
  if others and under then
    named = (" (%s)"):format(table.concat(
      vim.tbl_map(function(pr)
        return ("#%d%s"):format(pr.number, val(pr.draft) and " draft" or "")
      end, under),
      ", "
    ))
  end
  local with = others
      and ("the %sunder it in %s%s"):format(
        under and (#under == 1 and "open PR " or #under .. " open PRs ") or "PRs ",
        stacked(s),
        named
      )
    or nil
  if ready then
    local what = with and ("PR #%d and %s"):format(number, with) or ("PR #%d"):format(number)
    return ("dev: merge %s?%s"):format(what, why ~= "" and " (" .. why .. ")" or "")
  end
  return ("dev: PR #%d is not ready: %s. Merge %s anyway, as an admin?"):format(
    number,
    why,
    with and "it and " .. with or "it"
  )
end

--- Calls `cb` with the PRs still open under the PR of `node` in its stack, from the bottom; nil
--- when GitHub did not say.
local function open_under(node, cb)
  local root, params = target(node)
  conn.request(root, "dev/pr/stack", params, function(err, res)
    local prs = not err and res and val(res.prs)
    if not prs then
      return cb(nil)
    end
    local under = {}
    for _, pr in ipairs(prs) do
      if pr.number == node.link.pr then
        return cb(under)
      end
      if pr.state == "open" then
        under[#under + 1] = pr
      end
    end
    cb(nil)
  end, true)
end

--- The PR to add next to a workspace that holds those of the set `here`, from the stack `prs`
--- (from its bottom): the first open one above `number` that is not there, else the first open
--- one under it.
function M.next_of(prs, number, here)
  local at
  for i, pr in ipairs(prs) do
    if pr.number == number then
      at = i
    end
  end
  local function missing(from, to)
    for i = from, to do
      if prs[i].state == "open" and not here[prs[i].number] then
        return prs[i]
      end
    end
  end
  return at and (missing(at + 1, #prs) or missing(1, at - 1))
end

--- Adds to the workspace of `node` the next PR of the stack of GitHub's its PR is in.
function M.add_next(node)
  local util = require("dev.pr.util")
  local w = require("dev.workspace").get(node.home)
  if not (w and require("dev.workspace").named(w)) then
    return util.notify("the next PR of a stack is added to a workspace: this tree is in none")
  end
  local root, params = target(node)
  conn.request(root, "dev/pr/stack", params, function(err, res)
    local prs = not err and res and val(res.prs)
    if not prs then
      return util.notify(
        ("PR #%d is in no stack on GitHub%s"):format(node.link.pr, err and ": " .. (err.message or "") or "")
      )
    end
    local here = {}
    for _, n in ipairs(require("dev.review").nodes(node.home)) do
      if n.link and n.link.pr and n.repo == node.repo then
        here[n.link.pr] = true
      end
    end
    local pr = M.next_of(prs, node.link.pr, here)
    if not pr then
      return util.notify(("every open PR of the stack of #%d is in %s"):format(node.link.pr, w.name))
    end
    require("dev.pr.context").open({ ref = ("%s#%d"):format(node.repo, pr.number), workspace = w.name })
  end, true)
end

--- The numbers of the PRs still open among those the tree `t` holds.
function M.open_in(t)
  local open = {}
  for _, l in ipairs(t.stack or {}) do
    if l.pr and l.state == "OPEN" then
      open[#open + 1] = l.pr
    end
  end
  return open
end

--- Whether the tree the PR of `node` is checked out in is one to delete once the PR is merged:
--- not the workspace's home, a session's worktree, a folder dev did not make, or a tree that
--- holds another PR still open, which would leave the workspace with it. The PR of `node` is
--- merged whatever the tree says of it: after a merge the daemon may not have seen it yet.
local function removable(node)
  local t = node.tree
  local others = vim.tbl_filter(function(pr)
    return pr ~= node.link.pr
  end, M.open_in(t))
  return node.root == t.path and t.path ~= node.home and not t.linked and type(t.session) ~= "table" and #others == 0
end

--- The worktrees the user chose to keep, by path: not asked about again in this editor.
local kept = {}

--- Asks whether to delete the worktrees of `nodes`, whose PRs are merged, and deletes them on a
--- yes. The branch on GitHub is its repository's to delete. What a tree still holds (changes
--- not committed, an agent at work) keeps it, and is said.
local function offer(nodes)
  if #nodes == 0 then
    return
  end
  local util = require("dev.pr.util")
  local one = #nodes == 1
  local yes = one and "delete worktree" or "delete worktrees"
  -- Closed without a merge, what it had is on GitHub still, as its branch.
  local closed = vim.iter(nodes):any(function(n)
    return n.link.state == "CLOSED"
  end)
  local merged = vim.iter(nodes):any(function(n)
    return n.link.state ~= "CLOSED"
  end)
  local over = closed and merged and "merged or closed" or closed and "closed" or "merged"
  local question = one
      and ("dev: PR #%d is %s. Delete its worktree %s?"):format(nodes[1].link.pr, over, util.tilde(nodes[1].tree.path))
    or ("dev: PRs %s are %s. Delete their worktrees (%s)?"):format(
      table.concat(
        vim.tbl_map(function(n)
          return "#" .. n.link.pr
        end, nodes),
        ", "
      ),
      over,
      table.concat(
        vim.tbl_map(function(n)
          return vim.fs.basename(n.tree.path)
        end, nodes),
        ", "
      )
    )
  require("dev.permission").select({ yes, "keep" }, { prompt = question, kind = "dev.tree.delete" }, function(choice)
    if choice ~= yes then
      for _, n in ipairs(nodes) do
        kept[n.tree.path] = true
      end
      return
    end
    local context = require("dev.pr.context")
    local gone, left = {}, #nodes
    for _, n in ipairs(nodes) do
      local path = n.tree.path
      context.request("dev/workspace/removeTree", { path = path }, function(err)
        if err then
          notify(err.message or vim.inspect(err), vim.log.levels.WARN)
        else
          gone[#gone + 1] = util.tilde(path)
          context.settle({ path })
          -- The editor does not stay in a directory that is gone.
          local here = context.here()
          if here == path or conn.under(path, here) then
            context.switch(n.home, here)
          end
        end
        left = left - 1
        if left == 0 and #gone > 0 then
          notify(("deleted the worktree%s %s"):format(#gone == 1 and "" or "s", table.concat(gone, ", ")))
          require("dev.workspace").load()
        end
      end, true)
    end
  end)
end

--- The PR of `node` was merged: offers to delete the worktree it is checked out in.
function M.offer_removal(node)
  offer(removable(node) and { node } or {})
end

--- Offers to delete the worktrees of the workspace at `home` whose PR is merged or closed, `also` that of
--- the PR of the node `also`, merged a moment ago; but those the user chose to keep.
function M.offer_cleanup(home, also)
  local nodes, seen = {}, {}
  local function take(node)
    local path = node.tree.path
    if removable(node) and not seen[path] and not kept[path] then
      seen[path] = true
      nodes[#nodes + 1] = node
    end
  end
  if also then
    take(also)
  end
  for _, node in ipairs(require("dev.review").nodes(home)) do
    if node.source == "pr" and node.link.pr and (node.link.state == "MERGED" or node.link.state == "CLOSED") then
      take(node)
    end
  end
  offer(nodes)
end

--- Merges the PR of `node` once confirmed, the way its repository allows (squashed where it
--- may be). Not ready, it says why and offers the merge an admin can still make.
function M.merge(node)
  if not (node.link and node.link.pr) then
    return
  end
  local number = node.link.pr
  local s = M.of(node)
  if not (s and s.merge) then
    M.fetch(node)
    return notify(("asking GitHub whether PR #%d can merge: try again in a moment"):format(number))
  end
  local ready, why = val(s.merge.ready), val(s.merge.why) or ""
  if not ready and (why == "merged" or why == "closed" or why == "a draft") then
    return notify(
      ("PR #%d is %s: %s"):format(number, why, why == "a draft" and "mark it ready first (r)" or "nothing to merge")
    )
  end
  -- What an admin's merge would not get past either.
  if not ready and val(s.merge.admin) == false then
    return notify(("PR #%d cannot merge from here: %s"):format(number, why), vim.log.levels.WARN)
  end
  local function ask(under)
    require("dev.pr.util").confirm(M.merge_question(number, s, under), ready and "merge" or "merge as admin", function()
      M.merge_now(node, ready)
    end)
  end
  if takes_others(s) then
    open_under(node, ask)
  else
    ask()
  end
end

--- Signs again, once confirmed, the commits of the stack of the PR of `node` that GitHub
--- rewrote when it rebased the stack after a merge, and pushes them over GitHub's; the trees on
--- those branches follow. `quiet` says nothing when there is nothing to sign.
function M.resign(node, quiet)
  if not (node.link and node.link.pr) then
    return
  end
  local root, params = target(node)
  local function failed(err)
    local message = err.message or vim.inspect(err)
    if message:find("unknown method", 1, true) then
      message = "this daemon cannot sign a stack again: update it and :DevRestart"
    elseif quiet and message:find("in no stack", 1, true) then
      return
    end
    notify(message, vim.log.levels.WARN)
  end
  conn.request(root, "dev/pr/resign", params, function(err, res)
    if err or not res then
      return failed(err or { message = "no answer" })
    end
    local state = val(res.state)
    if state ~= "plan" then
      if not quiet then
        notify(
          state == "off" and "your git configuration signs no commit: nothing to sign again"
            or "the commits of the stack are yours and signed: nothing to sign again"
        )
      end
      return
    end
    local names = vim.tbl_map(function(b)
      return b.branch
    end, val(res.branches) or {})
    local question = ("dev: GitHub rewrote %d commit%s of the stack (%s). Sign %s again and push over GitHub's?"):format(
      res.commits,
      res.commits == 1 and "" or "s",
      table.concat(names, ", "),
      res.commits == 1 and "it" or "them"
    )
    require("dev.pr.util").confirm(question, "sign and push", function()
      params.confirm = true
      conn.request(root, "dev/pr/resign", params, function(err2, done)
        if err2 or not done then
          return failed(err2 or { message = "no answer" })
        end
        local branches = #(val(done.branches) or {})
        local lines = {
          ("signed %d commit%s again on %d branch%s"):format(
            val(done.commits) or 0,
            done.commits == 1 and "" or "s",
            branches,
            branches == 1 and "" or "es"
          ),
        }
        for _, t in ipairs(val(done.trees) or {}) do
          local said = val(t.error) or (val(t.state) == "diverged" and "has commits of its own: pull it (P)")
          if said then
            lines[#lines + 1] = ("%s: %s"):format(require("dev.pr.util").tilde(t.path), said)
          end
        end
        notify(table.concat(lines, "\n"))
        M.fetch(node)
      end, true)
    end)
  end, true)
end

--- Merges the PR of `node`, which was confirmed; as an admin unless it is `ready`.
function M.merge_now(node, ready)
  local number = node.link.pr
  local root, params = target(node)
  params.confirm, params.admin = true, not ready or nil
  conn.request(root, "dev/pr/merge", params, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon cannot merge a PR: update it and :DevRestart"
      end
      return notify(message, vim.log.levels.ERROR)
    end
    local status = val(res.status)
    if val(res.merged) then
      notify(("PR #%d merged (%s)"):format(number, val(res.method) or "merge"))
      -- With the PRs of its stack merged with it, known once the workspace is read again.
      require("dev.workspace").load(function()
        M.offer_cleanup(node.home, node)
      end)
      local s = M.of(node)
      if s and s.stack then
        vim.defer_fn(function()
          M.resign(node, true)
        end, M.RESIGN_AFTER)
      end
    elseif status == "queued" then
      notify(("PR #%d is in the merge queue"):format(number))
    else
      notify(("PR #%d: GitHub is still merging it, the tree will tell"):format(number))
    end
    M.fetch(node)
  end, true)
end

--- Runs again the jobs of the PR of `node` that failed or were cancelled.
function M.rerun(node)
  if not (node.link and node.link.pr) then
    return
  end
  local root, params = target(node)
  conn.request(root, "dev/pr/rerun", params, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon cannot run jobs again: update it and :DevRestart"
      end
      return notify(message, vim.log.levels.WARN)
    end
    local runs = val(res.runs) or 0
    notify(("PR #%d: the failed jobs of %d run%s run again"):format(node.link.pr, runs, runs == 1 and "" or "s"))
    M.fetch(node)
  end, true)
end

--- Lets the workflows of the PR of `node` that wait for an approval run, once confirmed: they
--- run a contributor's code in the repository's CI.
function M.approve_runs(node)
  local s = M.want(node)
  local names = s and s.awaiting or {}
  if #names == 0 then
    return notify(("PR #%d has no workflow awaiting approval"):format(node.link.pr))
  end
  local question = ("dev: let %d workflow%s of PR #%d run (%s)?"):format(
    #names,
    #names == 1 and "" or "s",
    node.link.pr,
    table.concat(names, ", ")
  )
  require("dev.pr.util").confirm(question, "approve and run", function()
    local root, params = target(node)
    params.confirm = true
    conn.request(root, "dev/pr/approveRuns", params, function(err, res)
      if err then
        local message = err.message or vim.inspect(err)
        if message:find("unknown method", 1, true) then
          message = "this daemon cannot approve workflows: update it and :DevRestart"
        end
        return notify(message, vim.log.levels.WARN)
      end
      local runs = val(res.runs) or 0
      notify(("PR #%d: %d workflow%s approved to run"):format(node.link.pr, runs, runs == 1 and "" or "s"))
      M.fetch(node)
    end, true)
  end)
end

--- The checks of the PR of the context at `root` for the status line: ` · ✗ 1 ◌ 2`, `""` when
--- it has none or they are not known yet; asked for when they are not.
function M.brief(root)
  local c = require("dev.pr.context").github(root)
  if not (c and c.number and c.repo) then
    return ""
  end
  local key = ("pr\0%s#%d"):format(c.repo:lower(), c.number)
  local s = M.want({ key = key, root = root, repo = c.repo, link = { pr = c.number }, tree = { path = root } })
  local text = table.concat(vim.tbl_map(function(part)
    return part[1]
  end, M.summary(s)))
  return text ~= "" and " ·" .. text or ""
end

--- The node `M.want` takes for the PR of the context at `root`; nil when it has none.
local function node_of(root)
  local c = require("dev.pr.context").github(root)
  if not (c and c.number and c.repo) then
    return nil
  end
  local key = ("pr\0%s#%d"):format(c.repo:lower(), c.number)
  return { key = key, root = root, repo = c.repo, link = { pr = c.number }, tree = { path = root } }
end

--- Asks again the checks of the PR checked out at `root`: its head moved, or the tree did.
function M.again(root)
  local node = node_of(root)
  if node then
    M.fetch(node)
  end
end

--- Says, once for each head GitHub has, that the tree at `root` is not at its PR's: what is
--- reviewed there is no longer what the PR is.
function M.hint_stale(root)
  local node = node_of(root)
  local s = node and M.of(node)
  local b = s and s.behind
  if not b or s.hinted == val(b.head) then
    return
  end
  s.hinted = val(b.head)
  local kind, n = val(b.kind), tonumber(val(b.commits))
  local what = kind == "rewritten" and "rewritten on GitHub"
    or n and ("%d new commit%s on GitHub"):format(n, n == 1 and "" or "s")
    or "moved on GitHub"
  notify(("PR #%d: %s, this tree is behind · P takes it"):format(node.link.pr, what), vim.log.levels.WARN)
end

local views = {}

--- The lines of a job as the daemon told it, and their highlights `{ row, group }`.
local function render(job)
  local lines, hls = {}, {}
  local state = not val(job.done) and "running" or val(job.failed) and "failed" or "passed"
  lines[1] = ("%s %s · %s"):format(M.MARKS[state][1], val(job.name) or "job", state)
  hls[1] = { 0, M.MARKS[state][2] }
  lines[2] = val(job.url) or ""
  lines[3] = ""
  for _, step in ipairs(val(job.steps) or {}) do
    local mark = M.MARKS[step.state] or M.MARKS.skipped
    lines[#lines + 1] = ("  %s %s"):format(mark[1], step.name)
    hls[#hls + 1] = { #lines - 1, mark[2] }
  end
  local log = val(job.log)
  if log then
    lines[#lines + 1] = ""
    local title = val(log.failed_only) and "log of the failed steps" or "log"
    lines[#lines + 1] = ("── %s%s"):format(title, val(log.cut) and ", its end" or "")
    hls[#hls + 1] = { #lines - 1, "DevTreeTitle" }
    local step
    for _, l in ipairs(val(log.lines) or {}) do
      local name, rest = l:match("^([^\t]*)\t(.*)$")
      if name and name ~= step then
        step = name
        lines[#lines + 1] = ""
        lines[#lines + 1] = "▸ " .. name
        hls[#hls + 1] = { #lines - 1, "DevTreeDir" }
      end
      -- Without its timestamp: the order says enough.
      rest = (rest or l):gsub("^\239\187\191", ""):gsub("^%d%d%d%d%-%d%d%-%d%dT[%d:.]+Z ?", "")
      -- As a terminal would show it: without its colours, GitHub's markers as marks.
      -- Some tools' codes reach the log spelled out, `^[[0m`.
      rest = rest:gsub("\27%[[%d;?]*%a", ""):gsub("%^%[%[[%d;?]*%a", ""):gsub("[\r\n]", " ")
      local marker, text = rest:match("^##%[(%a+)%](.*)$")
      if marker == "endgroup" then
        rest = nil
      elseif marker == "group" then
        rest = "  ▾ " .. text
      elseif marker == "error" or marker == "warning" then
        rest = (marker == "error" and "✗ " or "! ") .. text
        hls[#hls + 1] = { #lines, marker == "error" and "DevCheckFailed" or "DevCheckRunning" }
      elseif marker then
        rest = text
      end
      if rest then
        lines[#lines + 1] = rest
      end
    end
  elseif not val(job.done) then
    lines[#lines + 1] = ""
    lines[#lines + 1] = "running: GitHub gives its log once it is done · followed here"
    hls[#hls + 1] = { #lines - 1, "DevTreeTitle" }
  end
  return lines, hls
end

local ns = api.nvim_create_namespace("dev.pr.checks")

--- Shows the job `job` of the PR of `node` in a buffer, followed until it is done.
function M.open(node, check)
  if not val(check.job) then
    if val(check.url) and check.url ~= "" then
      return vim.ui.open(check.url)
    end
    return notify("this check has no log nor link")
  end
  local root, params = target(node)
  local name = ("dev://checks/%s/%s"):format(node.repo or "", check.job)
  local v = views[name]
  if not (v and api.nvim_buf_is_valid(v.buf)) then
    local buf = api.nvim_create_buf(false, true)
    require("dev.activity").free_name(name, buf)
    api.nvim_buf_set_name(buf, name)
    vim.bo[buf].bufhidden, vim.bo[buf].modifiable, vim.bo[buf].filetype = "wipe", false, "dev-checks"
    v = { buf = buf }
    views[name] = v
    vim.keymap.set("n", "q", "<cmd>bwipeout<cr>", { buf = buf, nowait = true, desc = "dev: close the job" })
    vim.keymap.set("n", "gx", function()
      if v.url then
        vim.ui.open(v.url)
      end
    end, { buf = buf, desc = "dev: open the job on GitHub" })
    api.nvim_create_autocmd("BufWipeout", {
      buf = buf,
      callback = function()
        views[name] = nil
      end,
    })
  end
  local panel = require("dev.panel")
  local win = panel.editor_win(vim.fn.win_getid(vim.fn.winnr("#"))) or panel.new_editor_win()
  api.nvim_set_current_win(win)
  api.nvim_win_set_buf(win, v.buf)
  local function load()
    if views[name] ~= v then
      return
    end
    conn.request(root, "dev/pr/checkLog", { root = root, job = check.job, repo = params.repo }, function(err, job)
      if views[name] ~= v or not api.nvim_buf_is_valid(v.buf) then
        return
      end
      if err or not job then
        return notify(("the job was not read: %s"):format(err and err.message or "no answer"), vim.log.levels.WARN)
      end
      v.url = val(job.url)
      local lines, hls = render(job)
      -- At its end, it stays there as the job goes on.
      local follow = {}
      for _, w in ipairs(vim.fn.win_findbuf(v.buf)) do
        follow[w] = api.nvim_win_get_cursor(w)[1] >= api.nvim_buf_line_count(v.buf)
      end
      vim.bo[v.buf].modifiable = true
      api.nvim_buf_set_lines(v.buf, 0, -1, false, lines)
      vim.bo[v.buf].modifiable = false
      api.nvim_buf_clear_namespace(v.buf, ns, 0, -1)
      for _, h in ipairs(hls) do
        api.nvim_buf_set_extmark(v.buf, ns, h[1], 0, { end_col = #lines[h[1] + 1], hl_group = h[2] })
      end
      for w, at_end in pairs(follow) do
        if at_end or val(job.done) and not v.shown then
          api.nvim_win_set_cursor(w, { #lines, 0 })
        end
      end
      v.shown = true
      if not val(job.done) then
        vim.defer_fn(load, M.FOLLOW)
      else
        M.fetch(node)
      end
    end, true)
  end
  load()
end

function M.highlights()
  local links = {
    DevCheckFailed = "DiagnosticError",
    DevCheckCancelled = "DiagnosticInfo",
    DevCheckRunning = "DiagnosticWarn",
    DevCheckPassed = "DiagnosticOk",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

return M
