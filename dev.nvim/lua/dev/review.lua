local api = vim.api
local conn = require("dev.client")

local M = {}

--- Files above this size are not reported to the daemon on save.
M.MAX_SAVED = 1024 * 1024

local ns = api.nvim_create_namespace("dev.review")
local pos_ns = api.nvim_create_namespace("dev.review.pos")

--- The review of one root: `{ root, files?, entries?, total, gen, cbs, loading?, again?, pos?,
--- n?, walking? }`. `files` are those of `dev/review` with their `dev/reviewFile` content:
--- `{ path, status, skipped?, before, before_nl, after?, origins, ranges, cur?, hunks, ... }`,
--- `cur` being the text the hunks were computed against (the buffer's, else the file's on disk).
--- `entries` is the flat list of hunks (`{ file, fi, hunk, start, n }`) and of the files passed
--- with a message (`{ file, fi, start = 0, skipped }`). `pos` is where the last jump went:
--- `{ fi, start, buf, mark, row }`, the mark following the edits above it. `gen` counts the
--- approvals, so that a fetch started before one does not undo it.
local review

--- The header shown by the last jump: `{ buf, row, text, autocmds }`; the inline diff:
--- `{ buf, entry, anchor, above, lines, rows }`; the buffers they were drawn in.
local header, shown
local drawn = {}

function M.highlights()
  local links = {
    DevReviewHeader = "DiagnosticWarn",
    DevReviewAdd = "DiffAdd",
    DevReviewDelete = "DiffDelete",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local function lines_of(text)
  text = conn.val(text) or ""
  local lines = vim.split(text, "\n", { plain = true })
  if lines[#lines] == "" then
    lines[#lines] = nil
  end
  return lines, text == "" or text:sub(-1) == "\n"
end

local function joined(lines)
  return #lines == 0 and "" or table.concat(lines, "\n") .. "\n"
end

local function diff(a, b)
  return vim.text.diff(joined(a), joined(b), { result_type = "indices" })
end

local function notify(msg)
  vim.notify("dev: " .. msg)
end

local function abs(path)
  return review.root .. "/" .. path
end

local function draw()
  for buf in pairs(drawn) do
    if api.nvim_buf_is_valid(buf) then
      api.nvim_buf_clear_namespace(buf, ns, 0, -1)
    end
  end
  drawn = {}
  if header then
    api.nvim_buf_set_extmark(header.buf, ns, header.row - 1, 0, {
      virt_text = { { header.text, "DevReviewHeader" } },
      virt_text_pos = "eol",
    })
    drawn[header.buf] = true
  end
  if shown then
    if #shown.lines > 0 then
      api.nvim_buf_set_extmark(
        shown.buf,
        ns,
        shown.anchor - 1,
        0,
        { virt_lines = shown.lines, virt_lines_above = shown.above }
      )
    end
    for _, row in ipairs(shown.rows) do
      api.nvim_buf_set_extmark(shown.buf, ns, row - 1, 0, { line_hl_group = "DevReviewAdd" })
    end
    drawn[shown.buf] = true
  end
end

--- Scrolls the virtual lines of `s` above the first line into view when that line is at the top.
local function reveal(s)
  if s.above and s.anchor == 1 and api.nvim_get_current_buf() == s.buf and vim.fn.line("w0") == 1 then
    vim.fn.winrestview({ topline = 1, topfill = api.nvim_win_get_height(0) })
  end
end

local function clear_header()
  if not header then
    return
  end
  for _, id in ipairs(header.autocmds) do
    pcall(api.nvim_del_autocmd, id)
  end
  header = nil
  draw()
end

local function clear_diff()
  shown = nil
  draw()
end

local function redraw_indicator()
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
end

local walk_autocmd

--- Starts or stops showing the position in the review instead of the number of changes.
local function walk(on)
  if review.walking == on then
    return
  end
  review.walking = on
  if walk_autocmd then
    api.nvim_del_autocmd(walk_autocmd)
    walk_autocmd = nil
  end
  if on then
    -- Walking ends in a file buffer the review does not list.
    walk_autocmd = api.nvim_create_autocmd("BufEnter", {
      callback = function(ev)
        if not (review and conn.is_file_buf(ev.buf)) then
          return
        end
        local name = vim.fs.normalize(api.nvim_buf_get_name(ev.buf))
        for _, f in ipairs(review.files or {}) do
          if abs(f.path) == name then
            return
          end
        end
        walk(false)
      end,
    })
  end
  redraw_indicator()
end

--- Line `l` of a file's `after` text in the buffer as it is now, given `moves`, the indices of
--- `vim.text.diff(after, now)`; also whether that line was changed since, in which case the
--- line is where its replacement starts.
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

--- The 1-based lines of hunk `h` in a text of `count` lines: `first`, `last`, and the line the
--- removed lines go above (below, past the end).
local function span(h, count)
  local b, bc = h[3], h[4]
  if bc > 0 then
    return b, b + bc - 1, b, true
  end
  if b + 1 > count then
    local last = math.max(1, count)
    return last, last, last, false
  end
  return b + 1, b + 1, b + 1, true
end

--- Normalized names of the loaded buffers, to their number.
local function loaded_bufs()
  local out = {}
  for _, b in ipairs(api.nvim_list_bufs()) do
    if api.nvim_buf_is_loaded(b) and vim.bo[b].buftype == "" then
      local name = api.nvim_buf_get_name(b)
      if name ~= "" then
        out[vim.fs.normalize(name)] = b
      end
    end
  end
  return out
end

local function read(path)
  local f = io.open(path, "rb")
  if not f then
    return nil
  end
  local text = f:read("*a")
  f:close()
  return text
end

--- The hunks of the review, recomputed for the files whose buffer changed since.
local function entries_of(r)
  local bufs = loaded_bufs()
  local changed = r.entries == nil
  for _, f in ipairs(r.files) do
    if f.before then
      local buf = bufs[r.root .. "/" .. f.path]
      local tick = buf and api.nvim_buf_get_changedtick(buf)
      if f.buf ~= buf or f.tick ~= tick or not f.hunks then
        f.buf, f.tick, f.moves = buf, tick, nil
        if buf then
          f.cur = api.nvim_buf_get_lines(buf, 0, -1, false)
          -- An empty buffer has one empty line.
          if #f.cur == 1 and f.cur[1] == "" then
            f.cur = {}
          end
          f.cur_nl = vim.bo[buf].fixeol or vim.bo[buf].eol
        else
          if f.disk == nil then
            local text = read(r.root .. "/" .. f.path)
            if text then
              f.disk, f.disk_nl = lines_of(text)
            else
              f.disk = f.status == "D" and {} or false
            end
          end
          f.cur, f.cur_nl = f.disk or nil, f.disk_nl
        end
        f.hunks = f.cur and diff(f.before, f.cur) or {}
        changed = true
      end
    end
  end
  if changed then
    local entries, n = {}, 0
    for fi, f in ipairs(r.files) do
      if f.skipped then
        entries[#entries + 1] = { file = f, fi = fi, start = 0, skipped = f.skipped }
      elseif not f.cur then
        entries[#entries + 1] = { file = f, fi = fi, start = 0, skipped = "the file no longer exists" }
      else
        for _, h in ipairs(f.hunks) do
          n = n + 1
          entries[#entries + 1] = { file = f, fi = fi, hunk = h, start = h[4] > 0 and h[3] or h[3] + 1, n = n }
        end
      end
    end
    r.entries, r.total = entries, n
  end
  return r.entries
end

--- `vim.text.diff(file.after, file.cur)`, for as long as `cur` stays the same.
local function moves_of(f)
  if not f.moves then
    f.moves = diff(f.after or {}, f.cur)
  end
  return f.moves
end

--- Indices into `f.origins` of the change sets that last touched the lines hunk `h` added,
--- latest first; none for a pure deletion.
local function origins_of(f, h)
  if #f.ranges == 0 then
    return {}
  end
  local moves = moves_of(f)
  local b, bc = h[3], h[4]
  local seen, out = {}, {}
  for _, r in ipairs(f.ranges) do
    local start, count, o = tonumber(r.start), tonumber(r.count), tonumber(r.origin)
    if start and count and o and f.origins[o + 1] and not seen[o + 1] then
      local first, last = map_line(moves, start), map_line(moves, start + count - 1)
      if bc > 0 and first <= b + bc - 1 and last >= b then
        seen[o + 1] = true
        out[#out + 1] = o + 1
      end
    end
  end
  -- No time to go by: the user's own edits come last, then the later turns.
  local function rank(i)
    local o = f.origins[i]
    return o.author == "user" and math.huge or tonumber(conn.val(o.turn)) or -1
  end
  table.sort(out, function(x, y)
    local rx, ry = rank(x), rank(y)
    return rx > ry or rx == ry and x > y
  end)
  return out
end

--- Who made origin `o`, and why: `Claude Code · fix the red line`, `you`.
local function origin_label(o)
  if o.author == "user" then
    return "you"
  end
  local name = conn.val(o.agent) or require("dev.input").agent_name(review.root)
  local title = conn.val(o.title) and vim.trim(vim.split(o.title, "\n", { plain = true })[1])
  return title and title ~= "" and name .. " · " .. title or name
end

local function entry_label(e)
  local o = origins_of(e.file, e.hunk)[1]
  return o and origin_label(e.file.origins[o])
end

--- The editor window to show a review file in: the current one unless it belongs to the panel.
local function target_win()
  local panel = require("dev.panel")
  local cur = api.nvim_get_current_win()
  local win = panel.owns(cur) and panel.editor_win(vim.fn.win_getid(vim.fn.winnr("#"))) or panel.editor_win(cur)
  if not win then
    vim.cmd("topleft split")
    win = api.nvim_get_current_win()
  end
  return win
end

--- Remembers `e`, shown in `buf`, as the place the walk is at.
local function set_pos(e, buf)
  local row = math.max(0, math.min(e.start, api.nvim_buf_line_count(buf)) - 1)
  local old = review.pos
  if old and old.buf ~= buf and api.nvim_buf_is_valid(old.buf) then
    api.nvim_buf_clear_namespace(old.buf, pos_ns, 0, -1)
  end
  local mark = api.nvim_buf_set_extmark(buf, pos_ns, row, 0, { id = old and old.buf == buf and old.mark or nil })
  review.pos = { fi = e.fi, start = e.start, buf = buf, mark = mark, row = row }
end

--- The file index and start line of the place the walk is at, as the buffer is now.
local function position()
  local p = review.pos
  if not p then
    return nil
  end
  local start = p.start
  if api.nvim_buf_is_valid(p.buf) then
    local m = api.nvim_buf_get_extmark_by_id(p.buf, pos_ns, p.mark, {})
    if m[1] then
      start = start + m[1] - p.row
    end
  end
  return p.fi, start
end

local function jump(i)
  local e = review.entries[i]
  clear_header()
  clear_diff()
  local win = target_win()
  api.nvim_set_current_win(win)
  local buf = vim.fn.bufadd(abs(e.file.path))
  vim.bo[buf].buflisted = true
  if api.nvim_win_get_buf(win) ~= buf then
    api.nvim_win_set_buf(win, buf)
    -- Loaded from the file on disk: the same hunks, now from the buffer.
    local entries = entries_of(review)
    e = entries[i] and entries[i].fi == e.fi and entries[i] or e
  end
  local first, last, anchor = span(e.hunk, api.nvim_buf_line_count(buf))
  api.nvim_win_set_cursor(win, { first, 0 })
  set_pos(e, buf)
  review.n = e.n
  local text = ("review %d/%d"):format(e.n, review.total)
  local label = entry_label(e)
  if label then
    text = text .. " · " .. label
  end
  local autocmds = {}
  autocmds[1] = api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      local row = api.nvim_win_get_cursor(0)[1]
      if row < first or row > last then
        clear_header()
      end
    end,
  })
  autocmds[2] = api.nvim_create_autocmd({ "BufLeave", "WinLeave" }, { buf = buf, callback = clear_header })
  header = { buf = buf, row = anchor, text = text, autocmds = autocmds }
  draw()
  if review.walking then
    redraw_indicator()
  else
    walk(true)
  end
end

--- Moves `dir` (1 or -1) hunks from the place the walk is at, passing skipped and missing files
--- with a message. Past the end, says so and starts over from the other end on the next move.
local function step(dir)
  local entries = review.entries
  local fi, start = position()
  local i
  if dir > 0 then
    i = 1
    while fi and entries[i] and (entries[i].fi < fi or entries[i].fi == fi and entries[i].start <= start) do
      i = i + 1
    end
  else
    i = #entries
    while fi and entries[i] and (entries[i].fi > fi or entries[i].fi == fi and entries[i].start >= start) do
      i = i - 1
    end
  end
  while entries[i] do
    local e = entries[i]
    if e.hunk then
      return jump(i)
    end
    notify(("skipped %s (%s)"):format(e.file.path, e.skipped))
    i = i + dir
  end
  clear_header()
  if review.pos and api.nvim_buf_is_valid(review.pos.buf) then
    api.nvim_buf_clear_namespace(review.pos.buf, pos_ns, 0, -1)
  end
  review.pos = nil
  walk(false)
  if review.total == 0 then
    notify("nothing to review")
  else
    notify(("review: %s of the changes (%d left)"):format(dir > 0 and "end" or "start", review.total))
  end
end

local function state(root)
  if not (review and review.root == root) then
    clear_header()
    clear_diff()
    if walk_autocmd then
      api.nvim_del_autocmd(walk_autocmd)
      walk_autocmd = nil
    end
    review = { root = root, gen = 0, total = 0, cbs = {} }
  end
  return review
end

local fetch

--- Takes the files of a fetch (nil when it failed or an approval came after it started), then
--- runs what waited for them.
local function fetched(r, files)
  r.loading = false
  if r.again then
    return fetch(r)
  end
  if files then
    r.files, r.entries = files, nil
  elseif not r.files then
    r.cbs = {}
    return
  end
  -- A hidden buffer misses what changed on disk: a plain `:checktime` does not read it again.
  local bufs = loaded_bufs()
  for _, f in ipairs(r.files) do
    local buf = bufs[r.root .. "/" .. f.path]
    if buf and not vim.bo[buf].modified then
      pcall(vim.cmd.checktime, buf)
    end
  end
  entries_of(r)
  if r.walking then
    local fi, start = position()
    r.n = nil
    for _, e in ipairs(r.entries) do
      if e.hunk and e.fi == fi and e.start == start then
        r.n = e.n
      end
    end
    if r.total == 0 then
      walk(false)
    else
      redraw_indicator()
    end
  end
  local cbs = r.cbs
  r.cbs = {}
  for _, cb in ipairs(cbs) do
    cb()
  end
end

--- Fetches the net diff of the review and the content of its files.
function fetch(r)
  r.loading, r.again = true, false
  local gen = r.gen
  conn.request(r.root, "dev/review", { root = r.root }, function(err, res)
    if review ~= r then
      return
    end
    if err or not res then
      return fetched(r, nil)
    end
    local files, pending = {}, 1
    local function done()
      pending = pending - 1
      if pending == 0 and review == r then
        fetched(r, gen == r.gen and files or nil)
      end
    end
    for i, item in ipairs(conn.val(res.files) or {}) do
      local f = { path = item.path, status = item.status, skipped = conn.val(item.skipped) }
      files[i] = f
      if not f.skipped then
        pending = pending + 1
        conn.request(r.root, "dev/reviewFile", { root = r.root, path = item.path }, function(ferr, fres)
          if ferr or not fres then
            f.skipped = ferr and ferr.message or "unavailable"
          elseif conn.val(fres.skipped) then
            f.skipped = fres.skipped
          else
            f.before, f.before_nl = lines_of(fres.before)
            f.after = conn.val(fres.after) and lines_of(fres.after) or nil
            f.origins = conn.val(fres.origins) or {}
            f.ranges = conn.val(fres.lines) or {}
          end
          done()
        end)
      end
    end
    done()
  end)
end

--- Runs `cb` once the review of the current root is loaded, loading it if needed; at once on
--- the list there is while it is fetched again.
local function with_review(cb)
  local r = state(conn.root())
  if r.files then
    return cb()
  end
  r.cbs[#r.cbs + 1] = cb
  if not r.loading then
    fetch(r)
  end
end

--- Fetches the review of `root` again if it was loaded: its turn ended, a file was saved,
--- something was approved, or the daemon's count changed.
function M.refresh(root)
  local r = review
  if not (r and r.root == root and (r.files or r.loading)) then
    return
  end
  if r.loading then
    r.again = true
  else
    fetch(r)
  end
end

--- Goes to the next (`dir` = 1) or previous (-1) hunk of the review of the current root, or to
--- its hunk number `nth` when given.
function M.go(dir, nth)
  with_review(function()
    entries_of(review)
    if review.total == 0 then
      walk(false)
      return notify("nothing to review")
    end
    if nth and nth > 0 then
      nth = math.min(nth, review.total)
      for i, e in ipairs(review.entries) do
        if e.n == nth then
          return jump(i)
        end
      end
    end
    step(dir)
  end)
end

--- The review hunk under the cursor of the current window, if any.
function M.hunk_at_cursor()
  if not (review and review.files) then
    return nil
  end
  local buf = api.nvim_get_current_buf()
  local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
  local row = api.nvim_win_get_cursor(0)[1]
  local count = api.nvim_buf_line_count(buf)
  for _, e in ipairs(entries_of(review)) do
    if e.hunk and abs(e.file.path) == name then
      local first, last = span(e.hunk, count)
      if row >= first and row <= last then
        return e
      end
    end
  end
end

--- The hunk the walk is at, if it is still there.
local function current_entry()
  local fi, start = position()
  for _, e in ipairs(review and review.files and entries_of(review) or {}) do
    if e.hunk and e.fi == fi and e.start == start then
      return e
    end
  end
end

--- Shows or hides the inline diff of the review hunk under the cursor, else of the current one.
function M.toggle_diff()
  local entry = M.hunk_at_cursor() or current_entry()
  if not entry then
    notify("no review hunk here")
    return
  end
  if shown and shown.entry.file == entry.file and shown.entry.start == entry.start then
    clear_diff()
    return
  end
  local buf = entry.file.buf
  if not buf then
    return
  end
  local a, ac, b, bc = unpack(entry.hunk)
  local _, _, anchor, above = span(entry.hunk, api.nvim_buf_line_count(buf))
  local width = vim.o.columns
  local lines, rows = {}, {}
  for l = a, a + ac - 1 do
    local text = entry.file.before[l]:gsub("\t", (" "):rep(vim.bo[buf].tabstop))
    lines[#lines + 1] = { { text .. (" "):rep(width - api.nvim_strwidth(text)), "DevReviewDelete" } }
  end
  for l = b, b + bc - 1 do
    rows[#rows + 1] = l
  end
  shown = { buf = buf, entry = entry, anchor = anchor, above = above, lines = lines, rows = rows }
  draw()
  reveal(shown)
end

--- The text of `lines` as a file ends, with `nl` telling whether it ends with a newline.
local function content(lines, nl)
  return #lines == 0 and "" or table.concat(lines, "\n") .. (nl and "\n" or "")
end

--- `f.before` with `hunks` (some of `f.hunks`, in order) applied, as text.
local function apply(f, hunks)
  local out, i, nl = {}, 1, f.before_nl
  for _, h in ipairs(hunks) do
    local a, ac, b, bc = unpack(h)
    local upto = ac > 0 and a - 1 or a
    for l = i, upto do
      out[#out + 1] = f.before[l]
    end
    for l = b, b + bc - 1 do
      out[#out + 1] = f.cur[l]
    end
    i = upto + ac + 1
    if i > #f.before then
      nl = f.cur_nl
    end
  end
  for l = i, #f.before do
    out[#out + 1] = f.before[l]
  end
  return out, content(out, nl), nl
end

local function count_text(n)
  return ("%d change%s to review"):format(n, n == 1 and "" or "s")
end

--- Sends `params` to `dev/approve`, then fetches the review again.
local function send_approval(r, params)
  r.gen = r.gen + 1
  params.root = r.root
  conn.request(r.root, "dev/approve", params, function(err, res)
    local left = not err and res and tonumber(conn.val(res.hunks))
    if left then
      conn.state(r.root).review = left
      redraw_indicator()
    end
    M.refresh(r.root)
  end)
end

--- Approves the hunks of `f` in `picked` (entries), as the buffer has them, then goes to the
--- next hunk after them.
local function approve_entries(f, picked)
  local lines, text, nl = apply(
    f,
    vim.tbl_map(function(e)
      return e.hunk
    end, picked)
  )
  send_approval(review, { files = { { path = f.path, content = text } } })
  local last = picked[#picked]
  set_pos(last, f.buf)
  f.before, f.before_nl = lines, nl
  f.hunks = nil
  review.entries = nil
  entries_of(review)
  if review.total == 0 then
    clear_header()
    walk(false)
    return notify("review done")
  end
  step(1)
end

--- Approves the review hunk under the cursor, or those intersecting lines `first`..`last` of
--- the current buffer when given.
function M.approve(first, last)
  if not (review and review.files) then
    return notify("no review hunk here")
  end
  local picked = {}
  if first then
    local name = vim.fs.normalize(api.nvim_buf_get_name(0))
    local count = api.nvim_buf_line_count(0)
    for _, e in ipairs(entries_of(review)) do
      if e.hunk and abs(e.file.path) == name then
        local a, b = span(e.hunk, count)
        if a <= last and b >= first then
          picked[#picked + 1] = e
        end
      end
    end
  else
    picked[1] = M.hunk_at_cursor()
  end
  if #picked == 0 then
    return notify("no review hunk here")
  end
  approve_entries(picked[1].file, picked)
end

--- Approves every hunk of the file of the current buffer: its text, or its removal.
function M.approve_file()
  with_review(function()
    local name = vim.fs.normalize(api.nvim_buf_get_name(0))
    entries_of(review)
    local f = vim.iter(review.files):find(function(x)
      return abs(x.path) == name
    end)
    if not (f and f.cur and not f.skipped) then
      return notify("nothing to review in this file")
    end
    local gone = #f.cur == 0 and not vim.uv.fs_stat(name)
    send_approval(review, { files = { { path = f.path, content = gone and vim.NIL or content(f.cur, f.cur_nl) } } })
    f.before, f.before_nl = f.cur, f.cur_nl
    f.hunks = nil
    review.entries = nil
    entries_of(review)
    clear_header()
    clear_diff()
    if review.total == 0 then
      walk(false)
      notify("review done")
    end
  end)
end

--- Approves the whole working tree of the current root, once confirmed.
function M.approve_all()
  local root = conn.root()
  local n = conn.states[root] and conn.states[root].review
  local question = n and ("dev: approve all %s?"):format(count_text(n):gsub(" to review$", "")) or "dev: approve all?"
  require("dev.permission").select({ "yes", "no" }, { prompt = question, kind = "dev.confirm" }, function(choice)
    if choice ~= "yes" then
      return
    end
    local r = state(root)
    clear_header()
    clear_diff()
    r.files, r.entries, r.total = r.files and {}, nil, 0
    walk(false)
    send_approval(r, { all = true })
    notify("review done")
  end)
end

--- Picks a hunk of the review in a list and goes to it.
function M.list()
  with_review(function()
    local items = vim.tbl_filter(function(e)
      return e.hunk ~= nil
    end, entries_of(review))
    if #items == 0 then
      return notify("nothing to review")
    end
    local width = #tostring(review.total)
    require("dev.permission").select(items, {
      prompt = "dev review",
      kind = "dev.review",
      format_item = function(e)
        local f = e.file
        local line = math.max(1, math.min(e.start, #f.cur))
        local text = ("%" .. width .. "d  %s:%d  +%d -%d"):format(e.n, f.path, line, e.hunk[4], e.hunk[2])
        local label = entry_label(e)
        return label and text .. "  " .. label or text
      end,
    }, function(choice)
      if choice then
        for i, e in ipairs(review.entries) do
          if e.file == choice.file and e.hunk == choice.hunk then
            return jump(i)
          end
        end
      end
    end)
  end)
end

--- The origin `origin` goes to next, by hunk: `{ file, start, i }`.
local cycle

--- Puts the cursor of the transcript on the prompt of the turn that made the review hunk under
--- the cursor (else the current one); again on the same hunk, on the one of its next origin.
function M.origin()
  local e = M.hunk_at_cursor() or current_entry()
  if not e then
    return notify("no review hunk here")
  end
  local list = origins_of(e.file, e.hunk)
  if #list == 0 then
    return notify("review: no known origin for this change")
  end
  local i = 1
  if cycle and cycle.file == e.file and cycle.start == e.start then
    i = cycle.i % #list + 1
  end
  cycle = { file = e.file, start = e.start, i = i }
  local o = e.file.origins[list[i]]
  if o.author == "user" then
    return notify("review: this change is your own edit")
  end
  local turn = tonumber(conn.val(o.turn))
  local root = review.root
  local row = turn and require("dev.activity").prompt_row(root, turn)
  if not row then
    return notify(("review: turn %s is no longer in the transcript"):format(turn or "?"))
  end
  local panel = require("dev.panel")
  panel.open(root)
  local win = panel.conv_of(panel.input_win())
  api.nvim_set_current_win(win)
  vim.cmd("normal! m'")
  api.nvim_win_set_cursor(win, { row, 0 })
  vim.cmd("normal! zt")
end

--- What the bar and the statusline say about the review of `root`: the place in the walk, else
--- the number of changes waiting; nil when none waits.
function M.indicator(root)
  local r = review
  if r and r.root == root and r.walking and r.n then
    return ("review %d/%d"):format(r.n, r.total)
  end
  local n = conn.states[root] and conn.states[root].review
  return n and n > 0 and count_text(n) or nil
end

--- `entry` as a unified diff with up to 3 lines of context that stay clear of its neighbours.
function M.patch(entry)
  local a, ac, b, bc = unpack(entry.hunk)
  local cur = entry.file.cur
  local hunks = entry.file.hunks
  local idx = 1
  while hunks[idx] ~= entry.hunk do
    idx = idx + 1
  end
  local p = bc > 0 and b or b + 1
  local prev, nxt = hunks[idx - 1], hunks[idx + 1]
  local floor = prev and (prev[4] > 0 and prev[3] + prev[4] - 1 or prev[3]) or 0
  local ceil = nxt and (nxt[4] > 0 and nxt[3] or nxt[3] + 1) or #cur + 1
  local pre = math.max(0, math.min(3, p - 1 - floor))
  local post = math.max(0, math.min(3, ceil - (p + bc)))
  local q = ac > 0 and a or a + 1
  local function range(start, n)
    return n == 0 and ("%d,0"):format(start - 1) or ("%d,%d"):format(start, n)
  end
  local path = entry.file.path
  local out = {
    "--- a/" .. path,
    "+++ b/" .. path,
    ("@@ -%s +%s @@"):format(range(q - pre, pre + ac + post), range(p - pre, pre + bc + post)),
  }
  for l = p - pre, p - 1 do
    out[#out + 1] = " " .. cur[l]
  end
  for l = a, a + ac - 1 do
    out[#out + 1] = "-" .. entry.file.before[l]
  end
  for l = b, b + bc - 1 do
    out[#out + 1] = "+" .. cur[l]
  end
  for l = p + bc, p + bc + post - 1 do
    out[#out + 1] = " " .. cur[l]
  end
  return out
end

--- Before-write content of the files being saved while their root's turn runs, by buffer.
local saving = {}

local function working(root)
  local st = conn.states[root]
  return st and st.session and st.session.state == "working"
end

--- Reports saves of files under a root whose turn is running to the daemon (`dev/saved`), so
--- that it can tell the user's edits from the agent's, and fetches a loaded review again after
--- a save. Never fails a save.
function M.setup(group)
  api.nvim_create_autocmd("BufWritePre", {
    group = group,
    callback = function(ev)
      saving[ev.buf] = nil
      pcall(function()
        if not conn.is_file_buf(ev.buf) then
          return
        end
        local path = vim.fs.normalize(vim.fn.fnamemodify(ev.match, ":p"))
        local root = conn.root(ev.buf)
        if not (conn.under(root, path) and working(root)) then
          return
        end
        local stat = vim.uv.fs_stat(path)
        if stat and stat.size > M.MAX_SAVED then
          return
        end
        local before = vim.NIL
        if stat then
          local f = assert(io.open(path, "rb"))
          before = f:read("*a")
          f:close()
        end
        saving[ev.buf] = { root = root, path = path, before = before }
      end)
    end,
  })
  api.nvim_create_autocmd("BufWritePost", {
    group = group,
    callback = function(ev)
      local s = saving[ev.buf]
      saving[ev.buf] = nil
      if s then
        pcall(conn.request, s.root, "dev/saved", { root = s.root, path = s.path, before = s.before }, nil, true)
      end
      if review and conn.is_file_buf(ev.buf) then
        M.refresh(conn.root(ev.buf))
      end
    end,
  })
end

return M
