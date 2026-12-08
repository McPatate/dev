local api = vim.api
local conn = require("dev.client")

local M = {}

--- Files above this size are not reported to the daemon on save.
M.MAX_SAVED = 1024 * 1024

local ns = api.nvim_create_namespace("dev.review")
local pos_ns = api.nvim_create_namespace("dev.review.pos")

--- The review of one root: `{ root, files?, entries?, total, gen, cbs, loading?, again?, pos?,
--- n?, walk?, inside? }`. `files` are those of `dev/review` with their `dev/reviewFile` content:
--- `{ path, status, skipped?, before, before_nl, after?, origins, ranges, cur?, hunks, ... }`,
--- `cur` being the text the hunks were computed against (the buffer's, else the file's on disk).
--- `entries` is the flat list of hunks (`{ file, fi, hunk, start, n, k }`, `k` its place in its
--- file) and of the files passed with a message (`{ file, fi, start = 0, skipped }`); `left` the
--- number of files. `walk` numbers the files (see `sync_walk`), `n` the one it went to last.
--- `pos` is where the last jump went:
--- `{ fi, start, buf, mark, row }`, the mark following the edits above it. `gen` counts the
--- approvals, so that a fetch started before one does not undo it.
local review

--- The header shown by the last jump: `{ buf, row, text, autocmds }`; the inline diffs:
--- `{ buf, entry, anchor, above, lines, rows, mark, tick }[]`, `mark` following the hunk's place
--- in `diff_ns` and `tick` the buffer's when they were made; the buffers whose every hunk shows
--- its diff, as keys (`true`, or `"walk"` when the walk asked for it); the buffers they were
--- drawn in.
local header
local diffs, every = {}, {}
local drawn = {}
local diff_ns = api.nvim_create_namespace("dev.review.diff")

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

--- As git does by default: else the hunks around blank lines start a line off from the daemon's.
local function diff(a, b)
  return vim.text.diff(joined(a), joined(b), { result_type = "indices", indent_heuristic = true })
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
  for _, d in ipairs(diffs) do
    if #d.lines > 0 then
      api.nvim_buf_set_extmark(d.buf, ns, d.anchor - 1, 0, { virt_lines = d.lines, virt_lines_above = d.above })
    end
    for _, row in ipairs(d.rows) do
      api.nvim_buf_set_extmark(d.buf, ns, row - 1, 0, { line_hl_group = "DevReviewAdd" })
    end
    drawn[d.buf] = true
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

--- Hides the inline diffs, but those of the buffers that show every hunk's when `keep_every`.
local function clear_diff(keep_every)
  local kept = {}
  for _, d in ipairs(diffs) do
    if keep_every and every[d.buf] then
      kept[#kept + 1] = d
    elseif api.nvim_buf_is_valid(d.buf) then
      api.nvim_buf_del_extmark(d.buf, diff_ns, d.mark)
    end
  end
  diffs = kept
  if not keep_every then
    every = {}
  end
  draw()
end

local function redraw_indicator()
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
end

--- Ends the walk: the next one numbers the hunks as they are then.
local function end_walk()
  review.walk, review.n = nil, nil
  for buf, how in pairs(every) do
    if how == "walk" then
      every[buf] = nil
    end
  end
  clear_diff(true)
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

--- The files of review `r` with hunks to review, in order.
local function changed_files(r)
  return vim.tbl_filter(function(f)
    return not f.skipped and f.cur ~= nil and f.hunks ~= nil and #f.hunks > 0
  end, r.files)
end

--- Brings the walk of review `r` up to date with its files: `{ slots, by_path, total, unseen }`.
--- Each file keeps the number (`slots[n]`, `{ n, path, done?, new?, seen? }`) it got when the
--- walk started, also once approved or no longer changed (`done`); a file that starts changing
--- during the walk, or again once approved, gets a new number after the highest one.
local function sync_walk(r)
  local w = r.walk
  local live = {}
  for _, f in ipairs(changed_files(r)) do
    live[f.path] = true
    local slot = w.by_path[f.path]
    if not slot or slot.done then
      w.total = w.total + 1
      slot = { n = w.total, path = f.path, new = true }
      w.slots[w.total], w.by_path[f.path] = slot, slot
    end
  end
  w.unseen = 0
  for _, slot in ipairs(w.slots) do
    if not slot.done and not live[slot.path] then
      slot.done = "gone"
    end
    w.unseen = w.unseen + ((slot.new and not slot.seen and not slot.done) and 1 or 0)
  end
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
        for k, h in ipairs(f.hunks) do
          n = n + 1
          entries[#entries + 1] = { file = f, fi = fi, hunk = h, start = h[4] > 0 and h[3] or h[3] + 1, n = n, k = k }
        end
      end
    end
    r.entries, r.total = entries, n
    r.left = #vim.tbl_filter(function(e)
      return e.skipped or e.k == 1
    end, entries)
    if r.walk then
      sync_walk(r)
    end
  end
  return r.entries
end

--- Starts a walk of review `r` numbering its files as they are now, unless one runs; tells of
--- the files it cannot show.
local function start_walk(r)
  if r.walk then
    return
  end
  entries_of(r)
  r.walk = { slots = {}, by_path = {}, total = 0, unseen = 0 }
  for _, f in ipairs(changed_files(r)) do
    local slot = { n = r.walk.total + 1, path = f.path }
    r.walk.total = slot.n
    r.walk.slots[slot.n], r.walk.by_path[f.path] = slot, slot
  end
  for _, e in ipairs(r.entries) do
    if e.skipped then
      notify(("skipped %s (%s)"):format(e.file.path, e.skipped))
    end
  end
end

--- `vim.text.diff(file.after, file.cur)`, for as long as `cur` stays the same.
local function moves_of(f)
  if not f.moves then
    f.moves = diff(f.after or {}, f.cur)
  end
  return f.moves
end

--- Indices into `f.origins` of the change sets that last touched the lines hunk `h` added,
--- latest first (the daemon lists them oldest first); none for a pure deletion.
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
  table.sort(out, function(x, y)
    return x > y
  end)
  return out
end

--- Whether hunk `h` of `f` added lines that the text the daemon attributed did not have yet.
local function unseen(f, h)
  local b, bc = h[3], h[4]
  for _, m in ipairs(moves_of(f)) do
    if m[4] > 0 and m[3] <= b + bc - 1 and m[3] + m[4] - 1 >= b then
      return true
    end
  end
  return false
end

--- Asks the daemon again who made the lines of `f`, which changed since it was fetched, then
--- calls `cb` (also when there is nothing to ask). Not for the text of a modified buffer, which
--- the daemon does not see, nor twice for the same text; one request at a time.
local function reattribute(r, f, cb)
  if f.waiting then
    f.waiting[#f.waiting + 1] = cb
    return
  end
  if f.asked == f.cur or (f.buf and vim.bo[f.buf].modified) then
    return cb()
  end
  f.asked, f.waiting = f.cur, { cb }
  local function done()
    local cbs = f.waiting
    f.waiting = nil
    for _, c in ipairs(cbs) do
      c()
    end
  end
  -- `dev/reviewFile` reads the snapshot of the last `dev/review`.
  conn.request(r.root, "dev/review", { root = r.root }, function(err)
    if err or review ~= r then
      return done()
    end
    conn.request(r.root, "dev/reviewFile", { root = r.root, path = f.path }, function(ferr, fres)
      if not ferr and fres and not conn.val(fres.skipped) and review == r then
        f.after = conn.val(fres.after) and lines_of(fres.after) or nil
        f.origins = conn.val(fres.origins) or {}
        f.ranges = conn.val(fres.lines) or {}
        f.moves = nil
      end
      done()
    end)
  end)
end

local TASK_MIN, TASK_MAX = 20, 60

--- `text` cut to `width` cells, with `…` at the end when cut.
local function cut(text, width)
  if api.nvim_strwidth(text) <= width then
    return text
  end
  local n = width - 1
  local out = vim.fn.strcharpart(text, 0, n)
  while api.nvim_strwidth(out) > width - 1 do
    n = n - 1
    out = vim.fn.strcharpart(text, 0, n)
  end
  return out .. "…"
end

--- Who made origin `o`: `you`, `Claude Code`, or a subagent and its task, `lucky-bison · map
--- the review code`. The task is cut to what is left of `room` cells, within TASK_MIN..TASK_MAX.
local function origin_label(o, room)
  if o.author == "user" then
    return "you"
  end
  local sub = conn.val(o.subagent)
  if not sub then
    return conn.val(o.agent) or require("dev.input").agent_name(review.root)
  end
  local name = sub.name .. " · "
  local task = vim.trim((tostring(conn.val(sub.task) or "")):gsub("%s+", " "))
  local width = room and room - api.nvim_strwidth(name) or TASK_MAX
  return name .. cut(task, math.max(TASK_MIN, math.min(TASK_MAX, width)))
end

local function entry_label(e, room)
  local o = origins_of(e.file, e.hunk)[1]
  return o and origin_label(e.file.origins[o], room)
end

--- The editor window to show a review file in: the current one unless it belongs to the panel.
local function target_win()
  local panel = require("dev.panel")
  local cur = api.nvim_get_current_win()
  local win = panel.owns(cur) and panel.editor_win(vim.fn.win_getid(vim.fn.winnr("#"))) or panel.editor_win(cur)
  return win or panel.new_editor_win()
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

--- The header of entry `e` at the end of line `row` of window `win`, `review 3/12 · hunk 2/5 ·
--- <origin>`: the task of its origin cut to what fits after the code there.
local function header_text(e, win, row)
  local slot = review.walk and review.walk.by_path[e.file.path]
  local text = ("hunk %d/%d"):format(e.k, #e.file.hunks)
  if slot then
    text = ("review %d/%d · %s"):format(slot.n, review.walk.total, text)
  end
  local info = vim.fn.getwininfo(win)[1]
  local line = api.nvim_buf_get_lines(api.nvim_win_get_buf(win), row - 1, row, false)[1] or ""
  local code = api.nvim_win_call(win, function()
    return vim.fn.strdisplaywidth(line)
  end)
  local label = entry_label(e, info.width - info.textoff - code - 1 - api.nvim_strwidth(text .. " · "))
  return label and text .. " · " .. label or text
end

--- The inline diff of `entry`, a hunk of a file loaded in a buffer.
local function make_diff(entry)
  local buf = entry.file.buf
  local a, ac, b, bc = unpack(entry.hunk)
  local first, _, anchor, above = span(entry.hunk, api.nvim_buf_line_count(buf))
  local width = vim.o.columns
  local lines, rows = {}, {}
  for l = a, a + ac - 1 do
    local text = entry.file.before[l]:gsub("\t", (" "):rep(vim.bo[buf].tabstop))
    lines[#lines + 1] = { { text .. (" "):rep(width - api.nvim_strwidth(text)), "DevReviewDelete" } }
  end
  for l = b, b + bc - 1 do
    rows[#rows + 1] = l
  end
  local mark = api.nvim_buf_set_extmark(buf, diff_ns, first - 1, 0, {})
  local tick = api.nvim_buf_get_changedtick(buf)
  return {
    buf = buf,
    entry = entry,
    anchor = anchor,
    above = above,
    lines = lines,
    rows = rows,
    mark = mark,
    tick = tick,
  }
end

--- Brings the inline diffs up to date with the review and the buffers as they are now: every
--- hunk's in the buffers that show them all, else those of the hunks still where they were;
--- the others go.
local function sync_diffs()
  if #diffs == 0 and next(every) == nil then
    return
  end
  local entries = review and review.files and entries_of(review) or {}
  local out = {}
  for _, d in ipairs(diffs) do
    local found
    if api.nvim_buf_is_valid(d.buf) then
      local row = api.nvim_buf_get_extmark_by_id(d.buf, diff_ns, d.mark, {})[1]
      api.nvim_buf_del_extmark(d.buf, diff_ns, d.mark)
      local count = api.nvim_buf_line_count(d.buf)
      for _, e in ipairs(row and not every[d.buf] and entries or {}) do
        local first, last = 0, -1
        if e.hunk and e.file.buf == d.buf then
          first, last = span(e.hunk, count)
        end
        if row + 1 >= first and row + 1 <= last then
          found = e
          break
        end
      end
    end
    if found then
      out[#out + 1] = make_diff(found)
    end
  end
  for buf in pairs(every) do
    if api.nvim_buf_is_valid(buf) then
      for _, e in ipairs(entries) do
        if e.hunk and e.file.buf == buf then
          out[#out + 1] = make_diff(e)
        end
      end
    else
      every[buf] = nil
    end
  end
  diffs = out
  draw()
end

--- Updates the inline diffs once `buf` changed under them.
function M.buf_changed(buf)
  for _, d in ipairs(diffs) do
    if d.buf == buf and api.nvim_buf_is_valid(buf) and d.tick ~= api.nvim_buf_get_changedtick(buf) then
      return sync_diffs()
    end
  end
end

local relabel

local function jump(i)
  local e = review.entries[i]
  clear_header()
  clear_diff(true)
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
  local slot = review.walk and review.walk.by_path[e.file.path]
  review.n = slot and slot.n or review.n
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
  header =
    { buf = buf, row = anchor, win = win, file = e.file, text = header_text(e, win, anchor), autocmds = autocmds }
  draw()
  if unseen(e.file, e.hunk) then
    local f = e.file
    reattribute(review, f, function()
      relabel(f)
    end)
  end
  if slot and slot.new and not slot.seen then
    slot.seen = true
    review.walk.unseen = review.walk.unseen - 1
  end
  redraw_indicator()
end

--- Shows the inline diff of every hunk of `buf`, the file the walk is in; drops the one it
--- showed that way in the file it left, not those the user asked for.
local function show_file(buf)
  for b, how in pairs(every) do
    if how == "walk" and b ~= buf then
      every[b] = nil
    end
  end
  every[buf] = every[buf] or "walk"
  clear_diff(true)
  sync_diffs()
  for _, d in ipairs(diffs) do
    if d.buf == buf then
      reveal(d)
    end
  end
end

--- Goes to file `slot` of the walk: to its first hunk, with the diff of the whole file; to
--- its top when it is done.
local function land(slot)
  review.wrapped = nil
  local f = vim.iter(review.files):find(function(x)
    return x.path == slot.path
  end)
  for i, e in ipairs(entries_of(review)) do
    if e.hunk and e.file == f and not slot.done then
      jump(i)
      if e.file.buf then
        show_file(e.file.buf)
      end
      return
    end
  end
  clear_header()
  clear_diff(true)
  local win = target_win()
  api.nvim_set_current_win(win)
  local buf = vim.fn.bufadd(abs(slot.path))
  vim.bo[buf].buflisted = true
  if api.nvim_win_get_buf(win) ~= buf then
    api.nvim_win_set_buf(win, buf)
  end
  api.nvim_win_set_cursor(win, { 1, 0 })
  review.n = slot.n
  local text = ("review %d/%d · %s"):format(
    slot.n,
    review.walk.total,
    slot.done == "approved" and "approved" or "no longer changed"
  )
  local autocmds = {}
  autocmds[1] = api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      if api.nvim_win_get_cursor(0)[1] ~= 1 then
        clear_header()
      end
    end,
  })
  autocmds[2] = api.nvim_create_autocmd({ "BufLeave", "WinLeave" }, { buf = buf, callback = clear_header })
  header = { buf = buf, row = 1, win = win, text = text, autocmds = autocmds }
  draw()
  redraw_indicator()
end

--- The file of the walk the cursor is in, else the one the walk went to last.
local function current_slot()
  local w = review.walk
  local name = vim.fs.normalize(api.nvim_buf_get_name(0))
  for _, slot in ipairs(w.slots) do
    if abs(slot.path) == name and w.by_path[slot.path] == slot then
      return slot
    end
  end
  return review.n and w.slots[review.n]
end

--- Goes `dir` (1 or -1) files on from the one of the walk the cursor is in, skipping those
--- done. Past the end, says so and starts over from the other end on the next move.
local function step(dir)
  local w = review.walk
  local from = not review.wrapped and current_slot()
  local n = from and from.n or (dir > 0 and 0 or w.total + 1)
  for i = n + dir, dir > 0 and w.total or 1, dir do
    if not w.slots[i].done then
      return land(w.slots[i])
    end
  end
  clear_header()
  review.n, review.wrapped = nil, true
  local left = #changed_files(review)
  if left == 0 then
    end_walk()
    notify("nothing to review")
  else
    notify(("review: %s of the files (%s left)"):format(dir > 0 and "end" or "start", left))
  end
end

local function state(root)
  if not (review and review.root == root) then
    clear_header()
    clear_diff()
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
    r.files, r.entries, r.inside = files, nil, nil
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
  sync_diffs()
  if r.walk then
    if r.total == 0 then
      end_walk()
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

--- Goes to the next (`dir` = 1) or previous (-1) file of the review of the current root, or to
--- its file number `nth` when given.
function M.go(dir, nth)
  with_review(function()
    entries_of(review)
    if review.total == 0 then
      end_walk()
      return notify("nothing to review")
    end
    start_walk(review)
    if nth and nth > 0 then
      return land(review.walk.slots[math.min(nth, review.walk.total)])
    end
    step(dir)
  end)
end

--- Goes to the next (`dir` = 1) or previous (-1) hunk of the file of the current buffer,
--- going round within it.
function M.hunk(dir)
  with_review(function()
    local name = vim.fs.normalize(api.nvim_buf_get_name(0))
    local mine = {}
    for i, e in ipairs(entries_of(review)) do
      if e.hunk and abs(e.file.path) == name then
        mine[#mine + 1] = i
      end
    end
    if #mine == 0 then
      return notify("no review hunk in this file")
    end
    start_walk(review)
    if #mine == 1 then
      notify("review: the only hunk of this file")
      return jump(mine[1])
    end
    local row = api.nvim_win_get_cursor(0)[1]
    local count = api.nvim_buf_line_count(0)
    local pick = dir > 0 and mine[1] or mine[#mine]
    for k = dir > 0 and 1 or #mine, dir > 0 and #mine or 1, dir do
      local first, last = span(review.entries[mine[k]].hunk, count)
      if (dir > 0 and first > row) or (dir < 0 and last < row) then
        pick = mine[k]
        break
      end
    end
    jump(pick)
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

--- Writes the header again if it is that of a hunk of `f`, whose origins changed.
function relabel(f)
  if not (header and header.file == f and api.nvim_win_is_valid(header.win)) then
    return
  end
  local e = current_entry()
  if e and e.file == f then
    header.text = header_text(e, header.win, header.row)
    draw()
  end
end

--- Shows or hides the inline diff of the review hunk under the cursor, else of the current one;
--- with `all`, those of every hunk of the current file: all of them unless they all show.
function M.toggle_diff(all)
  if all then
    sync_diffs()
    local buf = api.nvim_get_current_buf()
    local mine = vim.tbl_filter(function(e)
      return e.hunk and e.file.buf == buf
    end, review and review.files and entries_of(review) or {})
    if #mine == 0 then
      return notify("no review hunk in this file")
    end
    local shown = 0
    for _, d in ipairs(diffs) do
      shown = shown + (d.buf == buf and 1 or 0)
    end
    local on = shown < #mine
    for _, d in ipairs(diffs) do
      if d.buf == buf then
        api.nvim_buf_del_extmark(buf, diff_ns, d.mark)
      end
    end
    diffs = vim.tbl_filter(function(d)
      return d.buf ~= buf
    end, diffs)
    every[buf] = on or nil
    if on then
      for _, e in ipairs(mine) do
        diffs[#diffs + 1] = make_diff(e)
      end
    end
    draw()
    if on then
      reveal(diffs[#diffs - #mine + 1])
    end
    return
  end
  local entry = M.hunk_at_cursor() or current_entry()
  if not entry then
    notify("no review hunk here")
    return
  end
  local buf = entry.file.buf
  if not buf then
    return
  end
  for i, d in ipairs(diffs) do
    if d.entry.file == entry.file and d.entry.start == entry.start then
      api.nvim_buf_del_extmark(buf, diff_ns, d.mark)
      table.remove(diffs, i)
      -- The others stay, but no longer every hunk's.
      every[buf] = nil
      return draw()
    end
  end
  if not every[buf] then
    clear_diff(true)
  end
  local d = make_diff(entry)
  diffs[#diffs + 1] = d
  draw()
  reveal(d)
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
  return ("%d file%s to review"):format(n, n == 1 and "" or "s")
end

--- Number of files to review in `root`, nil while unknown: from the review when it is loaded,
--- else from a `dev/review` (the daemon counts hunks), asked once per count it gives.
local function files_left(root)
  local st = conn.states[root]
  if not (st and st.review and st.review > 0) then
    return nil
  end
  local r = review
  if r and r.root == root and r.files then
    return r.left
  end
  if st.files_for ~= st.review then
    st.files_for = st.review
    conn.request(root, "dev/review", { root = root }, function(err, res)
      if not err and res then
        st.files = #(conn.val(res.files) or {})
        redraw_indicator()
      end
    end)
  end
  return st.files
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

--- Marks file `f` of the walk approved: it keeps its number.
local function approved(f)
  local slot = review.walk and review.walk.by_path[f.path]
  if slot then
    slot.done = "approved"
  end
end

--- After an approval in file `f`: the walk goes on to the next file, unless nothing is left.
local function next_file(f)
  approved(f)
  if review.total == 0 then
    clear_header()
    end_walk()
    return notify("review done")
  end
  if review.walk then
    step(1)
  end
end

--- Approves the hunks of `f` in `picked` (entries), as the buffer has them, then goes to the
--- next hunk of the file after them, else to the next file.
local function approve_entries(f, picked)
  local lines, text, nl = apply(
    f,
    vim.tbl_map(function(e)
      return e.hunk
    end, picked)
  )
  send_approval(review, { files = { { path = f.path, content = text } } })
  local after = picked[#picked].start
  f.before, f.before_nl = lines, nl
  f.hunks = nil
  review.entries = nil
  entries_of(review)
  sync_diffs()
  if #f.hunks == 0 then
    return next_file(f)
  end
  start_walk(review)
  local first
  for i, e in ipairs(review.entries) do
    if e.file == f then
      first = first or i
      if e.start > after then
        return jump(i)
      end
    end
  end
  jump(first)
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

--- Approves every hunk of the file of the current buffer (its text, or its removal), then goes
--- to the next file.
function M.approve_file()
  with_review(function()
    local name = vim.fs.normalize(api.nvim_buf_get_name(0))
    entries_of(review)
    local f = vim.iter(review.files):find(function(x)
      return abs(x.path) == name
    end)
    if not (f and f.cur and not f.skipped and #f.hunks > 0) then
      return notify("nothing to review in this file")
    end
    local gone = #f.cur == 0 and not vim.uv.fs_stat(name)
    send_approval(review, { files = { { path = f.path, content = gone and vim.NIL or content(f.cur, f.cur_nl) } } })
    f.before, f.before_nl = f.cur, f.cur_nl
    f.hunks = nil
    review.entries = nil
    approved(f)
    entries_of(review)
    clear_header()
    clear_diff()
    start_walk(review)
    next_file(f)
  end)
end

--- Approves the whole working tree of the current root, once confirmed.
function M.approve_all()
  local root = conn.root()
  local n = files_left(root)
  local question = n and ("dev: approve all %s?"):format(count_text(n):gsub(" to review$", "")) or "dev: approve all?"
  require("dev.permission").select({ "yes", "no" }, { prompt = question, kind = "dev.confirm" }, function(choice)
    if choice ~= "yes" then
      return
    end
    local r = state(root)
    clear_header()
    clear_diff()
    r.files, r.entries, r.total = r.files and {}, nil, 0
    r.walk, r.n = nil, nil
    redraw_indicator()
    send_approval(r, { all = true })
    notify("review done")
  end)
end

--- The parts of the line of file `slot` of the walk in the list: whether it is done, the line
--- to show it at (its first hunk's), and the rest: `+12 -4  5 hunks  Claude Code, you`, or why
--- it is done.
local function list_parts(slot)
  if slot.done then
    return true, 1, slot.done == "approved" and "approved" or "no longer changed"
  end
  local adds, dels, hunks, line, names, seen = 0, 0, 0, nil, {}, {}
  for _, e in ipairs(review.entries) do
    if e.hunk and e.file.path == slot.path then
      adds, dels, hunks = adds + e.hunk[4], dels + e.hunk[2], hunks + 1
      line = line or math.max(1, math.min(e.start, #e.file.cur))
      local o = origins_of(e.file, e.hunk)[1]
      o = o and e.file.origins[o]
      local sub = o and conn.val(o.subagent)
      local name = o
        and (
          o.author == "user" and "you"
          or sub and sub.name
          or conn.val(o.agent)
          or require("dev.input").agent_name(review.root)
        )
      if name and not seen[name] then
        seen[name], names[#names + 1] = true, name
      end
    end
  end
  local rest = ("+%d -%d  %d hunk%s"):format(adds, dels, hunks, hunks == 1 and "" or "s")
  return false, line or 1, #names > 0 and rest .. "  " .. table.concat(names, ", ") or rest
end

--- Picks one of `slots` with fzf-lua, its file shown at its first hunk by fzf-lua's previewer,
--- which reads the place in front of the line (`/abs/path:line:`). fzf shows the fields after
--- it and matches the number, so that typing it picks that file, and the path.
local function fzf_pick(fzf, slots, on_choice)
  local permission = require("dev.permission")
  local sep = fzf.utils.nbsp
  local width = #tostring(review.walk.total)
  local lines, picked = {}, {}
  for i, slot in ipairs(slots) do
    local done, line, rest = list_parts(slot)
    lines[i] = ("%s:%d:%s%s%s%-" .. width .. "d %s%s %s%s"):format(
      abs(slot.path),
      line,
      sep,
      done and "✓" or " ",
      sep,
      slot.n,
      sep,
      slot.path,
      sep,
      rest
    )
    picked[lines[i]] = slot
  end
  local closed = permission.displace()
  fzf.fzf_exec(lines, {
    prompt = "dev review> ",
    previewer = "builtin",
    fzf_opts = {
      ["--delimiter"] = sep,
      ["--with-nth"] = "2..",
      ["--nth"] = "2,3",
      ["--tiebreak"] = "index",
      ["--multi"] = false,
    },
    actions = {
      default = function(selected)
        on_choice(selected and picked[selected[1]])
      end,
    },
    -- Called however fzf ends, unlike `winopts.on_close`: a window fzf-lua reuses keeps the
    -- options of the picker that opened it. Once fzf-lua is done closing, as its
    -- `vim.ui.select` does; the permission prompt waits for the cursor to rest after the jump,
    -- else the fzf-lua window it opens may never show.
    fn_selected = vim.schedule_wrap(function(selected, o)
      fzf.actions.act(selected, o)
      closed(true)
    end),
  })
end

--- Picks a file of the walk in a list, those done checked, and goes to it.
function M.list()
  with_review(function()
    entries_of(review)
    if review.total == 0 then
      end_walk()
      return notify("nothing to review")
    end
    start_walk(review)
    local r, waiting = review, 1
    local function show()
      waiting = waiting - 1
      if waiting > 0 or review ~= r or not r.walk then
        return
      end
      local slots = r.walk.slots
      local function on_choice(slot)
        if slot then
          land(slot)
        end
      end
      local ok, fzf = pcall(require, "fzf-lua")
      if ok and type(fzf) == "table" and fzf.fzf_exec then
        return fzf_pick(fzf, slots, on_choice)
      end
      local width = #tostring(r.walk.total)
      require("dev.permission").select(slots, {
        prompt = "dev review",
        kind = "dev.review",
        format_item = function(slot)
          local done, _, rest = list_parts(slot)
          return ("%s %" .. width .. "d  %s  %s"):format(done and "✓" or " ", slot.n, slot.path, rest)
        end,
      }, on_choice)
    end
    -- Hunks the agent made since the fetch get their origin first.
    local asked = {}
    for _, e in ipairs(review.entries) do
      if e.hunk and not asked[e.file] and unseen(e.file, e.hunk) then
        asked[e.file] = true
        waiting = waiting + 1
        reattribute(r, e.file, show)
      end
    end
    show()
  end)
end

--- The origin `origin` goes to next, by hunk: `{ file, start, i }`.
local cycle

--- Puts the cursor of the transcript on the edit that made the review hunk under the cursor
--- (else the current one): the line of its tool call, of the subagent that made it, else the
--- prompt of its turn; again on the same hunk, on that of its next origin.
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
  local activity = require("dev.activity")
  local root = review.root
  local sub, tool, turn = conn.val(o.subagent), conn.val(o.tool), tonumber(conn.val(o.turn))
  local row
  if tool then
    row = activity.tool_row(root, sub and sub.id or tool)
    if not row then
      return notify("review: that edit is no longer in the transcript")
    end
  else
    row = turn and activity.prompt_row(root, turn)
    if not row then
      return notify(("review: turn %s is no longer in the transcript"):format(turn or "?"))
    end
  end
  local panel = require("dev.panel")
  panel.open(root)
  local win = panel.conv_of(panel.input_win())
  api.nvim_set_current_win(win)
  vim.cmd("normal! m'")
  api.nvim_win_set_cursor(win, { row, 0 })
  vim.cmd("normal! zvzt")
end

--- The path of the file of the review `buf` shows, false if none; cached, the bar asks at
--- every redraw.
function M.in_review(buf)
  local r = review
  if not (r and r.files) then
    return false
  end
  r.inside = r.inside or {}
  if r.inside[buf] == nil then
    local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
    local f = vim.iter(r.files):find(function(x)
      return abs(x.path) == name
    end)
    r.inside[buf] = f and f.path or false
  end
  return r.inside[buf]
end

--- Starts the numbering of the walk over, from the hunks as they are now.
function M.restart()
  if review and review.walk then
    clear_header()
    end_walk()
  end
  notify("review: numbered again at the next move")
end

--- What the bar and the statusline say about the review of `root`: the place in the walk, else
--- the number of changes waiting; nil when none waits.
function M.indicator(root)
  local r = review
  local path = r and r.root == root and r.walk and M.in_review(api.nvim_get_current_buf())
  local slot = path and r.walk.by_path[path]
  if slot then
    local text = ("review %d/%d"):format(slot.n, r.walk.total)
    return r.walk.unseen > 0 and ("%s · %d new"):format(text, r.walk.unseen) or text
  end
  local n = files_left(root)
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
  -- The bar shows the place in the walk only in the files of the review.
  api.nvim_create_autocmd("BufEnter", {
    group = group,
    callback = function()
      if review and review.walk then
        redraw_indicator()
      end
    end,
  })
  api.nvim_create_autocmd({ "TextChanged", "InsertLeave", "BufEnter" }, {
    group = group,
    callback = function(ev)
      if #diffs > 0 then
        M.buf_changed(ev.buf)
      end
    end,
  })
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
