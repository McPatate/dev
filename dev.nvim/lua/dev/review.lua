local api = vim.api
local conn = require("dev.client")

local M = {}

--- Files above this size are not reported to the daemon on save.
M.MAX_SAVED = 1024 * 1024

local ns = api.nvim_create_namespace("dev.review")
local pos_ns = api.nvim_create_namespace("dev.review.pos")

--- The two walks, with the same shapes: the agent walk over the changes waiting in the work tree
--- (the agents' and the user's edits against what was approved), and in a PR or branch context
--- the GitHub walk over its diff against its merge base (minus what was marked viewed). Their
--- requests, and the word for a file done.
local SOURCES = {
  changes = { list = "dev/review", file = "dev/reviewFile", approve = "dev/approve", done = "approved" },
  pr = { list = "dev/pr/review", file = "dev/pr/reviewFile", approve = "dev/pr/approve", done = "viewed" },
}

--- Files whose content a jump fetches ahead of the one it goes to.
M.AHEAD = 3

--- The review of one root from one source: `{ root, source, number?, files?, entries?, total,
--- gen, cbs, loading?, again?, stale?, gone?, pos?, n?, walk?, inside? }`. `files` are those of
--- the source's list (`{ path, status, skipped?, count }`, `count` the daemon's number of hunks),
--- with their content once fetched: `{ before, before_nl, after?, origins, ranges, cur?, hunks,
--- ... }`, `cur` being the text the hunks were computed against (the buffer's, else the file's
--- on disk). `entries` is the flat list of hunks (`{ file, fi, hunk, start, n, k }`, `k` its
--- place in its file), of the files passed with a message (`{ file, fi, start = 0, skipped }`)
--- and of those whose content is not fetched yet (`{ file, fi, start = 0, pending = true }`);
--- `left` the number of files. `walk` numbers the files (see `sync_walk`), `n` the one it went
--- to last. `pos` is where the last jump went: `{ fi, start, buf, mark, row }`, the mark
--- following the edits above it. `gen` counts the approvals, so that a fetch started before one
--- does not undo it. `stale` when it was not fetched again after a change, not being in use;
--- `gone` once dropped.
local review
--- The reviews of each root, by source; the source of each root that the user picked or a walk
--- started in; why a root has no GitHub diff to review.
local reviews = {}
local chosen, no_pr = {}, {}
--- The context entry each `no_pr` was found for: another entry (the contexts listed again, the
--- root now a PR's) may have a diff.
local no_pr_for = {}
--- The files left in the PR of the roots whose PR review is not loaded: `{ files?, number?,
--- stale?, asking? }`, asked again at the next redraw once stale.
local pr_left = {}
--- The root of the review in use in each workspace, by home: a tree's, or a review checkout's.
local active = {}

--- The header shown by the last jump, in the bar at the top of its window: `{ buf, row, win, text,
--- autocmds, quiet? }`, `quiet` once the cursor left what it tells of: the bar stays, empty, for
--- the text under it not to move; the window that has the bar; the inline diffs:
--- `{ buf, entry, anchor, above, lines, rows, mark, tick }[]`, `mark` following the hunk's place
--- in `diff_ns` and `tick` the buffer's when they were made; the buffers whose every hunk shows
--- its diff, as keys (`true`, or `"walk"` when the walk asked for it); the buffers they were
--- drawn in.
local header
local barred
local diffs, every = {}, {}
local drawn = {}
local diff_ns = api.nvim_create_namespace("dev.review.diff")

--- `header`: where the header of the hunk under the cursor shows: `winbar`, the bar at the top
--- of its window, or `statusline`, for a status line that calls `require("dev").hunk()`.
--- `cursor`: the cursor takes the colour of `DevQuoteCursor` while it is on a hunk of the review
--- or over a selection, which a prompt opened there quotes.
M.opts = { header = "winbar", cursor = true }

-- Added to 'guicursor' while the cursor is on a hunk: the last part that names a mode wins.
local TINT = ",n:block-DevQuoteCursor"
-- Whether the cursor was on a hunk when the review was last drawn.
local quoting = false
local tinted = false

--- The cursor in the colour that says a prompt would quote what it is on, or as it was. Left
--- alone where the cursor is not styled at all ('guicursor' empty).
local function tint(on)
  on = on and M.opts.cursor and vim.o.guicursor ~= ""
  if on == tinted then
    return
  end
  tinted = on
  local plain = vim.o.guicursor:gsub(vim.pesc(TINT), "")
  vim.o.guicursor = on and plain .. TINT or plain
end

-- Kept in 'guicursor': a selection is quoted wherever it is made.
local SELECTING = ",v:block-DevQuoteCursor"

--- The cursor takes that colour over a selection too, which a prompt quotes as it does a hunk.
function M.cursors()
  if M.opts.cursor and vim.o.guicursor ~= "" and not vim.o.guicursor:find(SELECTING, 1, true) then
    vim.o.guicursor = vim.o.guicursor .. SELECTING
  end
end

--- Has a status line that tells of the hunk under the cursor (`require("dev").hunk()`, `.quote()`)
--- drawn again.
local function restatus()
  vim.schedule(function()
    local lualine = package.loaded["lualine"]
    if lualine then
      pcall(lualine.refresh)
    else
      vim.cmd.redrawstatus()
    end
  end)
end

--- The header of the hunk of the review the cursor is on, `hunk 2/5 · <origin>`; nil off one.
function M.header()
  return header and not header.quiet and header.text or nil
end

--- Whether the cursor is on a hunk of the review, which a prompt opened there quotes.
function M.quotable()
  return header ~= nil and not header.quiet
end

function M.highlights()
  local links = {
    DevReviewHeader = "DiagnosticWarn",
    DevReviewAdd = "DiffAdd",
    DevReviewDelete = "DiffDelete",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
  api.nvim_set_hl(0, "DevQuoteCursor", { bg = "#58a6ff", fg = "#0d1117", default = true })
  api.nvim_set_hl(0, "DevQuote", { bg = "#f2a7b8", fg = "#1b1b1b", bold = true, default = true })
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

--- What `root` reviews: outside a PR or branch context the agent's changes; in one, the walk
--- the user picked in this editor session, else the agent's changes while they hold something
--- and the GitHub diff when they do not.
--- What waits for review of the agents' changes in the tree at `root`: hunks, files; from the
--- daemon's count of its workspace when it is the workspace's one tree, else from the list of
--- the workspaces.
local function waiting(root)
  -- The tree's own count first: a home that is one of several trees has the sum of them all.
  local hunks, files = require("dev.workspace").tree_review(root)
  if hunks then
    return hunks, files
  end
  local st = conn.home(root) == root and conn.states[root]
  if st and st.review then
    return tonumber(st.review) or 0, tonumber(st.files)
  end
  return 0, nil
end

local function source_of(root)
  local c = require("dev.pr.context").github(root)
  if not c then
    return "changes"
  end
  if no_pr[root] and no_pr_for[root] ~= c then
    no_pr[root], no_pr_for[root] = nil, nil
  end
  if chosen[root] then
    return chosen[root]
  end
  if c.checkout then
    return "pr"
  end
  if no_pr[root] or waiting(root) > 0 then
    return "changes"
  end
  return "pr"
end

local function pr_name(root)
  return require("dev.pr.context").walk_name(root)
end

--- Whether the workspace of `root` has several trees: the reviews then say which one.
local function several(root)
  local w = require("dev.workspace").of(root)
  return w ~= nil and #w.trees > 1
end

--- What the messages call review `r`: `review` (`safetensors review` in a workspace of several
--- trees), or `PR #12`.
local function name(r)
  if r.source == "pr" then
    return pr_name(r.root)
  end
  return several(r.root) and require("dev.workspace").tree_name(r.root) .. " review" or "review"
end

--- File `n` of the walk of `r`: `review 3/12`, or `PR #12 · 3/12`.
local function place(r, n)
  return ("%s%s%d/%d"):format(name(r), r.source == "pr" and " · " or " ", n, r.walk.total)
end

--- Says that `r` has nothing to review, and what the other walk of its context has, with the
--- key to it: the PR's files asked first when not known.
local function say_nothing(r)
  local text = r.source == "pr" and name(r) .. ": nothing to review" or "nothing to review"
  local root = r.root
  local function say(n, where)
    if n and n > 0 then
      text = ("%s · %d file%s in %s (pick it in the review tree, <leader>af)"):format(
        text,
        n,
        n == 1 and "" or "s",
        where
      )
    end
    notify(text)
  end
  if not require("dev.pr.context").github(root) then
    return notify(text)
  end
  if r.source == "pr" then
    local hunks, files = waiting(root)
    local c = reviews[root] and reviews[root].changes
    local n = hunks > 0 and (c and c.files and not c.stale and c.left or files)
    return say(n, "the agent's changes")
  end
  local other = reviews[root] and reviews[root].pr
  if other and other.files and not other.stale and not other.loading then
    return say(other.left, pr_name(root))
  end
  conn.request(root, "dev/pr/review", { root = root }, function(err, res)
    say(not err and res and #(conn.val(res.files) or {}) or nil, pr_name(root))
  end, true)
end

local function all_done(r)
  return r.source == "pr" and name(r) .. ": every file viewed" or "review done"
end

local function draw()
  for buf in pairs(drawn) do
    if api.nvim_buf_is_valid(buf) then
      api.nvim_buf_clear_namespace(buf, ns, 0, -1)
    end
  end
  drawn = {}
  -- Told in the status line instead, by whoever puts `require("dev").hunk()` there.
  local win = M.opts.header == "winbar" and header and api.nvim_win_is_valid(header.win) and header.win or nil
  local on = M.quotable()
  if M.opts.header ~= "winbar" or on ~= quoting then
    restatus()
  end
  quoting = on
  if barred and barred ~= win and api.nvim_win_is_valid(barred) then
    pcall(api.nvim_set_option_value, "winbar", "", { scope = "local", win = barred })
  end
  barred = win
  tint(header ~= nil and not header.quiet)
  if win then
    local text = header.quiet and "" or header.text:gsub("%%", "%%%%")
    -- Refused by a window too low for a bar.
    pcall(api.nvim_set_option_value, "winbar", "%#DevReviewHeader# " .. text, { scope = "local", win = win })
  end
  -- `strict = false`: a buffer can have lost lines (reloaded after an edit) since its diff was computed.
  for _, d in ipairs(diffs) do
    -- A buffer that shows its whole diff (see `dev.diff`) has this hunk in it already.
    if api.nvim_buf_is_valid(d.buf) and not require("dev.diff").on(d.buf) then
      if #d.lines > 0 then
        api.nvim_buf_set_extmark(d.buf, ns, d.anchor - 1, 0, {
          virt_lines = d.lines,
          virt_lines_above = d.above,
          strict = false,
        })
      end
      for _, row in ipairs(d.rows) do
        api.nvim_buf_set_extmark(d.buf, ns, row - 1, 0, { line_hl_group = "DevReviewAdd", strict = false })
      end
      drawn[d.buf] = true
    end
  end
end

--- Scrolls the virtual lines of `s` into view where the window would not show them: those
--- above the first line when it is at the top, those below a line when they fall under the
--- window's last row, as do the ones of a deletion at the end of the file, which no cursor
--- move reaches.
local function reveal(s)
  if api.nvim_get_current_buf() ~= s.buf or #s.lines == 0 then
    return
  end
  if s.above then
    if s.anchor == 1 and vim.fn.line("w0") == 1 then
      vim.fn.winrestview({ topline = 1, topfill = api.nvim_win_get_height(0) })
    end
    return
  end
  local height, first = api.nvim_win_get_height(0), vim.fn.line("w0")
  local anchor = math.min(s.anchor, api.nvim_buf_line_count(s.buf))
  if anchor > vim.fn.line("w$") then
    return
  end
  -- The cursor's line stays in the window.
  local top, last = first, math.min(anchor, api.nvim_win_get_cursor(0)[1])
  while top < last do
    local shown = api.nvim_win_text_height(0, { start_row = top - 1, end_row = anchor - 1 }).all
    if shown + #s.lines <= height then
      break
    end
    top = top + 1
  end
  if top ~= first then
    vim.fn.winrestview({ topline = top })
  end
end

--- Empties the header's bar, which stays: the cursor left what it tells of.
local function hush_header()
  if header and not header.quiet then
    header.quiet = true
    draw()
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

local sync_diffs

--- Hides the inline diffs, but those of the buffers that show every hunk's when `keep_every`.
--- Those kept are computed again if their buffer changed since (a hidden buffer reloaded from
--- disk tells no event this file hears): their rows may be past its end.
local function clear_diff(keep_every)
  local kept, stale = {}, false
  for _, d in ipairs(diffs) do
    if keep_every and every[d.buf] then
      kept[#kept + 1] = d
      stale = stale or not api.nvim_buf_is_valid(d.buf) or d.tick ~= api.nvim_buf_get_changedtick(d.buf)
    elseif api.nvim_buf_is_valid(d.buf) then
      api.nvim_buf_del_extmark(d.buf, diff_ns, d.mark)
    end
  end
  diffs = kept
  if not keep_every then
    every = {}
  end
  if stale then
    return sync_diffs()
  end
  draw()
end

--- Brings the tree of the review's files up to date, if one was opened.
local function tree_changed()
  local tree = package.loaded["dev.tree"]
  if tree then
    tree.refresh()
  end
end

--- How many files the diff of the branch checked out at `root` against its base has, nil until
--- known: from its review when loaded, else asked for once (again once stale).
local function branch_files(root)
  local r = reviews[root] and reviews[root].pr
  if r and r.files and not r.stale then
    return #r.files
  end
  local c = pr_left[root] or { stale = true }
  pr_left[root] = c
  if c.stale and not c.asking then
    c.stale, c.asking = false, true
    -- Through the client there is: asking from `root` would start one for it.
    require("dev.pr.context").request("dev/pr/review", { root = root }, function(err, res)
      c.asking = false
      if not err and res then
        local files = #(conn.val(res.files) or {})
        local was = c.total
        c.files, c.total, c.number = c.files or files, files, tonumber(conn.val(res.number))
        if was ~= files then
          tree_changed()
        end
      end
    end, true)
  end
  return c.total or c.files
end

local function redraw_indicator()
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
  tree_changed()
end

--- Ends the walk of `r`: the next one numbers the hunks as they are then.
local function end_walk(r)
  -- The review tree goes on showing its files, those done checked, until a walk starts again.
  r.ended = r.walk or r.ended
  r.walk, r.n = nil, nil
  if r ~= review then
    return
  end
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
    if api.nvim_buf_is_loaded(b) and conn.is_file_buf(b) then
      local name = api.nvim_buf_get_name(b)
      if name ~= "" then
        out[conn.normal(name)] = b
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

--- Whether review `r` is of a peer's tree, whose files are not on this host.
local function remote(r)
  return require("dev.files").is(r.root .. "/")
end

--- Whether file `f` of review `r` is no longer there, rather than empty.
local function missing(r, f)
  if remote(r) then
    return not f.buf and not f.after
  end
  return not vim.uv.fs_stat(r.root .. "/" .. f.path)
end

--- The files of review `r` with hunks to review, in order, those not fetched yet included.
local function changed_files(r)
  return vim.tbl_filter(function(f)
    if f.skipped then
      return false
    end
    if not f.before then
      return f.exists
    end
    return f.cur ~= nil and f.hunks ~= nil and #f.hunks > 0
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
          if f.disk == nil and remote(r) then
            -- Nobody else writes there: what the agent left is what the file holds.
            f.disk, f.disk_nl = f.after or (f.status == "D" and {} or false), true
          elseif f.disk == nil then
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
      if not (f.before or f.skipped) and f.exists == nil then
        local path = r.root .. "/" .. f.path
        f.exists = bufs[path] ~= nil or f.status == "D" or remote(r) or vim.uv.fs_stat(path) ~= nil
      end
      if f.skipped then
        entries[#entries + 1] = { file = f, fi = fi, start = 0, skipped = f.skipped }
      elseif not f.before and f.exists then
        n = n + f.count
        entries[#entries + 1] = { file = f, fi = fi, start = 0, pending = true }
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
      return e.skipped or e.pending or e.k == 1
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
  r.ended = nil
  r.walk = { slots = {}, by_path = {}, total = 0, unseen = 0 }
  for _, f in ipairs(changed_files(r)) do
    local slot = { n = r.walk.total + 1, path = f.path }
    r.walk.total = slot.n
    r.walk.slots[slot.n], r.walk.by_path[f.path] = slot, slot
  end
  -- The files viewed before the walk are part of it: counted, and there to take back.
  for _, path in ipairs(r.viewed or {}) do
    if not r.walk.by_path[path] then
      local slot = { n = r.walk.total + 1, path = path, done = SOURCES[r.source].done }
      r.walk.total = slot.n
      r.walk.slots[slot.n], r.walk.by_path[path] = slot, slot
    end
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
  local params = { root = r.root, path = f.path, fresh = true }
  conn.request(r.root, SOURCES[r.source].file, params, function(err, res)
    if not err and res and not conn.val(res.skipped) and not r.gone then
      f.after = conn.val(res.after) and lines_of(res.after) or nil
      f.origins = conn.val(res.origins) or {}
      f.ranges = conn.val(res.lines) or {}
      f.moves = nil
    end
    done()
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

local function one_line(text)
  return vim.trim((tostring(conn.val(text) or "")):gsub("%s+", " "))
end

--- `text` after `prefix`, cut to what is left of `room` cells, within TASK_MIN..TASK_MAX.
local function prefixed(prefix, text, room)
  local width = room and room - api.nvim_strwidth(prefix) or TASK_MAX
  return prefix .. cut(one_line(text), math.max(TASK_MIN, math.min(TASK_MAX, width)))
end

--- Who made origin `o`: `you`, `Claude Code`, a subagent and its task, `lucky-bison · map the
--- review code`, or a commit, `a1b2c3d fix the parser`. The task or the subject is cut to what
--- is left of `room` cells, within TASK_MIN..TASK_MAX.
--- The session that made origin `o` but `main`, as origins name it: `oak`; nil for `main`'s.
local function session_of(o)
  local session = conn.val(o.session)
  return session ~= "main" and session or nil
end

--- An edit made outside a tool call while several sessions' turns ran: `one of: oak, main`;
--- nil for an origin known for sure.
local function one_of(o)
  local list = conn.val(o.one_of)
  if type(list) ~= "table" or #list == 0 then
    return nil
  end
  local names, seen = {}, {}
  for _, x in ipairs(list) do
    local who = session_of(x) or "main"
    if not seen[who] then
      seen[who], names[#names + 1] = true, who
    end
  end
  return "one of: " .. table.concat(names, ", ")
end

local function origin_label(o, room)
  if o.author == "user" then
    return "you"
  end
  local several = one_of(o)
  if several then
    return several
  end
  if o.author == "commit" then
    return prefixed(tostring(o.sha):sub(1, 7) .. " ", o.title, room)
  end
  local sub, session = conn.val(o.subagent), session_of(o)
  if not sub then
    return session or conn.val(o.agent) or require("dev.input").agent_name(review.root)
  end
  return prefixed((session and session .. "/" or "") .. sub.name .. " · ", sub.task, room)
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

--- The header of entry `e` for the bar of window `win`, `hunk 2/5 · <origin>`: the task or
--- subject of its origin cut to what fits in the bar. Where the walk is among the files is not
--- said again: the bar of the panel and the status line tell it.
local function header_text(e, win)
  local text = ("hunk %d/%d"):format(e.k, #e.file.hunks)
  local label = entry_label(e, api.nvim_win_get_width(win) - 2 - api.nvim_strwidth(text .. " · "))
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

--- Draws the inline diffs again: a buffer started or stopped showing its whole diff.
function M.redraw()
  draw()
end

--- Brings the inline diffs up to date with the review and the buffers as they are now: every
--- hunk's in the buffers that show them all, else those of the hunks still where they were;
--- the others go.
function sync_diffs()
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
        hush_header()
      end
    end,
  })
  autocmds[2] = api.nvim_create_autocmd("WinLeave", { buf = buf, callback = hush_header })
  autocmds[3] = api.nvim_create_autocmd({ "BufLeave", "BufWinLeave" }, { buf = buf, callback = clear_header })
  header = {
    buf = buf,
    row = anchor,
    win = win,
    file = e.file,
    k = e.k,
    text = header_text(e, win, anchor),
    autocmds = autocmds,
  }
  draw()
  for _, d in ipairs(diffs) do
    if d.entry.file == e.file and d.entry.start == e.start then
      reveal(d)
    end
  end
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
  if review.source == "pr" then
    require("dev.pr.checks").hint_stale(review.root)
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

--- Fetches the content of the files `fs` of review `r` that lack it, then calls `cb`, if any.
local function load(r, fs, cb)
  local pending = 1
  local function done()
    pending = pending - 1
    if pending == 0 and cb then
      cb()
    end
  end
  for _, f in ipairs(fs) do
    if not (f.before or f.skipped) then
      pending = pending + 1
      if f.loads then
        f.loads[#f.loads + 1] = done
      else
        f.loads = { done }
        local gen = r.gen
        conn.request(r.root, SOURCES[r.source].file, { root = r.root, path = f.path }, function(err, res)
          if gen ~= r.gen then
            -- Approved or given back meanwhile: what came may be from before; asked again at
            -- the next need.
          elseif err or not res then
            f.skipped = err and err.message or "unavailable"
          elseif conn.val(res.skipped) then
            f.skipped = res.skipped
          else
            f.before, f.before_nl = lines_of(res.before)
            f.after = conn.val(res.after) and lines_of(res.after) or nil
            f.origins = conn.val(res.origins) or {}
            f.ranges = conn.val(res.lines) or {}
          end
          r.entries = nil
          local loads = f.loads
          f.loads = nil
          for _, c in ipairs(loads) do
            c()
          end
        end)
      end
    end
  end
  done()
end

local function file_of(r, path)
  return vim.iter(r.files):find(function(x)
    return x.path == path
  end)
end

--- Fetches the content of file `slot` of the walk, then calls `cb`; and that of the few files
--- after it going `dir`.
local function prefetch(slot, dir, cb)
  local r, w = review, review.walk
  local by = {}
  for _, f in ipairs(r.files) do
    by[f.path] = f
  end
  load(r, { by[slot.path] }, cb)
  local ahead, i = {}, slot.n
  while #ahead < M.AHEAD do
    i = i + dir
    local s = w.slots[i]
    if not s then
      break
    end
    if not s.done and by[s.path] then
      ahead[#ahead + 1] = by[s.path]
    end
  end
  load(r, ahead)
end

--- Counts the moves of the walk: one that waits for a file's content goes on only if it is
--- still the last one.
local moves = 0

local step

--- Goes to file `slot` of the walk: to its first hunk, with the diff of the whole file; to
--- its top when it is done. Going `dir`, on to the next file when it turns out unchanged.
local function arrive(slot, dir)
  review.wrapped = nil
  local f = file_of(review, slot.path)
  for i, e in ipairs(entries_of(review)) do
    if e.hunk and e.file == f and not slot.done then
      jump(i)
      if e.file.buf then
        show_file(e.file.buf)
      end
      return
    end
  end
  if dir and slot.done == "gone" then
    if f and f.skipped then
      notify(("skipped %s (%s)"):format(f.path, f.skipped))
    end
    return step(dir, slot.n)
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
  local text = ("%s · %s"):format(
    place(review, slot.n),
    slot.done == "approved" and SOURCES[review.source].done or "no longer changed"
  )
  local autocmds = {}
  autocmds[1] = api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      if api.nvim_win_get_cursor(0)[1] ~= 1 then
        hush_header()
      end
    end,
  })
  autocmds[2] = api.nvim_create_autocmd("WinLeave", { buf = buf, callback = hush_header })
  autocmds[3] = api.nvim_create_autocmd({ "BufLeave", "BufWinLeave" }, { buf = buf, callback = clear_header })
  header = { buf = buf, row = 1, win = win, text = text, autocmds = autocmds }
  draw()
  redraw_indicator()
end

--- `arrive` once the content of file `slot` is in, unless the walk moved on meanwhile.
local function land(slot, dir)
  require("dev.tree").walked()
  moves = moves + 1
  local r, move = review, moves
  prefetch(slot, dir or 1, function()
    if review == r and moves == move and r.walk then
      -- A fetch that came in meanwhile has the files without their content: fetched again.
      local f = file_of(r, slot.path)
      if f and not (f.before or f.skipped) then
        return land(slot, dir)
      end
      arrive(slot, dir)
    end
  end)
end

--- The file of the walk the cursor is in, else the one the walk went to last.
local function current_slot()
  local w = review.walk
  local path = conn.normal(api.nvim_buf_get_name(0))
  for _, slot in ipairs(w.slots) do
    if abs(slot.path) == path and w.by_path[slot.path] == slot then
      return slot
    end
  end
  return review.n and w.slots[review.n]
end

--- Goes `dir` (1 or -1) files on from file number `from` of the walk, else from the one the
--- cursor is in, skipping those done. Past the end, says so and starts over from the other end
--- on the next move.
function step(dir, from)
  local w = review.walk
  if not from then
    local slot = not review.wrapped and current_slot()
    from = slot and slot.n or (dir > 0 and 0 or w.total + 1)
  end
  for i = from + dir, dir > 0 and w.total or 1, dir do
    if not w.slots[i].done then
      return land(w.slots[i], dir)
    end
  end
  clear_header()
  review.n, review.wrapped = nil, true
  local left = #changed_files(review)
  if left == 0 then
    -- A walk that approved files is done; the last of them may have gone since (a fetch that
    -- came back meanwhile).
    local approved_any = vim.iter(w.slots):any(function(s)
      return s.done == "approved"
    end)
    end_walk(review)
    if approved_any then
      notify(all_done(review))
    else
      say_nothing(review)
    end
  else
    notify(("%s: %s of the files (%s left)"):format(name(review), dir > 0 and "end" or "start", left))
  end
end

--- The review of `root` from `source`, made empty if there is none yet.
local function get(root, source)
  reviews[root] = reviews[root] or {}
  local r = reviews[root][source]
  if not r then
    r = { root = root, source = source, gen = 0, total = 0, cbs = {} }
    reviews[root][source] = r
  end
  return r
end

--- The review of `root` from its source, which becomes the one in use in its workspace.
local function state(root)
  local r = get(root, source_of(root))
  active[conn.home(root)] = root
  if review ~= r then
    clear_header()
    clear_diff()
    review = r
    tree_changed()
  end
  return r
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
    r.files, r.entries, r.inside, r.back = files, nil, nil, nil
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
      require("dev.files").reload(buf)
    end
  end
  entries_of(r)
  if r == review then
    sync_diffs()
  end
  if r.walk then
    if r.total == 0 then
      end_walk(r)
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

--- Says once that `root` has no GitHub diff to review (`why`), and reviews its changes.
local function no_pr_here(root, why)
  if not no_pr[root] then
    notify(("no GitHub diff to walk here, back to the agent's changes (%s)"):format(why))
  end
  no_pr[root], pr_left[root] = why, nil
  no_pr_for[root] = require("dev.pr.context").github(root)
  if chosen[root] == "pr" then
    chosen[root] = nil
  end
  local r = reviews[root] and reviews[root].pr
  if not r then
    return
  end
  reviews[root].pr, r.gone, r.loading = nil, true, false
  if review == r then
    state(root)
    redraw_indicator()
  end
  -- What waited goes to the changes.
  for _, cb in ipairs(r.cbs) do
    cb()
  end
end

--- The paths of the files of `r` that the editor shows review marks in, or the cursor is in,
--- and of the few the walk goes to next.
local function in_view(r)
  local out = {}
  if review ~= r or not r.files then
    return out
  end
  local w, ahead = r.walk, 0
  for i = (r.n or 0) + 1, w and w.total or 0 do
    if ahead == M.AHEAD then
      break
    end
    if not w.slots[i].done then
      out[w.slots[i].path], ahead = true, ahead + 1
    end
  end
  if header and header.file then
    out[header.file.path] = true
  end
  for _, d in ipairs(diffs) do
    out[d.entry.file.path] = true
  end
  local here = conn.normal(api.nvim_buf_get_name(0))
  if conn.under(r.root, here) then
    out[here:sub(#r.root + 2)] = true
  end
  return out
end

--- Fetches the files of the review and the content of those in view; that of the others when
--- needed.
function fetch(r)
  r.loading, r.again, r.stale = true, false, nil
  local gen = r.gen
  conn.request(r.root, SOURCES[r.source].list, { root = r.root }, function(err, res)
    if r.gone then
      return
    end
    if err and r.source == "pr" then
      return no_pr_here(r.root, err.message or "unavailable")
    end
    if err or not res then
      return fetched(r, nil)
    end
    r.number = tonumber(conn.val(res.number)) or r.number
    r.viewed = conn.val(res.viewed)
    -- Once for a PR: what is ticked viewed on GitHub is viewed here, and the other way round.
    if r.source == "pr" and r.number and not r.ticks then
      r.ticks = true
      conn.request(r.root, "dev/pr/viewed", { root = r.root }, function(failed, synced)
        if failed or r.gone or (tonumber(conn.val(synced.pulled)) or 0) == 0 then
          return
        elseif r.loading then
          r.again = true
        else
          fetch(r)
        end
      end, true)
    end
    local shown, files, wanted = in_view(r), {}, {}
    for i, item in ipairs(conn.val(res.files) or {}) do
      local f = { path = item.path, status = item.status, skipped = conn.val(item.skipped) }
      f.count = tonumber(conn.val(item.hunks)) or 1
      if shown[f.path] then
        wanted[#wanted + 1] = f
      end
      files[i] = f
    end
    load(r, wanted, function()
      if not r.gone then
        fetched(r, gen == r.gen and files or nil)
      end
    end)
  end, r.source == "pr")
end

--- Runs `cb` once the review of the current root is loaded, loading it if needed; at once on
--- the list there is while it is fetched again. With `here`, once the content of the file of
--- the current buffer is in too.
--- The root of the review the keys act on: that of the review in use in the current
--- workspace; with `here`, that of the tree of the current file when the review in use is not
--- its.
local function current_root(here)
  local home = conn.root()
  local buf = api.nvim_get_current_buf()
  if here and conn.is_file_buf(buf) and not (review and review.root == active[home] and M.in_review(buf)) then
    local tree = conn.tree(buf)
    if conn.home(tree) == home then
      return tree
    end
  end
  return active[home] or require("dev.workspace").focus(home)
end

local function with_review(cb, here, root)
  local r = state(root or current_root(here))
  local function go()
    if review ~= r then
      return with_review(cb, here, root)
    end
    local f = here and M.in_review(api.nvim_get_current_buf())
    f = f and file_of(r, f)
    if f and not f.before then
      return load(r, { f }, function()
        if review == r then
          cb()
        end
      end)
    end
    cb()
  end
  if r.files and not r.stale and not r.back then
    return go()
  end
  r.cbs[#r.cbs + 1] = go
  if not r.loading then
    fetch(r)
  end
end

--- Fetches review `r` again if it is loaded and in use; else once it is in use again.
local function refetch(r)
  if r.loading then
    r.again = true
  elseif r.files then
    if r == review then
      fetch(r)
    else
      r.stale = true
    end
  end
end

--- Fetches the reviews of the workspace of `root` again if they were loaded: a turn ended, a
--- file was saved, something was approved, or the daemon's count changed.
function M.refresh(root)
  local home = conn.home(root)
  for at, c in pairs(pr_left) do
    if conn.home(at) == home then
      c.stale = true
    end
  end
  for at, rs in pairs(reviews) do
    if conn.home(at) == home then
      for _, r in pairs(rs) do
        refetch(r)
      end
    end
  end
  -- The walk in use follows what the agent has, unless the user picked one.
  if review and conn.home(review.root) == home and review.source ~= source_of(review.root) then
    with_review(redraw_indicator, nil, review.root)
  end
  tree_changed()
end

--- The editor looks at another tree of the workspace at `home`: its review is the one in use.
function M.focus_changed(home)
  local root = require("dev.workspace").focus(home)
  local was = active[home]
  -- An empty review is not made the one in use while the one in use still has files.
  if was and was ~= root and waiting(root) == 0 and (branch_files(root) or 0) == 0 and waiting(was) > 0 then
    return
  end
  if was ~= root then
    active[home] = root
    if review and conn.home(review.root) == home then
      clear_header()
      clear_diff()
    end
    redraw_indicator()
  end
end

--- Goes to the next (`dir` = 1) or previous (-1) file of the review of the current root, or to
--- its file number `nth` when given. A walk starts at its first file, wherever the cursor is.
function M.go(dir, nth)
  with_review(function()
    entries_of(review)
    if review.total == 0 then
      end_walk(review)
      return say_nothing(review)
    end
    -- A walk the review tree numbered was not walked yet.
    local fresh = not (review.walk and review.n)
    start_walk(review)
    if nth and nth > 0 then
      return land(review.walk.slots[math.min(nth, review.walk.total)])
    end
    step(dir, fresh and dir > 0 and 0 or nil)
  end)
end

--- The walk of the review in use, for a list of its files: `{ root, name, slots, n? }`, `slots`
--- as `sync_walk` keeps them, `n` the number of the file the walk is at. Without a walk, nil, what there is instead and the root of the review.
function M.walk()
  local r = review
  if not r then
    return nil, "no review yet"
  end
  local title = r.source == "pr" and name(r) or "agent's changes"
  if not r.walk then
    return nil,
      r.files and (r.total == 0 and title .. ": nothing to review" or title .. ": no walk yet") or "loading…",
      r.root
  end
  return { root = r.root, name = title, slots = r.walk.slots, n = r.n }
end

--- Starts a walk of the review of `root` (default: the current one) unless one runs.
function M.walk_start(root)
  with_review(function()
    entries_of(review)
    if review.total > 0 then
      start_walk(review)
    end
    tree_changed()
  end, nil, root)
end

--- Goes to file number `n` of the walk of the review in use.
function M.visit(n)
  local slot = review and review.walk and review.walk.slots[n]
  if slot then
    land(slot)
  end
end

--- Goes to the next (`dir` = 1) or previous (-1) hunk of the file of the current buffer,
--- going round within it.
function M.hunk(dir)
  with_review(function()
    local path = conn.normal(api.nvim_buf_get_name(0))
    local mine = {}
    for i, e in ipairs(entries_of(review)) do
      if e.hunk and abs(e.file.path) == path then
        mine[#mine + 1] = i
      end
    end
    if #mine == 0 then
      return notify("no review hunk in this file")
    end
    start_walk(review)
    if #mine == 1 then
      notify(name(review) .. ": the only hunk of this file")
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
  end, true)
end

--- The review hunk under the cursor of the current window, if any.
--- The root of the review shown, and the number of its PR when it is a PR's.
function M.shown()
  if review then
    return review.root, review.source == "pr" and review.number or nil
  end
end

function M.hunk_at_cursor()
  if not (review and review.files) then
    return nil
  end
  local buf = api.nvim_get_current_buf()
  local name = conn.normal(api.nvim_buf_get_name(buf))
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
  if not (header and not header.quiet and header.file == f and api.nvim_win_is_valid(header.win)) then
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

--- Number of files to review in `root` from its source, nil while unknown: from the review when
--- it is loaded, else for the changes the daemon's count, for a PR from a list request once
--- stale (on entering the root, after an approval, a save, a turn).
local function files_left(root)
  local source = source_of(root)
  local r = reviews[root] and reviews[root][source]
  if source == "pr" then
    if r and r.files then
      return r.left
    end
    -- A review made and not loaded yet says nothing: the count is asked for by itself.
    local c = pr_left[root] or { stale = true }
    pr_left[root] = c
    if c.stale and not c.asking then
      c.stale, c.asking = false, true
      conn.request(root, "dev/pr/review", { root = root }, function(err, res)
        c.asking = false
        if err then
          return no_pr_here(root, err.message or "unavailable")
        end
        if res then
          c.files, c.number = #(conn.val(res.files) or {}), tonumber(conn.val(res.number))
          redraw_indicator()
        end
      end, true)
    end
    return c.files
  end
  local hunks, files = waiting(root)
  if hunks == 0 then
    return nil
  end
  if r and r.files then
    return r.left
  end
  return files
end

--- Sends `params` to the approval request of the source of `r`, then fetches it again.
local function send_approval(r, params)
  r.gen = r.gen + 1
  local gen = r.gen
  params.root = r.root
  conn.request(r.root, SOURCES[r.source].approve, params, function(err, res)
    local left = not err and res and tonumber(conn.val(res.hunks))
    -- Answers may come in another order than the approvals: the count is the last one's.
    if r.source == "changes" and left and gen == r.gen and conn.home(r.root) == r.root then
      local st = conn.state(r.root)
      st.review, st.files = left, tonumber(conn.val(res.files))
      redraw_indicator()
    end
    if r.source == "pr" and pr_left[r.root] then
      pr_left[r.root].stale = true
    end
    if not r.gone then
      refetch(r)
    end
  end)
end

--- Marks file `f` of the walk approved (viewed): it keeps its number.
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
    end_walk(review)
    return notify(all_done(review))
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
  with_review(function()
    local picked = {}
    if first then
      local path = conn.normal(api.nvim_buf_get_name(0))
      local count = api.nvim_buf_line_count(0)
      for _, e in ipairs(entries_of(review)) do
        if e.hunk and abs(e.file.path) == path then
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
  end, true)
end

--- Approves every hunk of the file of the current buffer (its text, or its removal), then goes
--- to the next file.
function M.approve_file()
  with_review(function()
    local path = conn.normal(api.nvim_buf_get_name(0))
    entries_of(review)
    local f = vim.iter(review.files):find(function(x)
      return abs(x.path) == path
    end)
    if not (f and f.cur and not f.skipped and #f.hunks > 0) then
      return notify("nothing to review in this file")
    end
    local gone = #f.cur == 0 and missing(review, f)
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
  end, true)
end

--- Approves the whole working tree of the current root (marks the whole PR viewed), once
--- confirmed.
function M.approve_all()
  local root = current_root()
  local n = files_left(root)
  local files = n and count_text(n):gsub(" to review$", "")
  local question
  if source_of(root) == "pr" then
    question = ("dev: mark all %sof %s viewed?"):format(files and files .. " " or "", pr_name(root))
  else
    question = files and ("dev: approve all %s?"):format(files) or "dev: approve all?"
  end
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
    notify(all_done(r))
  end)
end

--- Who made origin `o`, for the list: `you`, an agent, a subagent, or a commit and its subject.
local function origin_name(o)
  if o.author == "commit" then
    return prefixed(tostring(o.sha):sub(1, 7) .. " ", o.title, TASK_MIN)
  end
  if one_of(o) then
    return one_of(o)
  end
  local sub, session = conn.val(o.subagent), session_of(o)
  return o.author == "user" and "you"
    or sub and (session and session .. "/" or "") .. sub.name
    or session
    or conn.val(o.agent)
    or require("dev.input").agent_name(review.root)
end

--- The parts of the line of file `slot` of the walk in the list: whether it is done, the line
--- to show it at (its first hunk's), and the rest: `+12 -4  5 hunks  Claude Code, you`, or why
--- it is done.
local function list_parts(slot)
  if slot.done then
    return true, 1, slot.done == "approved" and SOURCES[review.source].done or "no longer changed"
  end
  local adds, dels, hunks, line, names, seen = 0, 0, 0, nil, {}, {}
  for _, e in ipairs(review.entries) do
    if e.hunk and e.file.path == slot.path then
      adds, dels, hunks = adds + e.hunk[4], dels + e.hunk[2], hunks + 1
      line = line or math.max(1, math.min(e.start, #e.file.cur))
      for _, o in ipairs(origins_of(e.file, e.hunk)) do
        local who = origin_name(e.file.origins[o])
        if not seen[who] then
          seen[who], names[#names + 1] = true, who
        end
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
    prompt = ("dev %s> "):format(name(review)),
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
    local r = review
    load(r, r.files, function()
      if review ~= r then
        return
      end
      entries_of(r)
      if r.total == 0 then
        end_walk(r)
        return say_nothing(r)
      end
      start_walk(r)
      local waiting = 1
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
          prompt = ("dev %s> "):format(name(r)),
          kind = "dev.review",
          format_item = function(slot)
            local done, _, rest = list_parts(slot)
            return ("%s %" .. width .. "d  %s  %s"):format(done and "✓" or " ", slot.n, slot.path, rest)
          end,
        }, on_choice)
      end
      -- Hunks the agent made since the fetch get their origin first.
      local asked = {}
      for _, e in ipairs(r.entries) do
        if e.hunk and not asked[e.file] and unseen(e.file, e.hunk) then
          asked[e.file] = true
          waiting = waiting + 1
          reattribute(r, e.file, show)
        end
      end
      show()
    end)
  end)
end

--- The float of the commit last shown.
local commit_win

--- Shows commit `o` (`git show --stat --patch`), as far as it touches `path` of `root`, in a
--- float, in place of the one shown before; `q` or `<Esc>` closes it.
local function show_commit(root, o, path)
  local sha = tostring(o.sha)
  vim.system({ "git", "show", "--stat", "--patch", sha, "--", path }, { cwd = root, text = true }, function(res)
    vim.schedule(function()
      if res.code ~= 0 then
        return notify(("cannot show %s: %s"):format(sha:sub(1, 7), vim.trim(res.stderr or "")))
      end
      local lines = vim.split(res.stdout, "\n", { plain = true, trimempty = true })
      local buf = api.nvim_create_buf(false, true)
      api.nvim_buf_set_lines(buf, 0, -1, false, lines)
      vim.bo[buf].modifiable = false
      vim.bo[buf].bufhidden = "wipe"
      vim.bo[buf].filetype = "diff"
      local width = math.max(20, math.min(vim.o.columns - 4, 100))
      local height = math.max(1, math.min(#lines, vim.o.lines - 6))
      if commit_win and api.nvim_win_is_valid(commit_win) then
        api.nvim_win_close(commit_win, true)
      end
      commit_win = api.nvim_open_win(buf, true, {
        relative = "editor",
        row = math.floor((vim.o.lines - height) / 2) - 1,
        col = math.floor((vim.o.columns - width) / 2),
        width = width,
        height = height,
        border = "rounded",
        style = "minimal",
        title = (" %s "):format(prefixed(sha:sub(1, 7) .. " ", o.title, width - 12)),
        title_pos = "center",
      })
      require("dev.pr.util").transient(commit_win)
      for _, lhs in ipairs({ "q", "<Esc>" }) do
        vim.keymap.set("n", lhs, "<Cmd>close<CR>", { buf = buf, nowait = true, desc = "dev: close the commit" })
      end
    end)
  end)
end

--- The origin `origin` goes to next, by hunk: `{ file, start, i }`.
local cycle

--- Shows what made the review hunk under the cursor (else the current one): puts the cursor of
--- the transcript on its edit (the line of its tool call, of the subagent that made it, else
--- the prompt of its turn), or shows its commit; again on the same hunk, its next origin.
function M.origin()
  local e = M.hunk_at_cursor() or current_entry()
  if not e then
    return notify("no review hunk here")
  end
  local list = origins_of(e.file, e.hunk)
  if #list == 0 then
    return notify(name(review) .. ": no known origin for this change")
  end
  local i = 1
  if cycle and cycle.file == e.file and cycle.start == e.start then
    i = cycle.i % #list + 1
  end
  cycle = { file = e.file, start = e.start, i = i }
  local o = e.file.origins[list[i]]
  if o.author == "user" then
    return notify(
      review.source == "pr" and name(review) .. ": this change is not committed"
        or "review: this change is your own edit"
    )
  end
  local root = review.root
  if o.author == "commit" then
    return show_commit(root, o, e.file.path)
  end
  if one_of(o) then
    return notify(("review: made while several turns ran, by %s"):format(one_of(o)))
  end
  local sessions = require("dev.sessions")
  local session = conn.val(o.session) or sessions.MAIN
  -- The transcripts are the workspace's.
  root = conn.home(root)
  local known = vim.iter(sessions.list(root)):any(function(s)
    return s.name == session
  end)
  if not known then
    return notify(("review: session %s that made it is gone"):format(session))
  end
  -- In the transcript of the session that made it, shown first (its replay comes first when
  -- it was never shown).
  sessions.switch(root, session, function()
    local key = sessions.key(root, session)
    local activity = require("dev.activity")
    local sub, tool, turn = conn.val(o.subagent), conn.val(o.tool), tonumber(conn.val(o.turn))
    local row
    if tool then
      row = activity.tool_row(key, sub and sub.id or tool)
      if not row then
        return notify("review: that edit is no longer in the transcript")
      end
    else
      row = turn and activity.prompt_row(key, turn)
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
  end)
end

--- The path of the file of review `r` that `buf` shows, false if none; cached, the bar asks at
--- every redraw.
local function inside(r, buf)
  if not (r and r.files) then
    return false
  end
  r.inside = r.inside or {}
  if r.inside[buf] == nil then
    local path = conn.normal(api.nvim_buf_get_name(buf))
    local f = vim.iter(r.files):find(function(x)
      return r.root .. "/" .. x.path == path
    end)
    r.inside[buf] = f and f.path or false
  end
  return r.inside[buf]
end

--- The path of the file of the review in use that `buf` shows, false if none.
function M.in_review(buf)
  return inside(review, buf)
end

--- Starts the numbering of the walk over, from the hunks as they are now.
function M.restart()
  if review and review.walk then
    clear_header()
    end_walk(review)
  end
  if review then
    review.ended = nil
  end
  notify(("%s: numbered again at the next move"):format(review and name(review) or "review"))
end

--- The trees at `roots` are no longer of a workspace: what was known of their reviews goes with
--- them. A tree made later in the directory of one, for another PR, starts with nothing viewed.
function M.trees_left(roots)
  for _, root in ipairs(roots) do
    for _, r in pairs(reviews[root] or {}) do
      if r.walk then
        end_walk(r)
      end
      r.gone, r.loading = true, false
      if review == r then
        clear_header()
        clear_diff()
        review = nil
      end
    end
    reviews[root], pr_left[root], no_pr[root], no_pr_for[root], chosen[root] = nil, nil, nil, nil, nil
    for home, at in pairs(active) do
      if at == root then
        active[home] = nil
      end
    end
  end
  if #roots > 0 then
    tree_changed()
    redraw_indicator()
  end
end

--- The context at `root` changed what it is (a branch whose PR now exists): its GitHub walk is
--- asked again.
function M.context_changed(root)
  pr_left[root], no_pr[root] = nil, nil
  local r = reviews[root] and reviews[root].pr
  if r then
    refetch(r)
  end
  redraw_indicator()
end

--- What the bar and the statusline say about the review of `root`: the place in the walk, else
--- the number of files waiting; nil when none waits.
function M.indicator(home)
  local root = active[home] or require("dev.workspace").focus(home)
  local r = reviews[root] and reviews[root][source_of(root)]
  local path = r and r.walk and inside(r, api.nvim_get_current_buf())
  local slot = path and r.walk.by_path[path]
  if slot then
    local text = place(r, slot.n)
    return r.walk.unseen > 0 and ("%s · %d new"):format(text, r.walk.unseen) or text
  end
  local n = files_left(root)
  if source_of(root) == "pr" then
    -- The bar says which walk the keys drive, also when nothing is left in it.
    local what = n == nil and "…" or n == 0 and "every file viewed" or count_text(n)
    return ("%s: %s%s"):format(pr_name(root), what, require("dev.pr.checks").brief(root))
  end
  if not (n and n > 0) then
    return nil
  end
  return several(root) and ("%s: %s"):format(require("dev.workspace").tree_name(root), count_text(n)) or count_text(n)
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
  return require("dev.sessions").busy(root)
end

--- Reports saves of files under a root whose turn is running to the daemon (`dev/saved`), so
--- that it can tell the user's edits from the agent's, and fetches a loaded review again after
--- a save. Never fails a save.
--- Shows the header of the hunk of the review in use the cursor is on, as a jump to it does;
--- on every move of the cursor, so what it costs in a buffer that is no file of the review is
--- one lookup.
function M.cursor_moved()
  local buf = api.nvim_get_current_buf()
  local path = review and review.files and inside(review, buf)
  local f = path and file_of(review, path)
  if not (f and f.before) then
    return
  end
  if f.buf ~= buf or f.tick ~= api.nvim_buf_get_changedtick(buf) or not f.hunks then
    entries_of(review)
  end
  local win = api.nvim_get_current_win()
  local row, count = api.nvim_win_get_cursor(win)[1], api.nvim_buf_line_count(buf)
  for k, h in ipairs(f.hunks or {}) do
    local first, last, anchor = span(h, count)
    if row >= first and row <= last then
      if header and header.win == win and header.file == f and header.k == k and not header.quiet then
        return
      end
      clear_header()
      header = {
        buf = buf,
        row = anchor,
        win = win,
        file = f,
        k = k,
        text = header_text({ file = f, hunk = h, k = k }, win),
        autocmds = {
          api.nvim_create_autocmd("WinLeave", { buf = buf, callback = hush_header }),
          api.nvim_create_autocmd({ "BufLeave", "BufWinLeave" }, { buf = buf, callback = clear_header }),
        },
      }
      return draw()
    end
  end
  if header and header.buf == buf and header.file then
    hush_header()
  end
end

function M.setup(group)
  local entered
  api.nvim_create_autocmd("CursorMoved", {
    group = group,
    callback = M.cursor_moved,
  })
  api.nvim_create_autocmd("BufEnter", {
    group = group,
    callback = function(ev)
      -- What is left of a PR is asked again on entering its root (after a context switch too).
      local root = conn.is_file_buf(ev.buf) and conn.tree(ev.buf)
      if root and root ~= entered then
        entered = root
        if pr_left[root] then
          pr_left[root].stale = true
        end
      end
      local path = M.in_review(ev.buf)
      local f = path and file_of(review, path)
      if f and not f.before then
        -- For the hunk under the cursor.
        load(review, { f })
      end
      -- The bar shows the place in the walk only in the files of the review.
      if review and review.walk then
        redraw_indicator()
      end
    end,
  })
  -- A reload from disk (`:checktime`) changes a buffer without TextChanged when it is hidden.
  api.nvim_create_autocmd({ "TextChanged", "InsertLeave", "BufEnter", "FileChangedShellPost" }, {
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
        local path = conn.normal(vim.fn.fnamemodify(ev.match, ":p"))
        local root = conn.tree(ev.buf)
        if not (conn.under(root, path) and working(conn.home(root))) then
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

-- The review tree's side: every review of a workspace, each a node.

--- The reviews of the workspace at `home`, in order: per tree its agent's changes, then the
--- GitHub diff of each PR (or branch) of its stack. A node: `{ key, source, home, tree, root?,
--- link?, repo? }`, `root` being where it is reviewed: the tree for its own checked-out branch,
--- a review checkout once asked for, nil before.
function M.nodes(home)
  local ws, context = require("dev.workspace"), require("dev.pr.context")
  local out = {}
  for _, t in ipairs(ws.trees(home)) do
    out[#out + 1] = { key = "changes\0" .. t.path, source = "changes", home = home, tree = t, root = t.path }
    local stack, here = t.stack or {}, ws.checked_out(t)
    local c = context.github(t.path)
    if #stack == 0 and c then
      here = { branch = c.branch, base = c.base, pr = c.number, state = c.state, draft = c.draft }
      stack = { here }
    end
    local repo = t.repo or c and c.repo
    for _, l in ipairs(stack) do
      local root = l == here and t.path or l.pr and repo and ws.checkout_of(repo, l.pr) or nil
      -- A branch without a PR is listed once its diff against its base has something.
      if l.pr or (root and (branch_files(root) or 0) > 0) then
        out[#out + 1] = {
          key = l.pr and repo and ("pr\0%s#%d"):format(repo:lower(), l.pr)
            or ("branch\0%s\0%s"):format(t.path, l.branch),
          source = "pr",
          home = home,
          tree = t,
          root = root,
          link = l,
          repo = repo,
        }
      end
    end
  end
  return out
end

--- The review of `node`, if it was loaded.
function M.of_node(node)
  return node.root and reviews[node.root] and reviews[node.root][node.source]
end

--- Whether `node` is the review in use in its workspace.
function M.is_active(node)
  local root = active[node.home] or require("dev.workspace").focus(node.home)
  return node.root == root and source_of(root) == node.source
end

--- How many files of `node` are left, and how many it has, as far as known.
function M.node_counts(node)
  local r = M.of_node(node)
  local w = r and (r.walk or r.ended)
  if w and not r.stale then
    local left = 0
    for _, slot in ipairs(w.slots) do
      left = left + ((w.by_path[slot.path] == slot and not slot.done) and 1 or 0)
    end
    return left, vim.tbl_count(w.by_path)
  end
  if r and r.files and not r.stale then
    return r.left or #r.files, nil
  end
  if node.source == "changes" then
    local hunks, files = waiting(node.root)
    return hunks > 0 and files or 0, nil
  end
  local c = node.root and pr_left[node.root]
  return c and c.files, nil
end

--- The walk of `node` to show: its slots, the place it is at; nil when there is none.
function M.node_walk(node)
  local r = M.of_node(node)
  local w = r and (r.walk or r.ended)
  return w
    and {
      slots = w.slots,
      by_path = w.by_path,
      n = r.walk and r == review and r.n or nil,
      done = SOURCES[node.source].done,
    }
end

--- Calls `cb(root)` with where `node` is reviewed, asking the daemon for a review checkout of
--- its PR first when its head is checked out nowhere it knows.
local function resolve(node, cb)
  if node.root then
    return cb(node.root)
  end
  local l = node.link
  if not (l and l.pr and node.repo) then
    return notify(("%s is not checked out anywhere: nothing to review yet"):format(l and l.branch or "?"))
  end
  notify(("checking out %s#%d for its review…"):format(node.repo, l.pr))
  require("dev.pr.context").request("dev/pr/checkout", { repo = node.repo, number = l.pr }, function(err, res)
    if err or not res then
      return notify(("no review of %s#%d: %s"):format(node.repo, l.pr, err and err.message or "no answer"))
    end
    local path = vim.fs.normalize(res.path)
    if conn.val(res.checkout) then
      require("dev.workspace").add_checkout(path, node.home, node.repo, l.pr)
    end
    node.root = path
    cb(path)
  end, true)
end

--- Runs `cb(r)` once review `r` of `root` from `source` is loaded and walked (numbered), without
--- making it the one in use.
local function loaded(root, source, cb)
  local r = get(root, source)
  local function go()
    if r.files and not r.walk then
      start_walk(r)
    end
    cb(r)
  end
  if r.files and not r.stale then
    return go()
  end
  r.cbs[#r.cbs + 1] = go
  if not r.loading then
    fetch(r)
  end
end

--- Loads the files of `node` (its PR checked out for review first if needed), then `cb()`.
function M.expand(node, cb)
  resolve(node, function(root)
    loaded(root, node.source, function()
      tree_changed()
      if cb then
        cb()
      end
    end)
  end)
end

--- Makes the review of `node` the one in use in its workspace, and what the PR commands act on.
local function use(node, root)
  -- A choice only where there is one.
  if require("dev.pr.context").github(root) then
    chosen[root] = node.source
  end
  if node.source == "pr" then
    no_pr[root] = nil
    if root ~= node.tree.path then
      require("dev.pr.threads").fetch(root, false)
    end
  end
  require("dev.workspace").set_focus(node.home, root)
end

--- The review in use in the workspace at `home`, to keep across editor sessions: `{ root, source? }`;
--- nil when none was picked.
function M.in_use(home)
  local root = require("dev.workspace").focused(home)
  return root and { root = root, source = chosen[root] } or nil
end

--- Makes the review `kept` (of `M.in_use`) the one in use in the workspace at `home`.
function M.set_in_use(home, kept)
  if type(kept.root) ~= "string" then
    return
  end
  if kept.source == "pr" or kept.source == "changes" then
    chosen[kept.root] = kept.source
  end
  require("dev.workspace").set_focus(home, kept.root)
end

--- Makes `node` the review in use in its workspace, without going anywhere.
function M.select_node(node)
  resolve(node, function(root)
    use(node, root)
    with_review(redraw_indicator, nil, root)
  end)
end

--- Makes `node` the review in use in its workspace and goes to its file `path` (to its first
--- file left without one).
function M.open_node(node, path)
  resolve(node, function(root)
    use(node, root)
    with_review(function()
      entries_of(review)
      start_walk(review)
      local slot = path and review.walk.by_path[path]
      if not slot then
        if review.total == 0 then
          return say_nothing(review)
        end
        return step(1, 0)
      end
      land(slot)
    end, nil, root)
  end)
end

--- The paths of `paths` that `r` reviews; approved or viewed (`done`) ones included.
local function known_paths(r, paths)
  local w = r.walk or r.ended
  return vim.tbl_filter(function(p)
    return file_of(r, p) ~= nil or (w and w.by_path[p] ~= nil)
  end, paths)
end

--- Approves (marks viewed) the files `paths` of `r` as the work tree has them, in one request.
local function approve_paths(r, paths, tries)
  local function wanted()
    return vim.tbl_filter(function(f)
      return vim.tbl_contains(paths, f.path) and not f.skipped
    end, r.files or {})
  end
  local fs = wanted()
  if #fs == 0 then
    return notify("nothing to approve there")
  end
  load(r, fs, function()
    -- A fetch that came in meanwhile has the files without their content: fetched again.
    fs = wanted()
    if (tries or 0) < 3 and vim.iter(fs):any(function(f)
      return not (f.before or f.skipped)
    end) then
      return approve_paths(r, paths, (tries or 0) + 1)
    end
    entries_of(r)
    local files = {}
    for _, f in ipairs(fs) do
      if f.before and f.cur and #f.hunks > 0 then
        local gone = #f.cur == 0 and missing(r, f)
        files[#files + 1] = { path = f.path, content = gone and vim.NIL or content(f.cur, f.cur_nl) }
        f.before, f.before_nl, f.hunks = f.cur, f.cur_nl, nil
        local slot = r.walk and r.walk.by_path[f.path]
        if slot then
          slot.done = "approved"
        end
      end
    end
    if #files == 0 then
      return notify("nothing to approve there")
    end
    r.entries = nil
    entries_of(r)
    if r == review then
      clear_header()
      sync_diffs()
    end
    send_approval(r, { files = files })
    notify(
      ("%s %d file%s"):format(r.source == "pr" and "marked viewed" or "approved", #files, #files == 1 and "" or "s")
    )
    redraw_indicator()
  end)
end

local UNAPPROVE = { changes = "dev/unapprove", pr = "dev/pr/unapprove" }

--- Takes back the approval (the viewed mark) of the files `paths` of `r`: their changes wait
--- for review again, under the numbers they had.
local function unapprove_paths(r, paths)
  conn.request(r.root, UNAPPROVE[r.source], { root = r.root, files = paths }, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        return notify("this daemon cannot take an approval back: update it and :DevRestart")
      end
      return notify(message)
    end
    local back = conn.val(res and res.unapproved) or {}
    if #back == 0 then
      return notify(r.source == "pr" and "none of them was viewed" or "none of them was approved")
    end
    if not r.walk and r.ended then
      r.walk, r.ended = r.ended, nil
    end
    for _, p in ipairs(back) do
      local f = file_of(r, type(p) == "table" and p.path or p)
      if f then
        f.before, f.hunks = nil, nil
      end
    end
    -- Its files are those of before until the list comes again.
    r.entries, r.back = nil, true
    for _, p in ipairs(back) do
      local slot = r.walk and r.walk.by_path[type(p) == "table" and p.path or p]
      if slot and slot.done then
        slot.done, slot.new = nil, nil
      end
    end
    if r.source == "changes" and conn.home(r.root) == r.root and tonumber(conn.val(res.hunks)) then
      local st = conn.state(r.root)
      st.review, st.files = tonumber(conn.val(res.hunks)), tonumber(conn.val(res.files))
    end
    r.gen = r.gen + 1
    if r.loading then
      r.again = true
    else
      fetch(r)
    end
    notify(
      ("%s %d file%s"):format(
        r.source == "pr" and "marked not viewed" or "took back the approval of",
        #back,
        #back == 1 and "" or "s"
      )
    )
    redraw_indicator()
  end, true)
end

--- Approves (`approve`) the files `paths` of `node`, or takes their approval back.
function M.mark(node, paths, approve)
  resolve(node, function(root)
    loaded(root, node.source, function(r)
      paths = known_paths(r, paths)
      if #paths == 0 then
        return notify("no file of that review there")
      end
      if approve then
        approve_paths(r, paths)
      else
        unapprove_paths(r, paths)
      end
    end)
  end)
end

--- Takes back the approval of the file of the current buffer in the review in use.
function M.unapprove_file()
  with_review(function()
    local path = conn.normal(api.nvim_buf_get_name(0))
    if not conn.under(review.root, path) then
      return notify("this file is not in the review")
    end
    unapprove_paths(review, { path:sub(#review.root + 2) })
  end, true)
end

return M
