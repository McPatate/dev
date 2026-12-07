local api = vim.api
local conn = require("dev.client")

local M = {}

--- Files above this size are not reported to the daemon on save.
M.MAX_SAVED = 1024 * 1024

local ns = api.nvim_create_namespace("dev.tour")

--- File contents by `id .. "\0" .. path`: `{ before, after, skipped?, hunks }`, with `before`
--- and `after` as lines and `hunks` the indices of `vim.text.diff(before, after)`.
---@type table<string, table>
local files = {}

--- The tour being walked: `{ root, segments, entries, pos, stale? }`. `entries` is the flat list
--- of hunks (`{ seg, path, file, hunk, n }`) and skipped files (`{ seg, path, skipped }`); `pos`
--- is the index of the current hunk, 0 before the first one.
local tour
local loading = false

--- The header shown by the last jump: `{ buf, anchor, above, chunks, autocmds }`; the inline
--- diff: `{ buf, entry, anchor, above, lines, rows }`; the buffers they were drawn in.
local header, shown
local drawn = {}

function M.highlights()
  local links = {
    DevTourHeader = "Comment",
    DevTourEdited = "DiagnosticWarn",
    DevTourAdd = "DiffAdd",
    DevTourDelete = "DiffDelete",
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
  return lines
end

local function joined(lines)
  return #lines == 0 and "" or table.concat(lines, "\n") .. "\n"
end

local function diff(a, b)
  return vim.text.diff(joined(a), joined(b), { result_type = "indices" })
end

local function key(id, path)
  return id .. "\0" .. path
end

local function notify(msg)
  vim.notify("dev: " .. msg)
end

--- Draws the header and the inline diff. Their virtual lines go in one extmark when they are
--- above the same line: the order of separate extmarks there is not defined.
local function draw()
  for buf in pairs(drawn) do
    if api.nvim_buf_is_valid(buf) then
      api.nvim_buf_clear_namespace(buf, ns, 0, -1)
    end
  end
  drawn = {}
  local virt = {}
  local function add(s, lines)
    local same = virt[1] and virt[1].buf == s.buf and virt[1].anchor == s.anchor and virt[1].above == s.above
    if same then
      vim.list_extend(virt[1].lines, lines)
    else
      virt[#virt + 1] = { buf = s.buf, anchor = s.anchor, above = s.above, lines = vim.list_extend({}, lines) }
    end
  end
  if header then
    add(header, { header.chunks })
  end
  if shown then
    add(shown, shown.lines)
    for _, row in ipairs(shown.rows) do
      api.nvim_buf_set_extmark(shown.buf, ns, row - 1, 0, { line_hl_group = "DevTourAdd" })
    end
    drawn[shown.buf] = true
  end
  for _, v in ipairs(virt) do
    if #v.lines > 0 then
      api.nvim_buf_set_extmark(v.buf, ns, v.anchor - 1, 0, { virt_lines = v.lines, virt_lines_above = v.above })
      drawn[v.buf] = true
    end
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

local function clear()
  clear_header()
  clear_diff()
  tour = nil
end

--- Line `l` of a segment's `after` text in the buffer as it is now, given `moves`, the
--- indices of `vim.text.diff(after, now)`; also whether that line was changed since, in which
--- case the line is where its replacement starts.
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

--- `vim.text.diff(file.after, buffer)` by buffer, for its `changedtick`: `{ tick, moves }`
--- with `moves` by file.
local moves_cache = {}

--- The indices of `vim.text.diff(file.after, buffer text)`.
local function moves_of(file, buf)
  local tick = api.nvim_buf_get_changedtick(buf)
  local c = moves_cache[buf]
  if not (c and c.tick == tick) then
    c = { tick = tick, moves = setmetatable({}, { __mode = "k" }) }
    moves_cache[buf] = c
  end
  local moves = c.moves[file]
  if not moves then
    moves = diff(file.after, api.nvim_buf_get_lines(buf, 0, -1, false))
    c.moves[file] = moves
  end
  return moves
end

--- Where the hunk of `entry` is in `buf` now: `{ first, last, rows, edited, anchor, above }`
--- with 1-based `first`..`last`, `rows` the lines it added that are still there, and the
--- virtual lines going above (or below, past the end) line `anchor`.
local function locate(entry, buf)
  local count = api.nvim_buf_line_count(buf)
  local moves = moves_of(entry.file, buf)
  local _, _, b, bc = unpack(entry.hunk)
  local first, last, edited
  local rows = {}
  if bc > 0 then
    first, edited = map_line(moves, b)
    last = first
    for l = b, b + bc - 1 do
      local row, changed = map_line(moves, l)
      edited = edited or changed
      if not changed then
        rows[#rows + 1] = row
        last = math.max(last, row)
      end
    end
    for _, m in ipairs(moves) do
      edited = edited or (m[2] == 0 and m[1] >= b and m[1] < b + bc - 1)
    end
  else
    first, edited = map_line(moves, b + 1)
    for _, m in ipairs(moves) do
      edited = edited or (m[2] == 0 and m[1] == b)
    end
    last = first
  end
  local above = first <= count
  first = math.max(1, math.min(first, count))
  last = math.max(first, math.min(last, count))
  return { first = first, last = last, rows = rows, edited = edited, anchor = first, above = above }
end

local function abs(entry)
  return tour.root .. "/" .. entry.path
end

local function seg_label(seg)
  if seg.author == "user" then
    return { "you" }
  end
  local agent = seg.agent and conn.agents[seg.agent]
  local parts = { agent and agent.name or seg.agent or require("dev.input").agent_name(tour.root) }
  if seg.turn then
    parts[#parts + 1] = "turn " .. seg.turn
  end
  local title = seg.title and vim.trim(vim.split(seg.title, "\n", { plain = true })[1])
  if title and title ~= "" then
    parts[#parts + 1] = title
  end
  return parts
end

local function total()
  local n = 0
  for _, e in ipairs(tour.entries) do
    n = n + (e.hunk and 1 or 0)
  end
  return n
end

local function show_diff(entry, buf)
  local loc = locate(entry, buf)
  local a, ac = entry.hunk[1], entry.hunk[2]
  local width = vim.o.columns
  local lines = {}
  for l = a, a + ac - 1 do
    local text = entry.file.before[l]:gsub("\t", (" "):rep(vim.bo[buf].tabstop))
    lines[#lines + 1] = { { text .. (" "):rep(width - api.nvim_strwidth(text)), "DevTourDelete" } }
  end
  shown = { buf = buf, entry = entry, anchor = loc.anchor, above = loc.above, lines = lines, rows = loc.rows }
  draw()
  reveal(shown)
end

--- The editor window to show a tour file in: the current one unless it belongs to the panel.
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

local function jump(i)
  local entry = tour.entries[i]
  tour.pos = i
  clear_header()
  clear_diff()
  local win = target_win()
  api.nvim_set_current_win(win)
  local buf = vim.fn.bufadd(abs(entry))
  vim.bo[buf].buflisted = true
  if api.nvim_win_get_buf(win) ~= buf then
    api.nvim_win_set_buf(win, buf)
  end
  local loc = locate(entry, buf)
  api.nvim_win_set_cursor(win, { loc.first, 0 })
  local chunks =
    { { table.concat(seg_label(entry.seg), " · ") .. (" · %d/%d"):format(entry.n, total()), "DevTourHeader" } }
  if loc.edited then
    chunks[#chunks + 1] = { " · edited since", "DevTourEdited" }
  end
  local autocmds = {}
  autocmds[1] = api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      local row = api.nvim_win_get_cursor(0)[1]
      if row < loc.first or row > loc.last then
        clear_header()
      end
    end,
  })
  autocmds[2] = api.nvim_create_autocmd({ "BufLeave", "WinLeave" }, { buf = buf, callback = clear_header })
  header = { buf = buf, anchor = loc.anchor, above = loc.above, chunks = chunks, autocmds = autocmds }
  draw()
  reveal(header)
end

--- Builds the flat list of `segments`, fetching the contents not in the cache; `cb()` once done.
local function build(root, segments, cb)
  local pending = 1
  local function done()
    pending = pending - 1
    if pending > 0 then
      return
    end
    local entries, n = {}, 0
    for _, seg in ipairs(segments) do
      for _, f in ipairs(conn.val(seg.files) or {}) do
        local file = files[key(seg.id, f.path)]
        if file.skipped then
          entries[#entries + 1] = { seg = seg, path = f.path, skipped = file.skipped }
        else
          for _, hunk in ipairs(file.hunks) do
            n = n + 1
            entries[#entries + 1] = { seg = seg, path = f.path, file = file, hunk = hunk, n = n }
          end
        end
      end
    end
    cb(entries)
  end
  for _, seg in ipairs(segments) do
    for _, f in ipairs(conn.val(seg.files) or {}) do
      local k = key(seg.id, f.path)
      if not files[k] then
        pending = pending + 1
        conn.request(root, "dev/changeFile", { root = root, id = seg.id, path = f.path }, function(err, res)
          if err or not res then
            files[k] = { skipped = err and err.message or "unavailable" }
          elseif conn.val(res.skipped) then
            files[k] = { skipped = res.skipped }
          else
            local before, after = lines_of(res.before), lines_of(res.after)
            files[k] = { before = before, after = after, hunks = diff(before, after) }
          end
          done()
        end)
      end
    end
  end
  done()
end

--- Fetches the segments of `root` and rebuilds the tour, keeping the current hunk; `cb()` after.
local function load(root, cb)
  loading = true
  conn.request(root, "dev/changes", { root = root }, function(err, res)
    if err or not res then
      loading = false
      return
    end
    local segments = conn.val(res.segments) or {}
    build(root, segments, function(entries)
      loading = false
      local old = tour and tour.root == root and tour.entries[tour.pos]
      local pos = 0
      for i, e in ipairs(entries) do
        if old and e.seg.id == old.seg.id and e.path == old.path and vim.deep_equal(e.hunk, old.hunk) then
          pos = i
        end
      end
      clear_header()
      tour = { root = root, segments = segments, entries = entries, pos = pos }
      cb()
    end)
  end)
end

local function finish()
  local n = total()
  local last = tour.segments[#tour.segments]
  local root = tour.root
  if n == 0 then
    notify("nothing to tour")
  else
    notify(("tour done: %d hunk%s"):format(n, n == 1 and "" or "s"))
  end
  if last then
    conn.request(root, "dev/toured", { root = root, id = last.id })
  end
  clear()
end

--- Moves `dir` (1 or -1) hunks from the current one, passing skipped and missing files with a
--- message; `again` is false once the list was refetched for this move.
local function step(dir, again)
  local entries = tour.entries
  local i = tour.pos + dir
  while entries[i] do
    local e = entries[i]
    if e.skipped then
      notify(("skipped %s (%s)"):format(e.path, e.skipped))
    elseif not vim.uv.fs_stat(abs(e)) then
      notify(("skipped %s: the file no longer exists"):format(e.path))
    else
      return jump(i)
    end
    i = i + dir
  end
  if dir < 0 then
    if tour.pos >= 1 then
      return jump(tour.pos)
    end
    return step(1, again)
  end
  if again then
    tour.pos = #entries
    return load(tour.root, function()
      step(1, false)
    end)
  end
  finish()
end

--- Goes to the next (`dir` = 1) or previous (-1) hunk of the change tour of the current root,
--- or to its hunk number `nth` when given, starting the tour or refreshing a stale one first.
function M.go(dir, nth)
  if loading then
    return
  end
  local function move()
    if nth and nth > 0 then
      tour.pos = math.min(nth, #tour.entries) - 1
      dir = 1
    end
    step(dir, true)
  end
  local root = conn.root()
  if tour and tour.root == root and not tour.stale then
    return move()
  end
  load(root, function()
    if #tour.entries == 0 then
      return finish()
    end
    move()
  end)
end

--- Marks the tour of `root` for a refresh before its next move.
function M.stale(root)
  if tour and tour.root == root then
    tour.stale = true
  end
end

--- The tour hunk under the cursor of the current window, if any: the current one when several
--- are, else the latest.
function M.hunk_at_cursor()
  if not tour then
    return nil
  end
  local buf = api.nvim_get_current_buf()
  local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
  local row = api.nvim_win_get_cursor(0)[1]
  local found
  for i, e in ipairs(tour.entries) do
    if e.hunk and abs(e) == name then
      local loc = locate(e, buf)
      if row >= loc.first and row <= loc.last then
        if i == tour.pos then
          return e
        end
        found = e
      end
    end
  end
  return found
end

--- Shows or hides the inline diff of the tour hunk under the cursor, else of the current one.
function M.toggle_diff()
  local entry = M.hunk_at_cursor() or (tour and tour.entries[tour.pos])
  local buf = api.nvim_get_current_buf()
  if not entry then
    notify("no tour hunk here")
    return
  end
  if shown and shown.entry == entry then
    clear_diff()
    return
  end
  if abs(entry) ~= vim.fs.normalize(api.nvim_buf_get_name(buf)) then
    buf = vim.fn.bufnr(abs(entry))
    if buf == -1 or not api.nvim_buf_is_loaded(buf) then
      return
    end
  end
  show_diff(entry, buf)
end

--- `entry` as a unified diff with up to 3 lines of context that stay clear of its neighbours.
function M.patch(entry)
  local a, ac, b, bc = unpack(entry.hunk)
  local after = entry.file.after
  local hunks = entry.file.hunks
  local idx = 1
  while hunks[idx] ~= entry.hunk do
    idx = idx + 1
  end
  local p = bc > 0 and b or b + 1
  local prev, nxt = hunks[idx - 1], hunks[idx + 1]
  local floor = prev and (prev[4] > 0 and prev[3] + prev[4] - 1 or prev[3]) or 0
  local ceil = nxt and (nxt[4] > 0 and nxt[3] or nxt[3] + 1) or #after + 1
  local pre = math.max(0, math.min(3, p - 1 - floor))
  local post = math.max(0, math.min(3, ceil - (p + bc)))
  local q = ac > 0 and a or a + 1
  local function range(start, n)
    return n == 0 and ("%d,0"):format(start - 1) or ("%d,%d"):format(start, n)
  end
  local out = {
    "--- a/" .. entry.path,
    "+++ b/" .. entry.path,
    ("@@ -%s +%s @@"):format(range(q - pre, pre + ac + post), range(p - pre, pre + bc + post)),
  }
  for l = p - pre, p - 1 do
    out[#out + 1] = " " .. after[l]
  end
  for l = a, a + ac - 1 do
    out[#out + 1] = "-" .. entry.file.before[l]
  end
  for l = b, b + bc - 1 do
    out[#out + 1] = "+" .. after[l]
  end
  for l = p + bc, p + bc + post - 1 do
    out[#out + 1] = " " .. after[l]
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
--- that it can tell the user's edits from the agent's. Never fails a save.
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
    end,
  })
end

return M
