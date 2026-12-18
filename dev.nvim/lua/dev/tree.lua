local api = vim.api

--- The review tree, on the left of the editor windows: every review of the current workspace
--- (per tree its agent's changes, and the GitHub diff of each PR of its stack), each opening on
--- its files as a directory tree, those done checked; the review in use marked, with the file
--- its walk is at. It never takes the panel's width: the panel keeps the whole width under it.
--- It shows by itself with the panel while the workspace has something to review or a PR,
--- without the cursor, unless the user closed it in this editor session.
local M = {}

M.WIDTH = 32
--- Before the name of a session on the line of the tree its agent works in.
M.WORKS = "✎"
--- The least time between two reloads asked with the key, in ms.
M.RELOAD = 2000

--- How long after it asked GitHub again as the editor got the focus it does so anew, in ms.
M.FOCUS = 10000
local focused
--- The most it widens to, for its longest line to show whole.
M.MAX_WIDTH = 56

local ns = api.nvim_create_namespace("dev.tree")

--- The tree: `{ buf?, win?, lines?, rows?, home?, collapsed, open, n? }`. `rows` holds what each
--- line is (`{ node }`, `{ node, dir = path }` or `{ node, slot }`), `collapsed` the directories
--- closed by the user (by node key and path), `open` whether each node is open (by key; nil
--- for its default), `asked` the nodes whose files it asked for, `n` the file the walk was at
--- when last drawn.
local view = { collapsed = {}, open = {}, asked = {} }

--- The user closed the tree: it does not open by itself until a toggle opens it.
local dismissed = false

function M.highlights()
  local links = {
    DevTreeTitle = "Comment",
    DevTreeReview = "Title",
    DevTreeActive = "Special",
    DevTreeDir = "Directory",
    DevTreeTodo = "DiagnosticWarn",
    DevTreeDone = "DiagnosticOk",
    DevTreeGone = "Comment",
    DevTreeNumber = "Comment",
    DevTreeCurrent = "Title",
    DevTreeDraft = "Comment",
    DevTreeBase = "DiagnosticWarn",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
  require("dev.pr.checks").highlights()
end

--- The windows of the current tab showing the tree.
local function windows()
  return vim.tbl_filter(function(w)
    return vim.w[w].dev_tree == true
  end, api.nvim_tabpage_list_wins(0))
end

local function is_open()
  if
    view.win
    and api.nvim_win_is_valid(view.win)
    and api.nvim_win_get_tabpage(view.win) == api.nvim_get_current_tabpage()
  then
    return true
  end
  -- One opened while `view.win` named another (a nested open), or before a tab switch.
  view.win = windows()[1]
  return view.win ~= nil
end
M.is_open = is_open

--- The workspace the tree shows: the panel's, else the current buffer's.
local function home()
  return require("dev.panel").root() or require("dev.client").root()
end

--- The directory tree of `slots`: `{ dirs = { [name] = node }, files = { { name, slot } } }`.
local function build(slots, by_path)
  local top = { dirs = {}, files = {} }
  for _, slot in ipairs(slots) do
    if by_path[slot.path] == slot then
      local parts = vim.split(slot.path, "/", { plain = true })
      local node = top
      for i = 1, #parts - 1 do
        local d = node.dirs[parts[i]]
        if not d then
          d = { dirs = {}, files = {} }
          node.dirs[parts[i]] = d
        end
        node = d
      end
      node.files[#node.files + 1] = { name = parts[#parts], slot = slot }
    end
  end
  return top
end

local function sorted_keys(t)
  local keys = vim.tbl_keys(t)
  table.sort(keys)
  return keys
end

local STATES = {
  approved = { "✓", "DevTreeDone" },
  viewed = { "✓", "DevTreeDone" },
  gone = { "–", "DevTreeGone" },
}
local TODO = { "○", "DevTreeTodo" }

local function plural(n, word)
  return ("%d %s%s"):format(n, word, n == 1 and "" or "s")
end

--- The line of `node`: `safetensors · 4 files left`, `worktree-412 · 1 file left`, `#412 · 3 of 9
--- viewed`; and whether
--- nothing is left in it.
local function node_text(node)
  local review = require("dev.review")
  local left, total = review.node_counts(node)
  local name
  if node.source == "changes" then
    -- A session's worktree goes by the session.
    local session = node.tree.session
    name = type(session) == "table" and session.name or require("dev.workspace").tree_name(node.tree.path)
    -- The checkout dev made of a PR, `pr-1033`, is told from the PR's own line.
    name = name:gsub("^pr%-(%d+)$", "worktree-%1")
    if left == 0 then
      return name .. " · nothing to review", true
    end
    return left and ("%s · %s left"):format(name, plural(left, "file")) or name, false
  end
  name = require("dev.workspace").link_label(node.link)
  -- Under its session's name, as its agent changes' line is.
  local session = node.tree.session
  if type(session) == "table" and session.name then
    name = ("%s ⎇ %s"):format(session.name, name)
  end
  if total then
    return ("%s · %d of %d viewed"):format(name, total - left, total), left == 0
  end
  if left then
    return ("%s · %s left"):format(name, plural(left, "file")), left == 0
  end
  return node.root and name or name .. " · not checked out", false
end

--- What the threads of a PR leave to do, for the line of the PR or of one of its files:
--- ` ● 2` unresolved threads, ` ●+ 1` comments of the user's not submitted; `""` when none.
local function thread_marks(c)
  if not c then
    return "", ""
  end
  return c.open > 0 and (" ● %d"):format(c.open) or "", c.pending > 0 and (" ●+ %d"):format(c.pending) or ""
end

--- `nodes` with the trees of one stack of GitHub's together, from the bottom of the stack,
--- where the first of them stood; by the node each stack's line goes before, that stack as
--- `{ number, size, here }`, `here` being how many of its PRs the workspace has; and the nodes
--- that are of a stack, as a set. A tree is of
--- the stack its PR was last seen in, which `of(node)` tells as its checks: known once those
--- were asked for.
local function by_stack(nodes, of)
  of = of or require("dev.pr.checks").of
  local groups, last = {}, nil
  for _, node in ipairs(nodes) do
    if not last or last.path ~= node.tree.path then
      last = { path = node.tree.path, nodes = {}, prs = 0 }
      groups[#groups + 1] = last
    end
    last.nodes[#last.nodes + 1] = node
    local s = node.source == "pr" and node.link.pr and of(node)
    local k = s and s.stack
    if k then
      last.prs = last.prs + 1
      if not last.stack or k.position < last.position then
        last.stack, last.position, last.size = k.number, k.position, k.size
      end
    end
  end
  local out, heads, placed, inside = {}, {}, {}, {}
  for _, group in ipairs(groups) do
    local of = { group }
    if group.stack and not placed[group.stack] then
      placed[group.stack] = true
      of = vim.tbl_filter(function(g)
        return g.stack == group.stack
      end, groups)
      table.sort(of, function(a, b)
        return a.position < b.position
      end)
      local here = 0
      for _, g in ipairs(of) do
        here = here + g.prs
      end
      heads[of[1].nodes[1]] = { number = group.stack, size = group.size, here = here }
    elseif group.stack then
      of = {}
    end
    for _, g in ipairs(of) do
      vim.list_extend(out, g.nodes)
      for _, node in ipairs(g.stack and g.nodes or {}) do
        inside[node] = true
      end
    end
  end
  return out, heads, inside
end
M.by_stack = by_stack

--- The lines of the tree, what each one is, and their highlights.
local function layout(h)
  local review = require("dev.review")
  local ws = require("dev.workspace")
  local nodes, stacks, stacked = by_stack(review.nodes(h))
  local keep = {}
  for _, node in ipairs(nodes) do
    if node.root and node.root ~= node.tree.path then
      keep[node.root] = true
    end
  end
  ws.release_checkouts(h, keep)
  local lines, rows, hls = {}, {}, {}
  -- What the lines of a stack's trees stand in from its line by.
  local pad = ""
  local function add(line, row, ...)
    lines[#lines + 1], rows[#lines + 1] = pad .. line, row
    for i = 1, select("#", ...) do
      local hl = select(i, ...)
      if hl then
        hls[#hls + 1] = { #lines - 1, #pad + hl[1], #pad + (hl[2] or #line), hl[3] }
      end
    end
  end
  -- The trees that are the checkout of a PR listed: the PR's line stands for them.
  local of_pr = {}
  for _, node in ipairs(nodes) do
    if node.source == "pr" and node.root == node.tree.path then
      of_pr[node.root] = true
    end
  end
  local based, manned, at_work = {}, {}, M.sessions_at(h)
  -- The reviews shown open with their files still to come.
  local awaited = {}
  view.sessions = at_work
  for _, node in ipairs(nodes) do
    local stack = stacks[node]
    pad = ""
    if stack then
      local l = (" ⧉ stack #%d · %d of %d here"):format(stack.number, stack.here, stack.size)
      add(l, { stack = stack.number }, { 1, nil, "DevTreeGone" })
    end
    pad = stacked[node] and "  " or ""
    local text, done = node_text(node)
    local active = review.is_active(node)
    -- Such a tree's own changes are listed when it has some to review.
    if node.source == "changes" and done and not active and of_pr[node.root] then
      goto continue
    end
    local open = view.open[node.key]
    if open == nil then
      open = active and not done
    end
    local arrow = open and "▾" or "▸"
    local mark = active and "● " or ""
    local line = (" %s %s%s"):format(arrow, mark, text)
    local at = 2 + #arrow
    local threads = node.source == "pr" and node.root and require("dev.pr.threads").counts(node.root) or nil
    local unresolved, pending = thread_marks(threads)
    local checks = require("dev.pr.checks")
    local ci = node.source == "pr" and node.link.pr and checks.want(node) or nil
    local draft = node.source == "pr" and node.link.draft
    local full = line .. unresolved .. pending
    local marks = {
      { 1, at - 1, "DevTreeDir" },
      active and { at, at + #mark - 1, "DevTreeActive" } or false,
      -- A draft is not up for review yet: dimmed, as a tree's changes are once none is left. A PR
      -- that is ready stays lit with all its files viewed: it waits for its reviewers and its merge.
      {
        at + #mark,
        #line,
        draft and "DevTreeDraft" or (done and node.source ~= "pr") and "DevTreeGone" or "DevTreeReview",
      },
      { #line, #line + #unresolved, "DevThread" },
      { #line + #unresolved, #full, "DevThreadPending" },
    }
    -- Said once per tree, on its first line.
    local base = not based[node.tree.path] and require("dev.workspace").base_moved(node.tree)
    based[node.tree.path] = true
    if base then
      base = " · " .. base .. " · B rebases"
      marks[#marks + 1] = { #full, #full + #base, "DevTreeBase" }
      full = full .. base
    end
    for _, part in ipairs(checks.summary(ci)) do
      marks[#marks + 1] = { #full, #full + #part[1], part[2] }
      full = full .. part[1]
    end
    -- The sessions whose agent last acted in the tree, lit while they work: once per tree too.
    for _, s in ipairs(not manned[node.tree.path] and at_work[node.tree.path] or {}) do
      local part = (" %s %s"):format(M.WORKS, s.name)
      marks[#marks + 1] = { #full, #full + #part, s.working and "DevTreeActive" or "DevTreeGone" }
      full = full .. part
    end
    manned[node.tree.path] = true
    add(
      full,
      { node = node },
      unpack(vim.tbl_filter(function(m)
        return m ~= false
      end, marks))
    )
    if open and ci then
      local ready, ready_hl = checks.merge_line(ci)
      if ready then
        add("   " .. ready, { node = node, merge = true }, { 3, nil, ready_hl })
      end
      if #(ci.awaiting or {}) > 0 then
        local n = #ci.awaiting
        local l = ("   %s %d workflow%s awaiting approval · A approves"):format(
          checks.AWAITING,
          n,
          n == 1 and "" or "s"
        )
        add(l, { node = node }, { 3, nil, "DevCheckRunning" })
      end
      local passed, others = {}, {}
      local function check_line(c)
        local m = checks.MARKS[c.state] or checks.MARKS.skipped
        local workflow = type(c.workflow) == "string" and c.workflow ~= "" and c.workflow .. " / " or ""
        local l = ("     %s %s%s"):format(m[1], workflow, c.name or "?")
        add(l, { node = node, check = c }, { 5, 5 + #m[1], m[2] })
      end
      for _, c in ipairs(ci.checks) do
        local to = (c.state == "passed" or c.state == "skipped") and passed or others
        to[#to + 1] = c
      end
      -- Two folds: what did not pass, open until closed, and the rest, closed until opened.
      if #others > 0 then
        local closed = view.collapsed[node.key .. "\0others"]
        local said = {}
        for _, state in ipairs({ "failed", "cancelled", "running" }) do
          if ci.counts[state] > 0 then
            said[#said + 1] = ("%d %s"):format(ci.counts[state], state)
          end
        end
        local l = ("   %s %s"):format(closed and "▸" or "▾", table.concat(said, ", "))
        add(l, { node = node, fold = "others" }, { 0, nil, "DevTreeReview" })
        if not closed then
          vim.iter(others):each(check_line)
        end
      end
      if #passed > 0 then
        local shown = view.collapsed[node.key .. "\0passed"]
        local l = ("   %s %d passed or skipped"):format(shown and "▾" or "▸", #passed)
        add(l, { node = node, fold = "passed" }, { 0, nil, "DevTreeGone" })
        if shown then
          vim.iter(passed):each(check_line)
        end
      end
    end
    local walk = open and review.node_walk(node)
    -- Its count changed since its files were fetched: they are asked for again.
    local r = open and review.of_node(node)
    if r and r.stale and not r.loading then
      vim.schedule(function()
        review.expand(node)
      end)
    end
    if walk then
      local key = node.key .. "\0"
      local width = #tostring(#walk.slots)
      local function walk_dir(d, prefix, depth)
        for _, name in ipairs(sorted_keys(d.dirs)) do
          local sub, label, path = d.dirs[name], name, prefix .. name
          while next(sub.files) == nil and vim.tbl_count(sub.dirs) == 1 do
            local only = next(sub.dirs)
            label, path, sub = label .. "/" .. only, path .. "/" .. only, sub.dirs[only]
          end
          local closed = view.collapsed[key .. path]
          local indent = ("  "):rep(depth)
          local l = ("%s %s %s/"):format(indent, closed and "▸" or "▾", label)
          add(l, { node = node, dir = path }, { #indent + 1, nil, "DevTreeDir" })
          if not closed then
            walk_dir(sub, path .. "/", depth + 1)
          end
        end
        table.sort(d.files, function(a, b)
          return a.name < b.name
        end)
        for _, f in ipairs(d.files) do
          local slot = f.slot
          local state = STATES[slot.done] or TODO
          local indent = ("  "):rep(depth)
          local number = ("%" .. width .. "d"):format(slot.n)
          local l = ("%s %s %s %s"):format(indent, state[1], number, f.name)
          local icon = #indent + 1
          local name_hl = slot.n == walk.n and "DevTreeCurrent" or slot.done and "DevTreeGone" or nil
          local on_file, mine = thread_marks(threads and threads.by_path[slot.path])
          add(
            l .. on_file .. mine,
            { node = node, slot = slot },
            { icon, icon + #state[1], state[2] },
            { icon + #state[1] + 1, icon + #state[1] + 1 + #number, "DevTreeNumber" },
            name_hl and { icon + #state[1] + 2 + #number, #l, name_hl } or nil,
            { #l, #l + #on_file, "DevThread" },
            { #l + #on_file, nil, "DevThreadPending" }
          )
        end
      end
      walk_dir(build(walk.slots, walk.by_path), "", 1)
      if vim.tbl_isempty(walk.by_path) then
        add("   nothing to review", { node = node }, { 0, nil, "DevTreeGone" })
      end
    elseif open then
      add("   …", { node = node }, { 0, nil, "DevTreeGone" })
      awaited[node.key] = true
      -- Open by default (the review in use): its files are asked for once, for as long as it
      -- waits for them. One that failed and comes back later, or another tree made where one
      -- was, is asked for again.
      if not view.asked[node.key] then
        view.asked[node.key] = true
        vim.schedule(function()
          review.expand(node)
        end)
      end
    end
    ::continue::
  end
  for key in pairs(view.asked) do
    if not awaited[key] then
      view.asked[key] = nil
    end
  end
  -- A tree with nothing to review has no line: one for it while a session is in it, for where
  -- the agents work to show whole.
  pad = ""
  local unlisted = vim.tbl_filter(function(path)
    return not manned[path]
  end, vim.tbl_keys(at_work))
  table.sort(unlisted)
  for _, path in ipairs(unlisted) do
    local line = "   " .. require("dev.workspace").tree_name(path)
    local marks = { { 3, #line, "DevTreeGone" } }
    for _, s in ipairs(at_work[path]) do
      local part = (" %s %s"):format(M.WORKS, s.name)
      marks[#marks + 1] = { #line, #line + #part, s.working and "DevTreeActive" or "DevTreeGone" }
      line = line .. part
    end
    add(line, {}, unpack(marks))
  end
  -- The trees the workspace has on other hosts, under their host: not to be opened from here.
  for _, g in ipairs(require("dev.hosts").of(h)) do
    add((" ⇄ %s"):format(g.host), { host = g }, { 1, nil, "DevTreeGone" })
    for _, t in ipairs(g.trees) do
      local val = require("dev.client").val
      local branch, link = val(t.branch), nil
      for _, l in ipairs(val(t.stack) or {}) do
        if val(l.pr) and l.branch == branch then
          link = l
        end
      end
      local name = link and ("#%d%s"):format(link.pr, val(link.draft) and " draft" or "") or vim.fs.basename(t.path)
      local line = branch and ("   %s · %s"):format(name, branch) or ("   " .. name)
      local foreign =
        { host = g, name = link and ("#%d"):format(link.pr) or name, repo = val(t.repo), pr = link and link.pr }
      add(line, { foreign = foreign }, { 0, nil, "DevTreeGone" })
    end
  end
  return lines, rows, hls
end

--- The line of file `n` of the review in use, nil when it is not shown.
local function row_of(n)
  for i, r in ipairs(view.rows or {}) do
    if r.slot and r.slot.n == n and require("dev.review").is_active(r.node) then
      return i
    end
  end
end

--- Opens the directories above `path` in node `key`.
local function reveal(key, path)
  local dir = vim.fs.dirname(path)
  while dir ~= "." and dir ~= "" and dir ~= "/" do
    view.collapsed[key .. "\0" .. dir] = nil
    dir = vim.fs.dirname(dir)
  end
end

--- Draws the tree; with `focus`, puts the cursor on the file the walk is at, also when the user
--- is in the tree.
--- The running mark of the checks turns while the tree shows one: its frames, how long each
--- stays in ms, and the timer that draws them over the mark, which stops with the last one.
M.SPIN, M.SPIN_EVERY = { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏" }, 80
local spin_ns = api.nvim_create_namespace("dev.tree.spin")
local spinner, frame = nil, 1

local function stop_spin()
  if spinner then
    spinner:stop()
    spinner:close()
    spinner = nil
  end
  if view.buf and api.nvim_buf_is_valid(view.buf) then
    api.nvim_buf_clear_namespace(view.buf, spin_ns, 0, -1)
  end
end

--- Turns the running marks of `lines`, those of the tree as drawn.
local function spin(lines)
  local running = require("dev.pr.checks").MARKS.running[1]
  local spots = {}
  for i, line in ipairs(lines) do
    local col = line:find(running, 1, true)
    if col then
      spots[#spots + 1] = { i - 1, col - 1 }
    end
  end
  if #spots == 0 then
    return stop_spin()
  end
  local function turn()
    local buf = view.buf
    if not (buf and api.nvim_buf_is_valid(buf) and is_open()) then
      return stop_spin()
    end
    api.nvim_buf_clear_namespace(buf, spin_ns, 0, -1)
    for _, at in ipairs(spots) do
      pcall(api.nvim_buf_set_extmark, buf, spin_ns, at[1], at[2], {
        virt_text = { { M.SPIN[frame], "DevCheckRunning" } },
        virt_text_pos = "overlay",
      })
    end
    frame = frame % #M.SPIN + 1
  end
  if spinner then
    spinner:stop()
  else
    spinner = assert(vim.uv.new_timer())
  end
  turn()
  spinner:start(M.SPIN_EVERY, M.SPIN_EVERY, vim.schedule_wrap(turn))
end

local function draw(focus)
  local buf = view.buf
  view.home = home()
  local w = require("dev.review").walk()
  local n = w and w.n
  if n and n ~= view.n and w.slots[n] then
    for _, node in ipairs(require("dev.review").nodes(view.home)) do
      if require("dev.review").is_active(node) then
        reveal(node.key, w.slots[n].path)
      end
    end
  end
  if view.home then
    require("dev.hosts").refresh_if_old(view.home, M.refresh)
  end
  local lines, rows, hls = layout(view.home)
  view.rows = rows
  if not vim.deep_equal(lines, view.lines) then
    view.lines = lines
    vim.bo[buf].modifiable = true
    api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    vim.bo[buf].modifiable = false
  end
  -- Wide enough for the lines of the reviews, which carry their counts at the end; it does not
  -- narrow again while it is open, for the windows beside it to stay where they are.
  if is_open() then
    local want = M.WIDTH
    for i, line in ipairs(lines) do
      if rows[i] and not rows[i].slot and not rows[i].dir then
        want = math.max(want, api.nvim_strwidth(line) + 1)
      end
    end
    want = math.min(want, M.MAX_WIDTH)
    if want > api.nvim_win_get_width(view.win) then
      api.nvim_win_set_width(view.win, want)
    end
  end
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    api.nvim_buf_set_extmark(buf, ns, h[1], h[2], { end_col = h[3], hl_group = h[4] })
  end
  spin(lines)
  -- The cursor follows the walk, unless the user is in the tree.
  if n ~= view.n or focus then
    view.n = n
    local row = n and row_of(n)
    if row and is_open() and (focus or api.nvim_get_current_win() ~= view.win) then
      api.nvim_win_set_cursor(view.win, { row, 0 })
    end
  end
end

--- Whether the workspace at `h` has something to show: files left to review, or a PR.
local function wanted(h)
  local files, prs = require("dev.workspace").summary(h)
  return files > 0 or prs
end

local open

--- Shows the tree by itself with the panel when the workspace has something to review, unless
--- the user closed it.
function M.auto()
  if dismissed or is_open() or not require("dev.panel").is_open() then
    return
  end
  local h = home()
  if h and wanted(h) and not pcall(open, false) then
    -- Not while an autocmd forbids changing the layout.
    vim.schedule(function()
      if not (dismissed or is_open()) and require("dev.panel").is_open() then
        pcall(open, false)
      end
    end)
  end
end

--- Redraws the tree, if it is open; on every change of the reviews and of the workspaces.
function M.refresh()
  if is_open() and api.nvim_buf_is_valid(view.buf) then
    draw()
  else
    M.auto()
  end
end

--- The sessions of the workspace at `home` by the tree their agent last acted in, as the daemon
--- tells it: `{ [tree] = { name, working }[] }`.
function M.sessions_at(home)
  local sessions, conn = require("dev.sessions"), require("dev.client")
  local main = vim.iter(conn.roots):find(function(r)
    return r.root == home
  end)
  local out = {}
  for _, e in ipairs(sessions.list(home)) do
    local tree = conn.val(e.tree) or (e.name == sessions.MAIN and main and conn.val(main.tree))
    if tree then
      local state = sessions.state(sessions.key(home, e.name))
      -- Main's, not subscribed to, is what the daemon last told of the workspace.
      local working = sessions.at_work(state) or (e.name == sessions.MAIN and main and sessions.at_work(main.state))
      out[tree] = out[tree] or {}
      table.insert(out[tree], { name = e.name, working = working or false })
    end
  end
  return out
end

--- Redraws the open tree when the sessions it names on its lines are no longer those of
--- `M.sessions_at`: one went to work in another tree, started or stopped.
function M.sessions_moved()
  if not (is_open() and view.home) then
    return
  end
  local now = M.sessions_at(view.home)
  if not vim.deep_equal(now, view.sessions) then
    M.refresh()
  end
end

--- When GitHub was last asked again by `M.reload`.
local reloaded

--- Asks again what the tree shows of GitHub and of the trees: the PRs and their state, the
--- checks of those shown, the threads of the current one, the new commits of those checked
--- out, which the daemon looks for when the PRs are asked anew. Not twice within `M.RELOAD` ms.
function M.reload()
  local now = vim.uv.now()
  if reloaded and now - reloaded < M.RELOAD then
    return
  end
  reloaded = now
  local seen, checks = {}, require("dev.pr.checks")
  for _, r in ipairs(view.rows or {}) do
    local node = r.node
    if node and node.source == "pr" and node.link.pr and not seen[node.key] then
      seen[node.key] = true
      checks.fetch(node)
    end
  end
  require("dev.pr.context").refresh()
  if view.home then
    require("dev.hosts").refresh(view.home, M.refresh)
  end
  require("dev.workspace").load(M.refresh)
  require("dev.pr.util").notify("asking GitHub again")
end

--- The files of the lines `first`..`last`, by node: `{ node, paths?, all? }[]`, `all` for a
--- node's own line (every file of its review).
local function selected(first, last)
  local out, by = {}, {}
  for i = first, last do
    local r = view.rows and view.rows[i]
    if r and r.node then
      local e = by[r.node.key]
      if not e then
        e = { node = r.node, paths = {} }
        by[r.node.key] = e
        out[#out + 1] = e
      end
      if r.slot then
        e.paths[#e.paths + 1] = r.slot.path
      elseif r.dir then
        local w = require("dev.review").node_walk(r.node)
        for path in pairs(w and w.by_path or {}) do
          if vim.startswith(path, r.dir .. "/") then
            e.paths[#e.paths + 1] = path
          end
        end
      else
        e.all = true
      end
    end
  end
  return out
end

--- Approves (`approve`) the files of lines `first`..`last`, or takes their approval back.
local function mark(first, last, approve)
  local review = require("dev.review")
  for _, e in ipairs(selected(first, last)) do
    if e.all then
      review.expand(e.node, function()
        local w = review.node_walk(e.node)
        review.mark(e.node, vim.tbl_keys(w and w.by_path or {}), approve)
      end)
    elseif #e.paths > 0 then
      review.mark(e.node, e.paths, approve)
    end
  end
end

local function lines_of_selection()
  local first, last = vim.fn.line("v"), vim.fn.line(".")
  vim.cmd("normal! \27")
  return math.min(first, last), math.max(first, last)
end

--- Goes to the file on the cursor line, or opens or closes the review or directory there.
local function enter()
  local r = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
  if r and r.foreign then
    return require("dev.hosts").show(r.foreign.host, r.foreign.name)
  end
  if not (r and r.node) then
    return
  end
  local review = require("dev.review")
  if r.slot then
    return review.open_node(r.node, r.slot.path)
  end
  if r.check then
    return require("dev.pr.checks").open(r.node, r.check)
  end
  if r.merge then
    return require("dev.pr.checks").merge(r.node)
  end
  if r.fold then
    local key = r.node.key .. "\0" .. r.fold
    view.collapsed[key] = not view.collapsed[key] or nil
    return draw()
  end
  if r.dir then
    local key = r.node.key .. "\0" .. r.dir
    view.collapsed[key] = not view.collapsed[key] or nil
    return draw()
  end
  local key = r.node.key
  local now = view.open[key]
  if now == nil then
    local _, done = node_text(r.node)
    now = review.is_active(r.node) and not done
  end
  view.open[key] = not now
  if not now then
    review.expand(r.node)
    -- A PR merged or closed elsewhere leaves its worktree behind: asked about where it is opened.
    if r.node.source == "pr" and (r.node.link.state == "MERGED" or r.node.link.state == "CLOSED") then
      require("dev.pr.checks").offer_cleanup(r.node.home)
    end
  end
  draw()
end

local function buffer()
  if view.buf and api.nvim_buf_is_valid(view.buf) then
    return view.buf
  end
  local buf = api.nvim_create_buf(false, true)
  view.buf, view.lines = buf, nil
  require("dev.activity").free_name("dev://review-tree", buf)
  api.nvim_buf_set_name(buf, "dev://review-tree")
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].modifiable = false
  vim.bo[buf].filetype = "dev-tree"
  vim.b[buf].dev_panel = true
  local function map(mode, lhs, fn, desc)
    vim.keymap.set(mode, lhs, fn, { buf = buf, nowait = true, desc = "dev: " .. desc })
  end
  map("n", "<CR>", enter, "go to the file; open or close the review or directory")
  map("n", "a", function()
    local row = api.nvim_win_get_cursor(0)[1]
    mark(row, row, true)
  end, "approve the file, directory or review on the line")
  map("x", "a", function()
    local first, last = lines_of_selection()
    mark(first, last, true)
  end, "approve the selected files")
  map("n", "u", function()
    local row = api.nvim_win_get_cursor(0)[1]
    mark(row, row, false)
  end, "take back the approval of the file, directory or review on the line")
  map("x", "u", function()
    local first, last = lines_of_selection()
    mark(first, last, false)
  end, "take back the approval of the selected files")
  map("n", "r", function()
    local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
    local node = row and row.node
    if not (node and node.source == "pr" and node.link.pr) then
      return require("dev.pr.util").notify("r marks a PR ready for review: put the cursor on one")
    end
    require("dev.pr.context").ready_node(node)
  end, "mark the PR on the line ready for review, or a draft again")
  map("n", "m", function()
    local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
    local node = row and row.node
    if not (node and node.source == "pr" and node.link.pr) then
      return require("dev.pr.util").notify("m merges a PR: put the cursor on one")
    end
    require("dev.pr.checks").merge(node)
  end, "merge the PR on the line, once confirmed")
  -- A key of the PR on the cursor line: `fn(node)` with it, else `hint` is told.
  local function on_pr(lhs, hint, fn, desc)
    map("n", lhs, function()
      local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
      local node = row and row.node
      if not (node and node.source == "pr" and node.link.pr) then
        return require("dev.pr.util").notify(("%s %s: put the cursor on one"):format(lhs, hint))
      end
      fn(node)
    end, desc)
  end
  on_pr("+", "adds the next PR of a PR's stack to the workspace", function(node)
    require("dev.pr.checks").add_next(node)
  end, "add to the workspace the next PR of the stack of the PR on the line: the first above it that is not there")
  map("n", "K", function()
    local at = api.nvim_win_get_cursor(0)[1]
    local row = view.rows and view.rows[at]
    local function pr_of(r)
      return r and r.node and r.node.source == "pr" and r.node.link.pr and r.node or nil
    end
    if row and row.stack then
      -- A stack's line: asked through the first of its PRs under it.
      for below = at + 1, #view.rows do
        local node = pr_of(view.rows[below])
        if node then
          return require("dev.pr.actions").stack(node)
        end
        if view.rows[below].stack then
          break
        end
      end
      return require("dev.pr.util").notify("no PR of this stack is in the workspace")
    end
    local node = pr_of(row)
    if not node then
      return require("dev.pr.util").notify(
        "K shows what a PR says of itself, or the PRs of a stack: put the cursor on one"
      )
    end
    require("dev.pr.actions").describe(node)
  end, "show the title and description of the PR on the line; on a stack's line, the PRs of the stack")
  on_pr("c", "comments on a PR's conversation", function(node)
    require("dev.pr.actions").say(node)
  end, "write a comment on the conversation of the PR on the line, posted once confirmed")
  on_pr("X", "closes a PR", function(node)
    require("dev.pr.actions").close(node)
  end, "close the PR on the line without merging it, once confirmed")
  on_pr("gr", "asks a PR's reviewers again", function(node)
    require("dev.pr.actions").rerequest(node)
  end, "ask those who reviewed the PR on the line to review it again")
  on_pr("S", "submits the review of a PR", function(node)
    if not node.root then
      return require("dev.pr.util").notify("open the PR first (<CR>): its review is written in its checkout")
    end
    require("dev.pr.submit").submit(node.root)
  end, "submit the pending review of the PR on the line, once confirmed")
  map("n", "R", function()
    local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
    local node = row and row.node
    if not (node and node.source == "pr" and node.link.pr) then
      return require("dev.pr.util").notify("R runs the failed jobs of a PR again: put the cursor on one")
    end
    require("dev.pr.checks").rerun(node)
  end, "run again the failed and cancelled jobs of the PR on the line")
  on_pr("P", "pulls a PR's head from GitHub", function(node)
    require("dev.pr.actions").sync(node)
  end, "bring the tree of the PR on the line to its head on GitHub, as after a rebase there")
  on_pr("gs", "signs again what GitHub rewrote in a PR's stack", function(node)
    require("dev.pr.checks").resign(node)
  end, "sign again the commits GitHub rewrote in the stack of the PR on the line, and push them")
  on_pr("A", "approves the workflows of a PR that wait to run", function(node)
    require("dev.pr.checks").approve_runs(node)
  end, "let the workflows of the PR on the line that await approval run, once confirmed")
  map("n", "B", function()
    local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
    local tree = row and row.node and row.node.tree
    if not (tree and tree.origin) then
      return require("dev.pr.util").notify("B rebases a tree onto its base on another host: put the cursor on one")
    end
    require("dev.workspace").rebase(tree)
  end, "rebase the tree on the line onto the branch it was cut from on another host")
  map("n", "D", function()
    local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
    local node = row and row.node
    local w = node and require("dev.workspace").get(node.home)
    if not (w and node.tree and node.root == node.tree.path) then
      return require("dev.pr.util").notify("D deletes a worktree: put the cursor on the line of one")
    end
    if node.tree.path == node.home then
      return require("dev.pr.util").notify("this is the workspace's own folder: nothing to delete here")
    end
    require("dev.pr.picker").remove_tree(w, node.tree)
  end, "delete the worktree of the line from the workspace and from disk, once confirmed")
  map("n", "gx", function()
    local row = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
    local url = row and row.check and row.check.url
    local node = row and row.node
    if not (url and url ~= "") and node and node.source == "pr" and node.link.pr and node.repo then
      url = ("https://github.com/%s/pull/%d"):format(node.repo, node.link.pr)
    end
    local foreign = row and row.foreign
    if foreign and foreign.pr and foreign.repo then
      url = ("https://github.com/%s/pull/%d"):format(foreign.repo, foreign.pr)
    end
    if url and url ~= "" then
      vim.ui.open(url)
    else
      require("dev.pr.util").notify("gx opens a PR or a check in the browser: put the cursor on one")
    end
  end, "open the PR or the check on the line in the browser")
  map("n", "?", function()
    local found, wk = pcall(require, "which-key")
    if found and type(wk) == "table" and wk.show then
      return wk.show({ global = false })
    end
    local keys = {}
    for _, m in ipairs(api.nvim_buf_get_keymap(buf, "n")) do
      if m.desc and m.desc:sub(1, 5) == "dev: " then
        keys[#keys + 1] = ("%-5s %s"):format(m.lhs, m.desc:sub(6))
      end
    end
    table.sort(keys)
    require("dev.pr.util").notify("keys of the review tree\n" .. table.concat(keys, "\n"))
  end, "show the keys of the review tree")
  map("n", "<C-r>", M.reload, "ask GitHub again for the PRs, their checks and their new commits")
  map("n", "q", M.close, "close the review tree")
  -- Its window has a jump list of its own, that leads nowhere else.
  map("n", "<C-o>", function()
    require("dev.panel").back()
  end, "back to the editor window")
  api.nvim_create_autocmd("BufWipeout", {
    buf = buf,
    callback = function()
      if view.buf == buf then
        view.buf, view.lines = nil, nil
      end
    end,
  })
  return buf
end

--- Closes the tree; `quiet` when the user did not ask for it.
local function close(quiet)
  local win = view.win
  view.win = nil
  if win and api.nvim_win_is_valid(win) then
    pcall(api.nvim_win_close, win, true)
  end
  for _, w in ipairs(windows()) do
    pcall(api.nvim_win_close, w, true)
  end
  if not quiet then
    dismissed = true
  end
end

function M.close()
  close()
end

--- Closes the tree as the editor switches elsewhere: it comes back with the panel there.
function M.hide()
  close(true)
end

--- The editor window to open the tree left of, so that it takes the width of the editor windows
--- alone: the leftmost of the editor windows above the panel when they are one window or one
--- row of windows; nil when they are laid out otherwise.
local function anchor()
  local panel = require("dev.panel")
  local layout = vim.fn.winlayout()
  if layout[1] ~= "col" then
    return nil
  end
  local top = layout[2][1]
  local leaves = top[1] == "leaf" and { top } or top[1] == "row" and top[2] or {}
  for _, l in ipairs(leaves) do
    if l[1] ~= "leaf" then
      return nil
    end
    local win = l[2]
    if panel.owns(win) then
      return nil
    end
    local shown = api.nvim_win_get_buf(win)
    if vim.bo[shown].buftype == "" or require("dev.client").is_file_buf(shown) then
      return win
    end
  end
end

--- Opens the tree on the left of the editor windows; with `focus`, moves the cursor there.
function open(focus)
  if focus then
    -- The review in use, numbered before the cursor leaves the file it is about. It may open the
    -- tree itself (`M.walked`): that window is the one.
    require("dev.review").walk_start()
  end
  if is_open() then
    for _, w in ipairs(windows()) do
      if w ~= view.win then
        pcall(api.nvim_win_close, w, true)
      end
    end
    if focus then
      api.nvim_set_current_win(view.win)
    end
    return draw(focus)
  end
  close(true)
  local panel = require("dev.panel")
  local buf = buffer()
  local at = anchor()
  local win = api.nvim_open_win(buf, focus, { split = "left", win = at or -1, width = M.WIDTH })
  for name, value in pairs({
    winfixwidth = true,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    statuscolumn = "",
    winbar = "",
    wrap = false,
    cursorline = true,
    list = false,
    spell = false,
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  vim.w[win].dev_tree = true
  panel.own(win)
  view.win = win
  -- Back in the editor, often from GitHub: what the tree shows of it is asked again, quietly.
  api.nvim_create_autocmd("FocusGained", {
    group = api.nvim_create_augroup("dev.tree.focus", { clear = true }),
    callback = function()
      local now = vim.uv.now()
      if not is_open() or (focused and now - focused < M.FOCUS) then
        return
      end
      focused = now
      local seen, checks = {}, require("dev.pr.checks")
      for _, r in ipairs(view.rows or {}) do
        local node = r.node
        if node and node.source == "pr" and node.link.pr and not seen[node.key] then
          seen[node.key] = true
          checks.fetch(node)
        end
      end
      require("dev.pr.context").fetch_prs(true)
    end,
  })
  api.nvim_create_autocmd("WinClosed", {
    pattern = tostring(win),
    once = true,
    callback = function()
      -- Closed by the user (`:q`, `<C-w>o`), not by `close`.
      if view.win == win then
        view.win = nil
        dismissed = true
      end
    end,
  })
  if not at then
    panel.fit()
  end
  draw(focus)
end

--- Opens the tree and moves the cursor there; it opens by itself again.
function M.open()
  dismissed = false
  if is_open() then
    return api.nvim_set_current_win(view.win)
  end
  open(true)
end

--- A walk went to a file: opens the tree, without the cursor, unless the user closed it.
function M.walked()
  if not (dismissed or is_open()) then
    open(false)
  end
end

function M.toggle()
  if is_open() then
    M.close()
  else
    M.open()
  end
end

return M
