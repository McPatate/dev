local api = vim.api
local conn = require("dev.client")
local util = require("dev.pr.util")
local editor = require("dev.pr.editor")

local val = conn.val

local M = {}

local ns = api.nvim_create_namespace("dev.pr")

--- The PR of each root as last fetched: `{ gen, cbs, threads?, url?, number?, viewer?,
--- pending?, body?, error?, loading?, again?, warned? }`. `threads` stays nil until
--- `dev/pr/threads` answers; `gen` counts the fetches, so that a draw started before one is
--- dropped.
local prs = {}

--- The groups of what is placed in each buffer, by mark id: `{ threads, pending, left }`.
---@type table<integer, table<integer, table>>
local groups = {}

--- Results computed once and shared while computing, by key: the HEAD text of a file
--- (`root \0 path`, false when HEAD has no such file), the ref the PR's diff starts from (`root`),
--- the hunks from that base to HEAD of a file (`old \0 root \0 path`).
local memo = {}

--- The diff of HEAD to each buffer: `{ key, tick, moves }`, made again when the buffer changed.
local diffs = {}

--- The fetch (`gen`) whose dots each buffer shows.
local drawn = {}

--- The open conversation: `{ buf, win, root, threads, pending, regions }`, `threads` and
--- `pending` being the ids it shows.
local view

local function state(root)
  local s = prs[root]
  if not s then
    s = { gen = 0, cbs = {} }
    prs[root] = s
  end
  return s
end

--- What is known of the PR of `root`, nil before any fetch.
function M.state(root)
  return prs[root]
end

--- Calls `cb(value)` with `memo[key]`, computing it once with `make(done)`.
local function once(key, make, cb)
  local e = memo[key]
  if e and e.done then
    return cb(e.value)
  end
  if e then
    e.waiting[#e.waiting + 1] = cb
    return
  end
  e = { waiting = { cb } }
  memo[key] = e
  make(function(value)
    e.done, e.value = true, value
    local waiting = e.waiting
    e.waiting = nil
    for _, f in ipairs(waiting) do
      f(value)
    end
  end)
end

--- Forgets what was read from git for `root`: HEAD may have moved.
local function forget_git(root)
  for key in pairs(memo) do
    if key == root or key:find(root .. "\0", 1, true) then
      memo[key] = nil
    end
  end
  diffs = {}
end

--- Line `l` of the old side of `moves` (diff indices, `{ a, ac, b, bc }`) on the new side, and
--- whether it was changed, in which case it is where its replacement starts.
local function map_line(moves, l)
  local shift = 0
  for _, m in ipairs(moves) do
    local a, ac, b, bc = m[1], m[2], m[3], m[4]
    if ac > 0 and l >= a and l < a + ac then
      return bc > 0 and b or b + 1, true
    end
    if (ac > 0 and a + ac <= l) or (ac == 0 and a < l) then
      shift = shift + bc - ac
    else
      break
    end
  end
  return l + shift, false
end

local function head_text(root, path, cb)
  once(root .. "\0" .. path, function(done)
    util.git(root, { "show", "HEAD:" .. path }, function(out)
      done(out or false)
    end)
  end, cb)
end

local function buf_text(buf)
  return table.concat(api.nvim_buf_get_lines(buf, 0, -1, false), "\n") .. "\n"
end

--- The diff indices of `head` to the text of `buf`.
local function moves_of(buf, key, head)
  local d = diffs[buf]
  local tick = api.nvim_buf_get_changedtick(buf)
  if not (d and d.key == key and d.tick == tick) then
    d = { key = key, tick = tick, moves = vim.text.diff(head, buf_text(buf), { result_type = "indices" }) }
    diffs[buf] = d
  end
  return d.moves
end

--- The ref of the PR's base branch, as the daemon finds it: `branch.<name>.gh-merge-base` on
--- a remote, upstream, github and origin first; false when there is none.
local function base_ref(root, cb)
  once(root, function(done)
    util.git(root, { "symbolic-ref", "-q", "--short", "HEAD" }, function(branch)
      if not branch then
        return done(false)
      end
      util.git(root, { "config", "--get", ("branch.%s.gh-merge-base"):format(vim.trim(branch)) }, function(name)
        if not name then
          return done(false)
        end
        util.git(root, { "for-each-ref", "--format=%(refname)", "refs/remotes/*/" .. vim.trim(name) }, function(refs)
          local best, rank = false, nil
          for ref in (refs or ""):gmatch("[^\n]+") do
            local r = ({ upstream = 1, github = 2, origin = 3 })[ref:match("^refs/remotes/([^/]+)/")] or 4
            if not rank or r < rank then
              best, rank = ref, r
            end
          end
          done(best)
        end)
      end)
    end)
  end, cb)
end

--- The hunks of `path` from the PR's base to HEAD as diff indices, nil when unknown.
local function old_hunks(root, path, cb)
  once("old\0" .. root .. "\0" .. path, function(done)
    base_ref(root, function(base)
      if not base then
        return done(nil)
      end
      local args = { "diff", "--no-color", "--no-ext-diff", "-U0", base .. "...HEAD", "--", ":(top,literal)" .. path }
      util.git(root, args, function(out)
        if not out then
          return done(nil)
        end
        local hunks = {}
        for a, ac, b, bc in out:gmatch("\n@@ %-(%d+),?(%d*) %+(%d+),?(%d*) @@") do
          hunks[#hunks + 1] = { tonumber(a), tonumber(ac) or 1, tonumber(b), tonumber(bc) or 1 }
        end
        done(hunks)
      end)
    end)
  end, cb)
end

--- The threads and pending comments of `s` on `path` with a line: `{ line, left, thread?,
--- replied?, pending? }`, `replied` when a reply of the user's waits in the pending review.
local function items(s, path)
  local out, replied = {}, {}
  for _, c in ipairs(s.pending or {}) do
    if val(c.in_reply_to) then
      replied[c.in_reply_to] = true
    end
  end
  for _, t in ipairs(s.threads or {}) do
    local line = tonumber(val(t.line))
    if t.path == path and line and not val(t.outdated) then
      out[#out + 1] = { line = line, left = t.side == "LEFT", thread = t, replied = replied[t.id] }
    end
  end
  for _, c in ipairs(s.pending or {}) do
    local line = tonumber(val(c.line))
    if c.path == path and line and not val(c.in_reply_to) then
      out[#out + 1] = { line = line, left = c.side == "LEFT", pending = c }
    end
  end
  return out
end

--- The unresolved threads and the user's pending comments of the PR of `root`, and those of
--- each file by path: `{ open, pending, by_path = { [path] = { open, pending } } }`; nil
--- before any fetch.
function M.counts(root)
  local s = prs[root]
  if not (s and s.threads) then
    return nil
  end
  local out = { open = 0, pending = 0, by_path = {} }
  local function at(path)
    local f = out.by_path[path]
    if not f then
      f = { open = 0, pending = 0 }
      out.by_path[path] = f
    end
    return f
  end
  for _, t in ipairs(s.threads) do
    if not t.resolved then
      out.open = out.open + 1
      if val(t.path) then
        at(t.path).open = at(t.path).open + 1
      end
    end
  end
  for _, c in ipairs(s.pending or {}) do
    out.pending = out.pending + 1
    if val(c.path) then
      at(c.path).pending = at(c.path).pending + 1
    end
  end
  return out
end

local function clear(buf)
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  groups[buf] = nil
end

--- The context and the path in it of file buffer `buf`, if it lies in a PR or branch context.
local function file_of(buf)
  if not conn.is_file_buf(buf) then
    return nil
  end
  local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
  local c = require("dev.pr.context").of_file(name)
  if not c then
    return nil
  end
  return c.path, name:sub(#c.path + 2)
end

local function draw(buf, list, moves, old)
  clear(buf)
  local count = api.nvim_buf_line_count(buf)
  local rows = {}
  for _, it in ipairs(list) do
    local line = it.line
    if it.left then
      line = old and map_line(old, line) or line
    end
    local row = math.min(math.max(1, (map_line(moves, line))), count)
    local g = rows[row] or { threads = {}, pending = {}, left = false }
    rows[row] = g
    if it.thread then
      g.threads[#g.threads + 1] = it.thread
      g.replied = g.replied or it.replied
    else
      g.pending[#g.pending + 1] = it.pending
    end
    g.left = g.left or it.left
  end
  local placed = {}
  for row, g in pairs(rows) do
    local open = vim.iter(g.threads):any(function(t)
      return not t.resolved
    end)
    local hl = open and "DevThread" or #g.pending > 0 and "DevThreadPending" or "DevThreadResolved"
    local id = api.nvim_buf_set_extmark(buf, ns, row - 1, 0, {
      -- A comment of the user's waits on a thread's line.
      sign_text = #g.threads > 0 and (#g.pending > 0 or g.replied) and "●+" or "●",
      sign_hl_group = hl,
      priority = 30,
      virt_text = g.left and { { "◂ on the old side", "DevThreadOld" } } or nil,
      virt_text_pos = g.left and "eol" or nil,
    })
    placed[id] = g
  end
  groups[buf] = placed
end

--- Places a dot on each line of file buffer `buf` with a thread or a pending comment of its
--- root's PR, mapped from the lines of HEAD through the uncommitted changes; then `cb()`.
function M.place(buf, cb)
  cb = cb or function() end
  local root, path = file_of(buf)
  local s = root and prs[root]
  if not (s and api.nvim_buf_is_loaded(buf)) then
    return cb()
  end
  local list = items(s, path)
  local gen = s.gen
  drawn[buf] = gen
  if #list == 0 then
    clear(buf)
    return cb()
  end
  head_text(root, path, function(head)
    local function go(old)
      if s.gen ~= gen or not api.nvim_buf_is_loaded(buf) then
        return cb()
      end
      if not head then
        clear(buf)
      else
        draw(buf, list, moves_of(buf, root .. "\0" .. path, head), old)
      end
      cb()
    end
    if vim.iter(list):any(function(it)
      return it.left
    end) then
      old_hunks(root, path, go)
    else
      go(nil)
    end
  end)
end

--- Places the dots in every loaded buffer of `root`.
local function redraw(root)
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if api.nvim_buf_is_loaded(buf) and file_of(buf) == root then
      M.place(buf)
    end
  end
end

local render

local function changed(root)
  local s = state(root)
  s.gen = s.gen + 1
  redraw(root)
  -- The review tree counts them on the PR's line and on each file's.
  vim.schedule(require("dev.tree").refresh)
  if view and view.root == root then
    render()
  end
end

local function load_pending(root, cb)
  local s = state(root)
  conn.request(root, "dev/pr/pending", { root = root }, function(err, r)
    if not err and r then
      s.pending = val(r.comments) or {}
      s.body = val(r.body)
    end
    cb(s)
  end, true)
end

--- Reads the pending review of `root` again (local to the daemon), then `cb(s)`.
function M.reload_pending(root, cb)
  load_pending(root, function(s)
    changed(root)
    if cb then
      cb(s)
    end
  end)
end

--- Fetches the threads and the pending review of `root`, the threads anew from GitHub when
--- `refresh` (else the daemon's last answer), draws them and calls `cb(s)`. A failure is
--- shown when `refresh`, else once per root.
function M.fetch(root, refresh, cb)
  local s = state(root)
  s.cbs[#s.cbs + 1] = cb
  if s.loading then
    s.again = s.again or refresh
    return
  end
  s.loading = true
  local left = 2
  local function done()
    left = left - 1
    if left > 0 then
      return
    end
    s.loading = false
    if s.again then
      s.again = nil
      return M.fetch(root, true)
    end
    local cbs = s.cbs
    s.cbs = {}
    changed(root)
    for _, f in ipairs(cbs) do
      f(s)
    end
  end
  if refresh then
    forget_git(root)
  end
  conn.request(root, "dev/pr/threads", { root = root, refresh = refresh or nil }, function(err, r)
    if err then
      s.error = err.message or vim.inspect(err)
      if refresh or not s.warned then
        s.warned = true
        util.notify("PR threads: " .. s.error, vim.log.levels.WARN)
      end
    else
      s.error = nil
      s.threads = val(r.threads) or {}
      s.url, s.number, s.viewer = val(r.url), val(r.number), val(r.viewer)
    end
    done()
  end, true)
  load_pending(root, done)
end

--- Calls `cb(s)` once the PR of `root` was fetched, fetching it if it never was.
function M.ensure(root, cb)
  local s = prs[root]
  if s and s.gen > 0 and not s.loading then
    return cb(s)
  end
  M.fetch(root, false, cb)
end

--- Fetches the threads of `root` anew from GitHub, and says how many there are.
function M.refresh(root)
  M.fetch(root, true, function(s)
    if s.threads then
      local open = #vim.tbl_filter(function(t)
        return not t.resolved
      end, s.threads)
      util.notify(
        ("PR #%s: %d thread%s, %d unresolved, %d pending comment%s of yours"):format(
          tostring(s.number or "?"),
          #s.threads,
          #s.threads == 1 and "" or "s",
          open,
          #(s.pending or {}),
          #(s.pending or {}) == 1 and "" or "s"
        )
      )
    end
  end)
end

--- The threads of `root` changed on GitHub, and the daemon's cache with them: fetched again if
--- they were.
function M.changed(root)
  if prs[root] then
    M.fetch(root, false)
  end
end

--- Forgets the PR of `root`: it is fetched again at the next need.
function M.reset(root)
  prs[root] = nil
  forget_git(root)
end

--- What is placed on line `row` (1-based) of `buf`: `{ threads, pending }`, nil when nothing.
function M.at(buf, row)
  local found
  for _, m in ipairs(api.nvim_buf_get_extmarks(buf, ns, { row - 1, 0 }, { row - 1, -1 }, {})) do
    local g = groups[buf] and groups[buf][m[1]]
    if g then
      found = found or { threads = {}, pending = {} }
      vim.list_extend(found.threads, g.threads)
      vim.list_extend(found.pending, g.pending)
    end
  end
  return found
end

--- Moves the cursor to the next (`dir` 1) or previous (-1) line with a dot in the buffer.
function M.jump(dir)
  local buf = api.nvim_get_current_buf()
  local row = api.nvim_win_get_cursor(0)[1] - 1
  local marks = {}
  if dir > 0 then
    marks = api.nvim_buf_get_extmarks(buf, ns, { row + 1, 0 }, -1, { limit = 1 })
  elseif row > 0 then
    marks = api.nvim_buf_get_extmarks(buf, ns, { row - 1, 0 }, 0, { limit = 1 })
  end
  if not marks[1] then
    return util.notify(dir > 0 and "no thread below" or "no thread above")
  end
  vim.cmd("normal! m'")
  api.nvim_win_set_cursor(0, { marks[1][2] + 1, 0 })
end

local function where(t)
  local line = tonumber(val(t.line))
  if not line then
    return t.path
  end
  local start = tonumber(val(t.start_line))
  return start and ("%s:%d-%d"):format(t.path, start, line) or ("%s:%d"):format(t.path, line)
end

--- Reads the pending review of `root` again after a comment of the user's went in, and says
--- how many wait.
local function saved(root)
  M.reload_pending(root, function(s)
    local n = #(s.pending or {})
    util.notify(("comment saved in the pending review (%d waiting)"):format(n))
  end)
end

--- Posts the pending comment `id` of `root` on GitHub now, on its own, and shows the threads as
--- they are then; `done(err_message?)`.
local function send_now(root, id, done)
  conn.request(root, "dev/pr/send", { root = root, id = id, confirm = true }, function(err)
    if err then
      -- It is in the pending review: nothing typed is lost.
      M.reload_pending(root)
      return done((err.message or vim.inspect(err)) .. " · it stays in the pending review")
    end
    done()
    util.notify("comment sent")
    M.reload_pending(root)
    M.fetch(root, true)
  end, true)
end

--- What a request that put a comment in the pending review does next: `done`, then says how
--- many wait, or sends the comment at once when `now`.
local function after(root, done, now)
  return function(err, res)
    if err then
      return done(err.message or vim.inspect(err))
    end
    if now and res and res.id then
      return send_now(root, res.id, done)
    end
    done()
    saved(root)
  end
end

--- Saves a reply to thread `t` of `root` in the pending review.
local function reply_target(root, t)
  return {
    root = root,
    key = "reply:" .. t.id,
    title = "reply to " .. where(t),
    now = "reply",
    send = function(body, done, now)
      conn.request(root, "dev/pr/reply", { root = root, thread = t.id, body = body }, after(root, done, now), true)
    end,
  }
end

local function edit_target(root, c)
  return {
    root = root,
    key = "edit:" .. c.id,
    title = "your pending comment on " .. where(c),
    text = c.body,
    now = c.in_reply_to and "reply" or "comment",
    send = function(body, done, now)
      conn.request(root, "dev/pr/edit", { root = root, id = c.id, body = body }, function(err)
        after(root, done, now)(err, { id = c.id })
      end, true)
    end,
  }
end

--- The thread of `root` with id `id`, as last fetched.
local function thread(root, id)
  local s = prs[root]
  return s and vim.iter(s.threads or {}):find(function(t)
    return t.id == id
  end)
end

local function pending_of(root, id)
  local s = prs[root]
  return s and vim.iter(s.pending or {}):find(function(c)
    return c.id == id
  end)
end

local function replies(root, id)
  return vim.tbl_filter(function(c)
    return val(c.in_reply_to) == id
  end, prs[root] and prs[root].pending or {})
end

--- The lines of the conversation in `view`, and the regions `{ first, last, thread?, pending? }`.
local function contents(v)
  local s = prs[v.root] or {}
  local lines, regions = {}, {}
  local function add(text)
    vim.list_extend(lines, util.lines(text))
  end
  local function pending_lines(c, t, heading)
    local first = #lines + 1
    lines[#lines + 1] = heading
    lines[#lines + 1] = ""
    add(c.body)
    regions[#regions + 1] = { first = first, last = #lines, pending = c, thread = t }
  end
  for _, id in ipairs(v.threads) do
    local t = thread(v.root, id)
    if t then
      if #lines > 0 then
        lines[#lines + 1] = ""
      end
      local first = #lines + 1
      local states = { t.resolved and "resolved" or "unresolved" }
      if val(t.outdated) then
        states[#states + 1] = "outdated"
      end
      if t.side == "LEFT" then
        states[#states + 1] = "on the old side"
      end
      lines[#lines + 1] = ("## %s · %s"):format(where(t), table.concat(states, " · "))
      for _, c in ipairs(t.comments or {}) do
        lines[#lines + 1] = ""
        lines[#lines + 1] = ("**%s** · %s"):format(c.author, util.ago(c.created))
        lines[#lines + 1] = ""
        add(c.body)
      end
      for _, c in ipairs(replies(v.root, id)) do
        lines[#lines + 1] = ""
        pending_lines(c, t, ("**%s** · pending · e edit · d discard · S send now"):format(s.viewer or "you"))
      end
      regions[#regions + 1] = { first = first, last = #lines, thread = t }
    end
  end
  for _, id in ipairs(v.pending) do
    local c = pending_of(v.root, id)
    if c then
      if #lines > 0 then
        lines[#lines + 1] = ""
      end
      pending_lines(c, nil, ("## %s · your pending comment · e edit · d discard"):format(where(c)))
    end
  end
  return lines, regions
end

--- The keys of the conversation in `v`, `R` as it acts on the threads shown.
local function footer(v)
  local open, resolved = false, false
  for _, id in ipairs(v.threads) do
    local t = thread(v.root, id)
    open = open or (t and not t.resolved) or false
    resolved = resolved or (t and t.resolved) or false
  end
  local verb = open and resolved and "resolve or unresolve" or resolved and "unresolve" or "resolve"
  return (" r reply · R %s · i ask the agent · gx open · q close "):format(verb)
end

function render()
  local v = view
  if not (v and api.nvim_win_is_valid(v.win)) then
    view = nil
    return
  end
  local lines, regions = contents(v)
  if #lines == 0 then
    return M.close()
  end
  v.regions = regions
  vim.bo[v.buf].modifiable = true
  api.nvim_buf_set_lines(v.buf, 0, -1, false, lines)
  vim.bo[v.buf].modifiable = false
  local height = math.max(1, math.min(#lines, math.floor(vim.o.lines / 2)))
  api.nvim_win_set_config(v.win, { height = height, footer = footer(v), footer_pos = "right" })
end

function M.close()
  local v = view
  view = nil
  if v and api.nvim_win_is_valid(v.win) then
    pcall(api.nvim_win_close, v.win, true)
  end
end

--- The region of the conversation under the cursor: the innermost, else the only thread.
local function region()
  local v = view
  local row = api.nvim_win_get_cursor(v.win)[1]
  local best
  for _, r in ipairs(v.regions or {}) do
    if row >= r.first and row <= r.last and (not best or r.last - r.first < best.last - best.first) then
      best = r
    end
  end
  if not best and #v.threads == 1 then
    best = { thread = thread(v.root, v.threads[1]) }
  end
  return best or {}
end

local function resolve(root, t)
  local verb = t.resolved and "unresolve" or "resolve"
  util.confirm(("dev: %s this thread on GitHub (%s)?"):format(verb, where(t)), verb, function()
    conn.request(
      root,
      "dev/pr/resolve",
      { root = root, thread = t.id, resolved = not t.resolved, confirm = true },
      function(err)
        if err then
          return util.notify(err.message or vim.inspect(err), vim.log.levels.ERROR)
        end
        t.resolved = not t.resolved
        util.notify(("%s %s"):format(t.resolved and "resolved" or "unresolved", where(t)))
        changed(root)
      end,
      true
    )
  end)
end

local function discard(root, c)
  util.confirm(("dev: discard your pending comment on %s?"):format(where(c)), "discard", function()
    conn.request(root, "dev/pr/discard", { root = root, id = c.id }, function(err)
      if err then
        return util.notify(err.message or vim.inspect(err), vim.log.levels.ERROR)
      end
      editor.drop(root, "edit:" .. c.id)
      M.reload_pending(root)
    end, true)
  end)
end

--- Opens the conversation of the threads `threads` and the pending comments `pending` of
--- `root` in a float: `r` reply, `R` resolve or unresolve, `gx` open in the browser, `e` / `d`
--- edit / discard a pending comment, `q` close.
function M.show(root, threads, pending)
  M.close()
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].filetype = "markdown"
  pcall(vim.treesitter.start, buf, "markdown")
  local width = math.min(90, vim.o.columns - 4)
  local float = vim.fn.win_gettype() == ""
  local win = api.nvim_open_win(buf, true, {
    relative = float and "cursor" or "editor",
    row = float and 1 or 2,
    col = float and 0 or math.floor((vim.o.columns - width) / 2),
    width = width,
    height = 1,
    border = vim.o.winborder == "" and "rounded" or nil,
    title = " PR conversation ",
    title_pos = "center",
  })
  for name, value in pairs({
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
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  util.transient(win, function()
    if view and view.win == win then
      M.close()
    end
  end)
  view = {
    root = root,
    buf = buf,
    win = win,
    threads = vim.tbl_map(function(t)
      return t.id
    end, threads),
    pending = vim.tbl_map(function(c)
      return c.id
    end, pending),
  }
  render()
  local function map(lhs, fn, desc)
    vim.keymap.set("n", lhs, fn, { buf = buf, desc = "dev: " .. desc })
  end
  map("q", M.close, "close")
  map("<Esc>", M.close, "close")
  map("r", function()
    local t = region().thread
    if t then
      editor.open(reply_target(root, t))
    end
  end, "reply")
  map("R", function()
    local t = region().thread
    if t then
      resolve(root, t)
    end
  end, "resolve or unresolve the thread")
  map("i", function()
    local t = region().thread
    if not t then
      return util.notify("i adds a thread to the prompt: put the cursor on one")
    end
    local s = prs[root] or {}
    local block = { ("Review thread on `%s` of PR #%s:"):format(where(t), tostring(s.number or "?")), "" }
    for _, c in ipairs(t.comments or {}) do
      for n, line in ipairs(util.lines(c.body)) do
        block[#block + 1] = n == 1 and ("> **%s**: %s"):format(c.author, line) or "> " .. line
      end
      block[#block + 1] = ">"
    end
    block[#block] = ""
    M.close()
    require("dev").add_to_prompt(conn.home(root), block)
  end, "add the thread to the prompt")
  map("gx", function()
    local url = api.nvim_get_current_line():match("https?://%S+")
    local t = region().thread
    url = url or (t and t.comments and t.comments[1] and val(t.comments[1].url))
    if url then
      vim.ui.open(url)
    end
  end, "open in the browser")
  map("e", function()
    local c = region().pending
    if c then
      editor.open(edit_target(root, c))
    else
      util.notify("e edits a pending comment of yours: put the cursor on one")
    end
  end, "edit the pending comment")
  map("d", function()
    local c = region().pending
    if c then
      discard(root, c)
    else
      util.notify("d discards a pending comment of yours: put the cursor on one")
    end
  end, "discard the pending comment")
  map("S", function()
    local c = region().pending
    if not c then
      return util.notify("S sends a pending comment of yours now: put the cursor on one")
    end
    local question = ("dev: post your pending %s on %s on GitHub now, on its own?"):format(
      c.in_reply_to and "reply" or "comment",
      where(c)
    )
    util.confirm(question, "send now", function()
      send_now(root, c.id, function(err)
        if err then
          util.notify(err, vim.log.levels.ERROR)
        end
      end)
    end)
  end, "send the pending comment now, outside the review")
  return view
end

--- Opens the conversation on the cursor line of the current buffer.
function M.open_at_cursor()
  local buf = api.nvim_get_current_buf()
  local g = M.at(buf, api.nvim_win_get_cursor(0)[1])
  if not g then
    return util.notify("no thread on this line")
  end
  M.show((file_of(buf)), g.threads, g.pending)
end

--- `lines` in a GitHub suggestion block, its fence longer than any run of backticks in them.
local function suggestion(lines)
  local longest = 2
  for _, l in ipairs(lines) do
    for run in l:gmatch("`+") do
      longest = math.max(longest, #run)
    end
  end
  local fence = ("`"):rep(longest + 1)
  local out = { fence .. "suggestion" }
  vim.list_extend(out, lines)
  out[#out + 1] = fence
  return out
end

--- Opens the comment editor for lines `first`..`last` of the current buffer, once mapped to
--- the PR's HEAD: lines with uncommitted changes are not in it. With `suggest`, the editor
--- starts with a suggestion block holding the HEAD lines the comment spans, which a suggestion
--- replaces: exactly those, also when lines of HEAD were deleted in the buffer between them.
function M.comment(first, last, suggest)
  local buf = api.nvim_get_current_buf()
  local root, path = file_of(buf)
  if not root then
    return util.notify("comments go on lines of a file of a PR context")
  end
  if not require("dev.pr.context").number(root) then
    return util.notify("this branch has no PR yet: create it first (:DevPRCreate)")
  end
  head_text(root, path, function(head)
    if not head then
      return util.notify(path .. " is not in HEAD: comments go on lines of the PR's HEAD", vim.log.levels.WARN)
    end
    local back = vim.tbl_map(function(m)
      return { m[3], m[4], m[1], m[2] }
    end, moves_of(buf, root .. "\0" .. path, head))
    for l = first, last do
      local _, dirty = map_line(back, l)
      if dirty then
        return util.notify(
          ("line %d has uncommitted changes: comments go on lines of the PR's HEAD"):format(l),
          vim.log.levels.WARN
        )
      end
    end
    local line, start = map_line(back, last), map_line(back, first)
    start = start < line and start or nil
    local lines = start and ("%d-%d"):format(start, line) or tostring(line)
    local what = suggest and "suggestion" or "comment"
    local text, cursor
    if suggest then
      local block = suggestion(vim.list_slice(vim.split(head, "\n", { plain = true }), start or line, line))
      text, cursor = table.concat(block, "\n"), { 2, 0 }
    end
    editor.open({
      root = root,
      key = ("%s:%s:%s"):format(what, path, lines),
      title = ("%s on %s:%s"):format(what, path, lines),
      text = text,
      cursor = cursor,
      now = what,
      send = function(body, done, now)
        local params = { root = root, path = path, line = line, start_line = start, side = "RIGHT", body = body }
        conn.request(root, "dev/pr/comment", params, after(root, done, now), true)
      end,
    })
  end)
end

--- Opens the comment editor for lines `first`..`last` of `old`, the deleted lines of a hunk
--- (`{ root, path, start }`, `start` their first line in the PR's base).
local function comment_old(old, first, last)
  local line = old.start + last - 1
  local start = first < last and old.start + first - 1 or nil
  local lines = start and ("%d-%d"):format(start, line) or tostring(line)
  editor.open({
    root = old.root,
    key = ("comment:%s:old:%s"):format(old.path, lines),
    title = ("comment on %s:%s, deleted"):format(old.path, lines),
    now = "comment",
    send = function(body, done, now)
      local params = { root = old.root, path = old.path, line = line, start_line = start, side = "LEFT", body = body }
      conn.request(old.root, "dev/pr/comment", params, after(old.root, done, now), true)
    end,
  })
end

--- Shows the lines `old.lines` a hunk deleted in a float, the cursor in it: there the comment
--- keys take the line, or the lines selected, as lines of the PR's base.
local function show_old(old, filetype)
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  api.nvim_buf_set_lines(buf, 0, -1, false, old.lines)
  vim.bo[buf].modifiable = false
  local lang = vim.treesitter.language.get_lang(filetype)
  if lang then
    pcall(vim.treesitter.start, buf, lang)
  end
  local width = 20
  for _, l in ipairs(old.lines) do
    width = math.max(width, vim.fn.strdisplaywidth(l) + 1)
  end
  local last = old.start + #old.lines - 1
  local range = #old.lines > 1 and ("%d-%d"):format(old.start, last) or tostring(last)
  local win = api.nvim_open_win(buf, true, {
    relative = "cursor",
    row = 1,
    col = 0,
    width = math.min(width, vim.o.columns - 4),
    height = math.min(#old.lines, math.floor(vim.o.lines / 2)),
    border = vim.o.winborder == "" and "rounded" or nil,
    title = (" deleted · %s:%s "):format(old.path, range),
    title_pos = "center",
  })
  for name, value in pairs({ number = false, relativenumber = false, signcolumn = "no", winfixbuf = true }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  local function close()
    if api.nvim_win_is_valid(win) then
      api.nvim_win_close(win, true)
    end
  end
  util.transient(win)
  local function on(mode, lhs, fn, desc)
    vim.keymap.set(mode, lhs, fn, { buf = buf, nowait = true, desc = "dev: " .. desc })
  end
  on("n", "q", close, "close")
  on("n", "<Esc>", close, "close")
  for _, lhs in ipairs({ "<leader>aw", "c" }) do
    on("n", lhs, function()
      local row = api.nvim_win_get_cursor(win)[1]
      close()
      comment_old(old, row, row)
    end, "PR comment on the deleted line")
    on("x", lhs, function()
      local a, b = vim.fn.line("v"), vim.fn.line(".")
      api.nvim_feedkeys(vim.keycode("<Esc>"), "nx", false)
      close()
      comment_old(old, math.min(a, b), math.max(a, b))
    end, "PR comment on the deleted lines")
  end
end

--- Shows what the hunk of the PR on the cursor's line deleted, to comment on it: the cursor
--- cannot go on deleted lines where the diff draws them.
function M.old()
  local buf = api.nvim_get_current_buf()
  local root, path = file_of(buf)
  if not root then
    return util.notify("comments go on lines of a file of a PR context")
  end
  if not require("dev.pr.context").number(root) then
    return util.notify("this branch has no PR yet: create it first (:DevPRCreate)")
  end
  local row, filetype = api.nvim_win_get_cursor(0)[1], vim.bo[buf].filetype
  head_text(root, path, function(head)
    base_ref(root, function(base)
      if not (head and base) then
        return util.notify("the PR's diff of " .. path .. " is not known here", vim.log.levels.WARN)
      end
      local back = vim.tbl_map(function(m)
        return { m[3], m[4], m[1], m[2] }
      end, moves_of(buf, root .. "\0" .. path, head))
      local at = map_line(back, row)
      local args = { "diff", "--no-color", "--no-ext-diff", "-U0", base .. "...HEAD", "--", ":(top,literal)" .. path }
      util.git(root, args, function(out)
        local found, hunk
        for _, l in ipairs(vim.split(out or "", "\n", { plain = true })) do
          local a, b, bc = l:match("^@@ %-(%d+),?%d* %+(%d+),?(%d*) @@")
          if a then
            b, bc = tonumber(b), tonumber(bc) or 1
            -- A hunk that only deletes is drawn between the line it follows and the next.
            local here = bc > 0 and at >= b and at < b + bc or bc == 0 and (at == b or at == b + 1)
            hunk = { root = root, path = path, start = tonumber(a), lines = {} }
            found = found or here and hunk or nil
          elseif hunk and l:sub(1, 1) == "-" then
            hunk.lines[#hunk.lines + 1] = l:sub(2)
          end
        end
        if not (found and #found.lines > 0) then
          return util.notify("the PR deletes no line here")
        end
        show_old(found, filetype)
      end)
    end)
  end)
end

--- Opens file `path` of `root` in an editor window, with the cursor on the dot of thread `t`.
local function go_to(root, t)
  local panel = require("dev.panel")
  local win = panel.editor_win(api.nvim_get_current_win()) or panel.new_editor_win()
  api.nvim_set_current_win(win)
  -- Not `:edit`, which refuses the file when it is open with unsaved changes.
  local buf = vim.fn.bufadd(root .. "/" .. t.path)
  vim.bo[buf].buflisted = true
  api.nvim_win_set_buf(win, buf)
  M.place(buf, function()
    for id, g in pairs(groups[buf] or {}) do
      if vim.tbl_contains(g.threads, t) then
        local m = api.nvim_buf_get_extmark_by_id(buf, ns, id, {})
        if m[1] and api.nvim_get_current_buf() == buf then
          api.nvim_win_set_cursor(0, { m[1] + 1, 0 })
          M.show(root, g.threads, g.pending)
        end
        return
      end
    end
  end)
end

--- Goes to thread `id` of the PR of `root`: its line in its file, with its conversation open;
--- an outdated one opens its conversation alone. False when `root` has no such thread, as
--- when it is on another PR.
function M.go(root, id, cb)
  M.ensure(root, function(s)
    local found
    for _, t in ipairs(s.threads or {}) do
      if t.id == id then
        found = t
      end
    end
    if not found then
      return cb(false)
    end
    cb(true)
    if val(found.outdated) or not tonumber(val(found.line)) then
      return M.show(root, { found }, {})
    end
    go_to(root, found)
  end)
end

--- Lists every thread of the PR of the current context to jump to; an outdated one opens its
--- conversation.
function M.list()
  local c = require("dev.pr.context").current()
  if not (c and c.number) then
    return util.notify(c and "this branch has no PR yet: no thread" or "not in a PR context: pick one with :DevPR")
  end
  local root = c.path
  M.ensure(root, function(s)
    if not s.threads then
      return util.notify("no PR threads here" .. (s.error and ": " .. s.error or ""))
    end
    if #s.threads == 0 then
      return util.notify(("PR #%s has no review thread"):format(tostring(s.number or "?")))
    end
    local sorted = vim.list_slice(s.threads)
    table.sort(sorted, function(a, b)
      if a.path ~= b.path then
        return a.path < b.path
      end
      return (tonumber(val(a.line)) or 0) < (tonumber(val(b.line)) or 0)
    end)
    require("dev.permission").select(sorted, {
      prompt = ("dev PR #%s threads> "):format(tostring(s.number or "?")),
      kind = "dev.pr.threads",
      format_item = function(t)
        local states = { t.resolved and "resolved" or "unresolved" }
        if val(t.outdated) then
          states[#states + 1] = "outdated"
        end
        local first = t.comments and t.comments[1]
        return ("%s %s  %s  [%s]"):format(
          t.resolved and "○" or "●",
          where(t),
          first and util.first_line(first.body) or "",
          table.concat(states, ", ")
        )
      end,
    }, function(t)
      if not t then
        return
      end
      if val(t.outdated) or not tonumber(val(t.line)) then
        return M.show(root, { t }, {})
      end
      go_to(root, t)
    end)
  end)
end

--- Fetches the threads of the PR contexts whose files are loaded and that were never fetched:
--- for buffers read before the daemon's list of contexts came.
function M.contexts_known()
  for _, buf in ipairs(api.nvim_list_bufs()) do
    local root = api.nvim_buf_is_loaded(buf) and file_of(buf)
    if root and not prs[root] and require("dev.pr.context").number(root) then
      M.fetch(root, false)
    end
  end
end

function M.setup(group)
  api.nvim_create_autocmd({ "BufWinEnter", "BufReadPost" }, {
    group = group,
    callback = function(ev)
      local root = file_of(ev.buf)
      if not root then
        return
      end
      local s = prs[root]
      if s and s.gen > 0 and (ev.event == "BufReadPost" or drawn[ev.buf] ~= s.gen) then
        M.place(ev.buf)
      elseif not s and require("dev.pr.context").number(root) then
        M.fetch(root, false)
      end
    end,
  })
  api.nvim_create_autocmd("BufWipeout", {
    group = group,
    callback = function(ev)
      groups[ev.buf], diffs[ev.buf], drawn[ev.buf] = nil, nil, nil
    end,
  })
end

return M
