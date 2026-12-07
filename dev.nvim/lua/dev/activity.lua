local api = vim.api

local M = {}

M.opts = { width = 0.4 }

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

local tool_icons = { pending = "○", in_progress = "●", completed = "✓", failed = "✗" }
local tool_hl = {
  pending = "DevPending",
  in_progress = "DevRunning",
  completed = "DevDone",
  failed = "DevFailed",
}

function M.highlights()
  local links = {
    DevHeader = "Title",
    DevFooter = "Comment",
    DevThought = "Comment",
    DevPending = "Comment",
    DevRunning = "DiagnosticWarn",
    DevDone = "DiagnosticOk",
    DevFailed = "DiagnosticError",
    DevError = "DiagnosticError",
    DevPermission = "DiagnosticInfo",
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
end

local function open_location(root)
  local v = views[root]
  local row = api.nvim_win_get_cursor(0)[1] - 1
  local tool
  for _, m in ipairs(api.nvim_buf_get_extmarks(v.buf, ns, { row, 0 }, { row, -1 }, {})) do
    tool = tool or v.marks[m[1]]
  end
  local loc = tool and tool.locations and tool.locations[1]
  if not loc then
    return
  end
  local path = loc.path
  if path:sub(1, 1) ~= "/" then
    path = root .. "/" .. path
  end
  local win = api.nvim_get_current_win()
  vim.cmd.wincmd("p")
  if api.nvim_get_current_win() == win then
    vim.cmd("aboveleft split")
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
    open_location(root)
  end, { buf = buf, desc = "dev: open tool call location" })
  return v
end

function M.buf(root)
  return view(root).buf
end

--- Runs `fn` with the buffer modifiable, keeping windows that were at the bottom at the bottom.
local function edit(v, fn)
  local buf = v.buf
  local last = api.nvim_buf_line_count(buf)
  local follow = {}
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    if api.nvim_win_get_cursor(w)[1] >= last then
      follow[#follow + 1] = w
    end
  end
  vim.bo[buf].modifiable = true
  fn()
  vim.bo[buf].modifiable = false
  local n = api.nvim_buf_line_count(buf)
  for _, w in ipairs(follow) do
    api.nvim_win_set_cursor(w, { n, 0 })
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
    first = append(v, parts)
  end
  v.stream = kind
  if kind == "thought" then
    for row = first, api.nvim_buf_line_count(v.buf) - 1 do
      line_hl(v, row, "DevThought")
    end
  end
end

local function tool_text(root, t)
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
  local line = ("%s %s  %s"):format(icon, t.tool_kind or "tool", oneline(what))
  if t.status and t.status ~= "completed" then
    line = line .. "  " .. t.status
  end
  return line, #icon, tool_hl[t.status] or "DevRunning"
end

local function put_tool(v, t)
  local line, icon_len, group = tool_text(v.root, t)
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
  end
  range_hl(v, row, icon_len, group)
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

local function header(v, u)
  local parts = { u.mode == "raw" and "ask" or "sketch" }
  local note = val(u.note)
  local body = note and note:find("\n") and vim.split(vim.trim(note), "\n", { plain = true })
  if note and note ~= "" and not body then
    parts[#parts + 1] = note
  end
  local stat = val(u.diff_stat)
  if stat then
    parts[#parts + 1] = "(" .. oneline(type(stat) == "string" and stat or vim.json.encode(stat)) .. ")"
  end
  close_stream(v)
  if not v.empty then
    append(v, { "" })
  end
  local row = append(v, { "── " .. table.concat(parts, "  ") })
  line_hl(v, row, "DevHeader")
  if body then
    append(v, body)
    append(v, { "" })
  end
end

local function footer(v, text, group)
  close_stream(v)
  line_hl(v, append(v, { text }), group)
end

local function show(v, u, live)
  local kind = u.kind
  if kind == "turn_started" then
    v.tools, v.plan = {}, nil
    header(v, u)
  elseif kind == "message" or kind == "thought" then
    stream(v, kind, u.text or "")
  elseif kind == "tool_call" or kind == "tool_call_update" then
    tool_call(v, u)
  elseif kind == "plan" then
    plan(v, val(u.entries) or {})
  elseif kind == "turn_ended" then
    footer(v, "── " .. tostring(val(u.stop_reason) or "ended"), "DevFooter")
  elseif kind == "error" then
    footer(v, "✗ error: " .. oneline(u.message or ""), "DevError")
  end
  if live and kind == "turn_started" and not M.visible(v.root) then
    M.open(v.root, false)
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
end

--- Shows permission request `p` unless the view already does.
function M.permission(root, p)
  local v = view(root)
  if v.perms[p.id] then
    return
  end
  edit(v, function()
    close_stream(v)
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

local function wins(root)
  local v = views[root]
  if not v or not api.nvim_buf_is_valid(v.buf) then
    return {}
  end
  return vim.tbl_filter(function(w)
    return api.nvim_win_get_tabpage(w) == api.nvim_get_current_tabpage()
  end, vim.fn.win_findbuf(v.buf))
end

function M.visible(root)
  return #wins(root) > 0
end

--- Opens the view of `root` in a full-height split on the right; focuses it only if `enter`.
function M.open(root, enter)
  local v = view(root)
  local win = api.nvim_open_win(v.buf, enter, {
    split = "right",
    win = -1,
    width = math.max(40, math.floor(vim.o.columns * M.opts.width)),
  })
  vim.wo[win].winfixwidth = true
  vim.wo[win].number = false
  vim.wo[win].relativenumber = false
  vim.wo[win].signcolumn = "no"
  vim.wo[win].wrap = true
  vim.wo[win].linebreak = true
  vim.wo[win].conceallevel = 2
  api.nvim_win_set_cursor(win, { api.nvim_buf_line_count(v.buf), 0 })
  require("dev.statusline").open(win, root)
end

function M.toggle(root)
  local open = wins(root)
  if #open > 0 then
    for _, w in ipairs(open) do
      pcall(api.nvim_win_close, w, false)
    end
  else
    M.open(root, false)
  end
end

return M
