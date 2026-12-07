local api = vim.api

local M = {}

-- `ns` holds the marks that track tool-call, plan and permission lines; `hl_ns` holds highlights.
local ns = api.nvim_create_namespace("dev.activity")
local hl_ns = api.nvim_create_namespace("dev.activity.hl")

local function val(x)
  if x == vim.NIL then
    return nil
  end
  return x
end

---@type table<string, table>
local views = {}

-- Display cells of a tool call's description shown while the cursor is not on its line.
local TOOL_WIDTH = 60

-- Item of a work block that stands for a run of thought lines.
local THOUGHT = {}

local tool_icons = { pending = "○", in_progress = "●", completed = "✓", failed = "✗" }
local tool_hl = {
  pending = "DevPending",
  in_progress = "DevRunning",
  completed = "DevDone",
  failed = "DevFailed",
}

-- How far the background of the user's prompts goes from Normal's background to its
-- foreground: enough to tell them from the agent's text in any colorscheme, light or dark.
local PROMPT_TINT = 0.07

--- `Normal`'s background tinted towards its foreground; nil when the colorscheme sets neither
--- (a transparent background, for one).
local function prompt_background()
  local normal = api.nvim_get_hl(0, { name = "Normal", link = false })
  if not (normal.bg and normal.fg) then
    return nil
  end
  local out = 0
  for shift = 16, 0, -8 do
    local bg, fg = bit.band(bit.rshift(normal.bg, shift), 255), bit.band(bit.rshift(normal.fg, shift), 255)
    out = out * 256 + math.floor(bg + (fg - bg) * PROMPT_TINT + 0.5)
  end
  return out
end

function M.highlights()
  local band = prompt_background()
  if band then
    local comment = api.nvim_get_hl(0, { name = "Comment", link = false })
    api.nvim_set_hl(0, "DevPrompt", { bg = band, default = true })
    api.nvim_set_hl(0, "DevPromptStat", { bg = band, fg = comment.fg, default = true })
  else
    api.nvim_set_hl(0, "DevPrompt", { link = "CursorLine", default = true })
    api.nvim_set_hl(0, "DevPromptStat", { link = "Comment", default = true })
  end
  local links = {
    DevPromptMark = "Title",
    DevFooter = "Comment",
    DevThought = "Comment",
    DevPending = "Comment",
    DevRunning = "DiagnosticWarn",
    DevDone = "DiagnosticOk",
    DevFailed = "DiagnosticError",
    DevError = "DiagnosticError",
    DevPermission = "DiagnosticInfo",
    DevFold = "Comment",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local function oneline(s)
  return (tostring(s):gsub("\r?\n", " "))
end

local function rel(root, path)
  if path:sub(1, #root + 1) == root .. "/" then
    return path:sub(#root + 2)
  end
  return path
end

local function reset(v)
  v.tools, v.marks, v.perms = {}, {}, {}
  v.plan, v.stream, v.empty = nil, nil, true
  v.blocks, v.block, v.folds, v.fold_sig = {}, nil, nil, nil
  v.prompts, v.queue, v.expanded = {}, {}, nil
end

local function done(t)
  return t.status == "completed" or t.status == "failed"
end

--- Adds `item` (a tool call or THOUGHT) at `row` to the open work block, opening one if needed.
--- A work block is a run of consecutive thought and tool-call lines; its lines above the first
--- unfinished tool call are one fold, so that only what is still running stays on screen.
local function block_add(v, row, item)
  local b = v.block
  if not b then
    b = { mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, { right_gravity = false }), items = {} }
    v.block = b
    v.blocks[#v.blocks + 1] = b
  end
  b.items[#b.items + 1] = item
end

--- Closes the open work block at the last line; call before appending anything else.
local function block_end(v)
  local b = v.block
  if b then
    b.last = api.nvim_buf_set_extmark(v.buf, ns, api.nvim_buf_line_count(v.buf) - 1, 0, {})
    v.block = nil
  end
end

local function mark_row(v, mark)
  return api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1]
end

--- The folds of the view as `{ first, last, block, count }`, with 1-based lines and `count`
--- the number of the block's items inside the fold; also `v.fold_levels`, their 'foldexpr' values.
local function folds(v)
  if v.folds then
    return v.folds
  end
  local list, levels = {}, {}
  for _, b in ipairs(v.blocks) do
    local first = mark_row(v, b.mark) + 1
    local last = b.last and mark_row(v, b.last) + 1 or api.nvim_buf_line_count(v.buf)
    local count = 0
    for _, item in ipairs(b.items) do
      if item ~= THOUGHT and not done(item) then
        last = mark_row(v, item.mark)
        break
      end
      count = count + 1
    end
    if last >= first then
      list[#list + 1] = { first, last, b, count }
      levels[first] = ">1"
      for l = first + 1, last do
        levels[l] = "1"
      end
    end
  end
  v.folds, v.fold_levels = list, levels
  return list
end

--- 'foldexpr' of a conversation window.
function M.foldexpr()
  local v = views[vim.b.dev_root]
  if not v then
    return "0"
  end
  folds(v)
  return v.fold_levels[vim.v.lnum] or "0"
end

--- 'foldtext' of a conversation window: what the folded part of a work block did.
function M.foldtext()
  local v = views[vim.b.dev_root]
  local fold
  for _, f in ipairs(v and folds(v) or {}) do
    fold = fold or (f[1] == vim.v.foldstart and f)
  end
  if not fold then
    return vim.fn.foldtext()
  end
  local b = fold[3]
  local order, counts, failed = {}, {}, 0
  for i = 1, fold[4] do
    local item = b.items[i]
    local label = item == THOUGHT and "thought" or item.tool_kind or "tool"
    if not counts[label] then
      order[#order + 1] = label
    end
    counts[label] = (counts[label] or 0) + 1
    if item ~= THOUGHT and item.status == "failed" then
      failed = failed + 1
    end
  end
  local parts = {}
  for i, label in ipairs(order) do
    parts[i] = ("%s %d"):format(label, counts[label])
  end
  local text = "▸ " .. table.concat(parts, " · ")
  if v.block == b and v.stream == "thought" and b.items[#b.items] == THOUGHT and fold[4] == #b.items then
    text = text .. "  thinking…"
  end
  local chunks = { { text, "DevFold" } }
  if failed > 0 then
    chunks[2] = { ("  ✗ %d failed"):format(failed), "DevFailed" }
  end
  return chunks
end

local function editor_win(win)
  return win ~= 0
    and api.nvim_win_is_valid(win)
    and api.nvim_win_get_config(win).relative == ""
    and not require("dev.panel").owns(win)
end

--- The window to open a location in: the previous window unless it is part of the panel,
--- else the first other window of the tabpage; nil when there is none.
local function target_win()
  local prev = vim.fn.win_getid(vim.fn.winnr("#"))
  if editor_win(prev) then
    return prev
  end
  for _, w in ipairs(api.nvim_tabpage_list_wins(0)) do
    if editor_win(w) then
      return w
    end
  end
end

local expand

--- The tool call on the cursor line of the current window, if any.
local function tool_at_cursor(v)
  local row = api.nvim_win_get_cursor(0)[1] - 1
  local tool
  for _, m in ipairs(api.nvim_buf_get_extmarks(v.buf, ns, { row, 0 }, { row, -1 }, {})) do
    tool = tool or v.marks[m[1]]
  end
  return tool
end

local function open_location(root)
  local v = views[root]
  local tool = tool_at_cursor(v)
  local loc = tool and tool.locations and tool.locations[1]
  if not loc then
    return
  end
  local path = loc.path
  if path:sub(1, 1) ~= "/" then
    path = root .. "/" .. path
  end
  local target = target_win()
  if target then
    api.nvim_set_current_win(target)
  else
    vim.cmd("topleft split")
  end
  vim.cmd.edit(vim.fn.fnameescape(path))
  local line = val(loc.line)
  if line then
    pcall(api.nvim_win_set_cursor, 0, { line, 0 })
  end
end

local function view(root)
  local v = views[root]
  if v and api.nvim_buf_is_valid(v.buf) then
    return v
  end
  v = { root = root, buf = api.nvim_create_buf(false, true) }
  reset(v)
  views[root] = v
  local buf = v.buf
  api.nvim_buf_set_name(buf, "dev://activity" .. root)
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].filetype = "markdown"
  pcall(vim.treesitter.start, buf, "markdown")
  vim.bo[buf].modifiable = false
  vim.b[buf].dev_root = root
  vim.keymap.set("n", "<CR>", function()
    if vim.fn.foldclosed(".") ~= -1 then
      vim.cmd("normal! zo")
    else
      open_location(root)
    end
  end, { buf = buf, desc = "dev: open the fold or the tool call location" })
  vim.keymap.set("n", "<Tab>", function()
    pcall(vim.cmd, "normal! za")
  end, { buf = buf, desc = "dev: toggle the fold" })
  vim.keymap.set("n", "q", function()
    require("dev.panel").close()
  end, { buf = buf, desc = "dev: close the panel" })
  api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      local view = api.nvim_win_call(0, vim.fn.winsaveview)
      expand(v, tool_at_cursor(v))
      vim.fn.winrestview(view)
    end,
  })
  api.nvim_create_autocmd("BufLeave", {
    buf = buf,
    callback = function()
      expand(v, nil)
    end,
  })
  vim.keymap.set("n", "[[", function()
    M.jump(root, -vim.v.count1)
  end, { buf = buf, desc = "dev: previous prompt" })
  vim.keymap.set("n", "]]", function()
    M.jump(root, vim.v.count1)
  end, { buf = buf, desc = "dev: next prompt" })
  return v
end

function M.buf(root)
  return view(root).buf
end

--- Moves the cursor of the current window `count` prompts down (up when negative) and puts
--- that prompt at the top of the window.
function M.jump(root, count)
  local v = view(root)
  local rows = {}
  for i, mark in ipairs(v.prompts) do
    rows[i] = api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1] + 1
  end
  local line = api.nvim_win_get_cursor(0)[1]
  local target
  if count > 0 then
    for _, row in ipairs(rows) do
      if row > line then
        count = count - 1
        target = row
        if count == 0 then
          break
        end
      end
    end
  else
    for i = #rows, 1, -1 do
      if rows[i] < line then
        count = count + 1
        target = rows[i]
        if count == 0 then
          break
        end
      end
    end
  end
  if target then
    vim.cmd("normal! m'")
    api.nvim_win_set_cursor(0, { target, 0 })
    vim.cmd("normal! zt")
  end
end

--- The sends of `root` waiting for the running turn to end: `{ id, note?, mode }[]`.
function M.queue(root)
  return view(root).queue
end

local function set_queue(v, queue)
  v.queue = queue
  require("dev.input").set_queue(v.root, queue)
end

--- Forgets the waiting sends of `root`, which the daemon dropped with the session.
function M.clear_queue(root)
  set_queue(view(root), {})
end

local function unqueue(v, id)
  if id == nil then
    return
  end
  set_queue(
    v,
    vim.tbl_filter(function(q)
      return q.id ~= id
    end, v.queue)
  )
end

--- Runs `fn` with the buffer modifiable. Windows that showed the end keep showing it: those with
--- the cursor on the last line, and those the user is not in whose last line was on screen.
local function edit(v, fn)
  local buf = v.buf
  local last = api.nvim_buf_line_count(buf)
  local current = api.nvim_get_current_win()
  local wins = vim.fn.win_findbuf(buf)
  local follow = {}
  for _, w in ipairs(wins) do
    if api.nvim_win_get_cursor(w)[1] >= last or (w ~= current and vim.fn.line("w$", w) >= last) then
      follow[#follow + 1] = w
    end
  end
  vim.bo[buf].modifiable = true
  fn()
  vim.bo[buf].modifiable = false
  v.folds = nil
  local sig, new = {}, {}
  for i, f in ipairs(folds(v)) do
    sig[i] = f[1] .. "-" .. f[2]
    if not f[3].folded then
      f[3].folded = true
      new[#new + 1] = f[1]
    end
  end
  sig = table.concat(sig, " ")
  if sig ~= v.fold_sig then
    v.fold_sig = sig
    for _, w in ipairs(wins) do
      if vim.wo[w].foldmethod == "expr" then
        -- A fold can grow over lines that did not change, which 'foldexpr' is not asked about
        -- again: setting the option computes all folds anew.
        vim.wo[w].foldmethod = "expr"
        -- A new fold is created open when the user opened the one before it.
        api.nvim_win_call(w, function()
          for _, lnum in ipairs(new) do
            pcall(vim.cmd, lnum .. "foldclose")
          end
        end)
      end
    end
  end
  local n = api.nvim_buf_line_count(buf)
  -- The end of the last line, for a wrapped paragraph to scroll as it grows.
  local col = #api.nvim_buf_get_lines(buf, n - 1, n, false)[1]
  for _, w in ipairs(follow) do
    api.nvim_win_set_cursor(w, { n, col })
  end
end

--- Appends `lines` and returns the 0-based row of the first one.
local function append(v, lines)
  local row = v.empty and 0 or api.nvim_buf_line_count(v.buf)
  api.nvim_buf_set_lines(v.buf, v.empty and 0 or -1, -1, false, lines)
  v.empty = false
  return row
end

local function line_hl(v, row, group)
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, { line_hl_group = group })
end

local function range_hl(v, row, end_col, group)
  api.nvim_buf_clear_namespace(v.buf, hl_ns, row, row + 1)
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, {
    end_row = row,
    end_col = end_col,
    hl_group = group,
    end_right_gravity = true,
  })
end

--- Ends the streamed text block, dropping its trailing empty line.
local function close_stream(v)
  if not v.stream then
    return
  end
  v.stream = nil
  local n = api.nvim_buf_line_count(v.buf)
  if n > 1 and api.nvim_buf_get_lines(v.buf, n - 1, n, false)[1] == "" then
    api.nvim_buf_set_lines(v.buf, n - 1, n, false, {})
  end
end

local function stream(v, kind, text)
  local parts = vim.split(text, "\n", { plain = true })
  local first
  if v.stream == kind then
    local row = api.nvim_buf_line_count(v.buf) - 1
    local len = #api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
    api.nvim_buf_set_text(v.buf, row, len, row, len, parts)
    first = row + 1
  else
    close_stream(v)
    if kind ~= "thought" then
      block_end(v)
    end
    first = append(v, parts)
    if kind == "thought" then
      block_add(v, first, THOUGHT)
    end
  end
  v.stream = kind
  if kind == "thought" then
    for row = first, api.nvim_buf_line_count(v.buf) - 1 do
      line_hl(v, row, "DevThought")
    end
  end
end

--- Line of tool call `t`, the byte length of its icon and the icon's highlight group. The
--- description is cut at TOOL_WIDTH unless `full`; `t.long` tells whether there is more.
local function tool_text(root, t, full)
  local icon = tool_icons[t.status] or "●"
  local what
  local loc = t.locations and t.locations[1]
  if loc then
    what = rel(root, loc.path)
    if val(loc.line) then
      what = what .. ":" .. loc.line
    end
    if #t.locations > 1 then
      what = ("%s +%d"):format(what, #t.locations - 1)
    end
  else
    what = t.title or ""
  end
  what = oneline(what)
  t.long = vim.fn.strdisplaywidth(what) > TOOL_WIDTH
  if t.long and not full then
    what = vim.fn.strcharpart(what, 0, TOOL_WIDTH - 1) .. "…"
  end
  local line = ("%s %s  %s"):format(icon, t.tool_kind or "tool", what)
  if t.status and t.status ~= "completed" then
    line = line .. "  " .. t.status
  end
  return line, #icon, tool_hl[t.status] or "DevRunning"
end

local function put_tool(v, t)
  local line, icon_len, group = tool_text(v.root, t, v.expanded == t)
  local row
  if t.mark then
    row = api.nvim_buf_get_extmark_by_id(v.buf, ns, t.mark, {})[1]
    local old = api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
    api.nvim_buf_set_text(v.buf, row, 0, row, #old, { line })
  else
    close_stream(v)
    row = append(v, { line })
    t.mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
    v.marks[t.mark] = t
    block_add(v, row, t)
  end
  range_hl(v, row, icon_len, group)
end

--- Shows the description of tool call `t` in full and cuts the one shown in full before; nil
--- cuts them all.
function expand(v, t)
  if t and not t.long then
    t = nil
  end
  local old = v.expanded
  if old == t then
    return
  end
  v.expanded = t
  vim.bo[v.buf].modifiable = true
  if old then
    put_tool(v, old)
  end
  if t then
    put_tool(v, t)
  end
  vim.bo[v.buf].modifiable = false
end

local function tool_call(v, u)
  local t = v.tools[u.id]
  if not t then
    t = { id = u.id }
    v.tools[u.id] = t
  end
  for _, k in ipairs({ "title", "tool_kind", "status", "locations" }) do
    if val(u[k]) ~= nil then
      t[k] = u[k]
    end
  end
  put_tool(v, t)
end

local function plan(v, entries)
  local lines, hls = {}, {}
  for i, e in ipairs(entries) do
    local status = e.status
    local icon = status == "completed" and "✓" or status == "in_progress" and "●" or "○"
    lines[i] = ("  %s %s"):format(icon, oneline(e.content or ""))
    hls[i] = { 2 + #icon, tool_hl[status] or "DevPending" }
  end
  local row
  if v.plan then
    row = api.nvim_buf_get_extmark_by_id(v.buf, ns, v.plan.mark, {})[1]
    api.nvim_buf_clear_namespace(v.buf, hl_ns, row, row + v.plan.count)
    api.nvim_buf_set_lines(v.buf, row, row + v.plan.count, false, lines)
    v.plan.count = #lines
  elseif #lines > 0 then
    close_stream(v)
    block_end(v)
    row = append(v, lines)
    -- Left gravity so that replacing the plan's own lines does not push the mark past them.
    v.plan = {
      mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, { right_gravity = false }),
      count = #lines,
    }
  else
    return
  end
  for i, h in ipairs(hls) do
    range_hl(v, row + i - 1, h[1], h[2])
  end
end

--- Lines of a prompt block: `❯ ` before the first line of `text`, two spaces before the others.
local function prompt_lines(text)
  local lines = {}
  for i, l in ipairs(vim.split(text, "\n", { plain = true })) do
    -- An empty line stays empty: two trailing spaces are a markdown hard break.
    lines[i] = i == 1 and "❯ " .. l or l == "" and "" or "  " .. l
  end
  return lines
end

local function prompt(v, u)
  local note = val(u.note)
  note = note and vim.trim(note) or ""
  local lines
  if u.mode == "raw" then
    lines = prompt_lines(note)
  else
    lines = prompt_lines(note == "" and "sketch" or "sketch " .. note)
  end
  close_stream(v)
  block_end(v)
  if not v.empty then
    append(v, { "" })
  end
  local row = append(v, lines)
  v.prompts[#v.prompts + 1] = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
  for r = row, row + #lines - 1 do
    line_hl(v, r, "DevPrompt")
  end
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, { end_col = #"❯", hl_group = "DevPromptMark" })
  local stat = val(u.diff_stat)
  if stat then
    stat = type(stat) == "string" and stat or vim.json.encode(stat)
    local summary = vim.split(vim.trim(stat), "\n", { plain = true })
    line_hl(v, append(v, { "  " .. vim.trim(summary[#summary]) }), "DevPromptStat")
  end
  append(v, { "" })
end

local function footer(v, text, group)
  close_stream(v)
  block_end(v)
  line_hl(v, append(v, { text }), group)
end

local function show(v, u, live)
  local kind = u.kind
  if kind == "turn_started" then
    v.tools, v.plan = {}, nil
    unqueue(v, val(u.queue_id))
    prompt(v, u)
  elseif kind == "queued" then
    local queue = vim.list_extend({}, v.queue)
    queue[#queue + 1] = { id = u.id, note = val(u.note), mode = u.mode }
    set_queue(v, queue)
  elseif kind == "unqueued" then
    unqueue(v, u.id)
  elseif kind == "message" or kind == "thought" then
    stream(v, kind, u.text or "")
  elseif kind == "tool_call" or kind == "tool_call_update" then
    tool_call(v, u)
  elseif kind == "plan" then
    plan(v, val(u.entries) or {})
  elseif kind == "turn_ended" then
    local reason = val(u.stop_reason)
    if reason == "end_turn" then
      close_stream(v)
      block_end(v)
    else
      footer(v, "── " .. tostring(reason or "ended"), "DevFooter")
    end
  elseif kind == "error" then
    footer(v, "✗ error: " .. oneline(u.message or ""), "DevError")
  end
  if live and kind == "turn_started" then
    require("dev.panel").open(v.root)
  end
end

--- Renders one `dev/update` payload; `live` is false while replaying retained events.
function M.apply(root, u, live)
  local v = view(root)
  edit(v, function()
    show(v, u, live)
  end)
end

--- Clears the view of `root` and replays `events` (update payloads or full notification params).
function M.rebuild(root, events)
  local v = view(root)
  edit(v, function()
    api.nvim_buf_clear_namespace(v.buf, ns, 0, -1)
    api.nvim_buf_clear_namespace(v.buf, hl_ns, 0, -1)
    api.nvim_buf_set_lines(v.buf, 0, -1, false, {})
    reset(v)
    for _, ev in ipairs(events) do
      show(v, ev.update or ev, false)
    end
  end)
  require("dev.input").set_queue(root, v.queue)
end

--- Shows permission request `p` unless the view already does.
function M.permission(root, p)
  local v = view(root)
  if v.perms[p.id] then
    return
  end
  edit(v, function()
    close_stream(v)
    block_end(v)
    local row = append(v, { "? permission: " .. oneline(p.title or "") })
    v.perms[p.id] = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
    range_hl(v, row, 1, "DevPermission")
  end)
end

--- Marks permission `id` as answered with `option` (nil when dismissed).
function M.permission_done(root, id, option)
  local v = view(root)
  local mark = v.perms[id]
  if not mark then
    return
  end
  local row = api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1]
  local text = option and ("%s permission: %s"):format(
    option.kind and option.kind:match("^reject") and "✗" or "✓",
    option.name
  ) or "✗ permission: dismissed"
  edit(v, function()
    local old = api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
    api.nvim_buf_set_text(v.buf, row, 0, row, #old, { text })
    range_hl(v, row, #text:match("^%S+"), text:match("^✓") and "DevDone" or "DevFailed")
  end)
end

return M
