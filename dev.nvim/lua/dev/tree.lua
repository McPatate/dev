local api = vim.api

--- A tree of the files of the walk in use (the agent's changes, or the GitHub diff), on the left
--- of the editor windows: each file with its number in the walk and its state, the file the walk
--- is at marked, the walk named on top. It follows the walk, and never narrows the panel, which
--- keeps the whole width under it. It opens by itself, without the cursor, when a walk goes
--- to a file, unless the user closed it in this editor session.
local M = {}

M.WIDTH = 32

local ns = api.nvim_create_namespace("dev.tree")

--- The tree: `{ buf?, win?, lines?, rows?, collapsed, n? }`. `rows` holds what each line is
--- (`{ dir = path }` or `{ slot }`), `collapsed` the directories closed by the user, `n` the file
--- the walk was at when last drawn.
local view = { collapsed = {} }

--- The user closed the tree: a walk does not open it again until a toggle does.
local dismissed = false

function M.highlights()
  local links = {
    DevTreeTitle = "Comment",
    DevTreeDir = "Directory",
    DevTreeTodo = "DiagnosticWarn",
    DevTreeDone = "DiagnosticOk",
    DevTreeGone = "Comment",
    DevTreeNumber = "Comment",
    DevTreeCurrent = "Title",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local function is_open()
  return view.win ~= nil
    and api.nvim_win_is_valid(view.win)
    and api.nvim_win_get_tabpage(view.win) == api.nvim_get_current_tabpage()
end
M.is_open = is_open

--- The directory tree of `slots`: `{ dirs = { [name] = node }, files = { { name, slot } } }`.
local function build(slots)
  local top = { dirs = {}, files = {} }
  for _, slot in ipairs(slots) do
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
  return top
end

local function sorted_keys(t)
  local keys = vim.tbl_keys(t)
  table.sort(keys)
  return keys
end

local STATES = {
  approved = { "✓", "DevTreeDone" },
  gone = { "–", "DevTreeGone" },
}
local TODO = { "○", "DevTreeTodo" }

--- The lines of the tree of walk `w`, what each one is, and their highlights. Directories come
--- first, a chain of directories with nothing else in them on one line.
local function layout(w)
  local width = #tostring(#w.slots)
  local left = 0
  for _, slot in ipairs(w.slots) do
    left = left + (slot.done and 0 or 1)
  end
  local lines = { (" %s · %d of %d left"):format(w.name, left, #w.slots) }
  local rows = { {} }
  local hls = { { 0, 0, #lines[1], "DevTreeTitle" } }
  local function walk(node, prefix, depth)
    for _, name in ipairs(sorted_keys(node.dirs)) do
      local d, label, path = node.dirs[name], name, prefix .. name
      while next(d.files) == nil and vim.tbl_count(d.dirs) == 1 do
        local only = next(d.dirs)
        label, path, d = label .. "/" .. only, path .. "/" .. only, d.dirs[only]
      end
      local closed = view.collapsed[path]
      local indent = ("  "):rep(depth)
      local line = ("%s %s %s/"):format(indent, closed and "▸" or "▾", label)
      lines[#lines + 1], rows[#lines + 1] = line, { dir = path }
      hls[#hls + 1] = { #lines - 1, #indent + 1, #line, "DevTreeDir" }
      if not closed then
        walk(d, path .. "/", depth + 1)
      end
    end
    table.sort(node.files, function(a, b)
      return a.name < b.name
    end)
    for _, f in ipairs(node.files) do
      local slot = f.slot
      local state = STATES[slot.done] or TODO
      local indent = ("  "):rep(depth)
      local number = ("%" .. width .. "d"):format(slot.n)
      local line = ("%s %s %s %s"):format(indent, state[1], number, f.name)
      local row = #lines
      lines[row + 1], rows[row + 1] = line, { slot = slot }
      local icon = #indent + 1
      hls[#hls + 1] = { row, icon, icon + #state[1], state[2] }
      hls[#hls + 1] = { row, icon + #state[1] + 1, icon + #state[1] + 1 + #number, "DevTreeNumber" }
      if slot.n == w.n then
        hls[#hls + 1] = { row, icon + #state[1] + 2 + #number, #line, "DevTreeCurrent" }
      elseif slot.done then
        hls[#hls + 1] = { row, icon + #state[1] + 2 + #number, #line, "DevTreeGone" }
      end
    end
  end
  walk(build(w.slots), "", 0)
  return lines, rows, hls
end

--- The line of file `n`, nil when it is in a closed directory.
local function row_of(n)
  for i, r in ipairs(view.rows or {}) do
    if r.slot and r.slot.n == n then
      return i
    end
  end
end

--- Opens the directories above `path`.
local function reveal(path)
  local dir = vim.fs.dirname(path)
  while dir ~= "." and dir ~= "" and dir ~= "/" do
    view.collapsed[dir] = nil
    dir = vim.fs.dirname(dir)
  end
end

--- Draws the tree; with `focus`, puts the cursor on the file the walk is at, also when the user
--- is in the tree.
local function draw(focus)
  local buf = view.buf
  local w, why, root = require("dev.review").walk()
  view.root = w and w.root or root
  local lines, rows, hls
  if w then
    local current = w.n and w.slots[w.n]
    if current and current.n ~= view.n then
      reveal(current.path)
    end
    lines, rows, hls = layout(w)
  else
    lines, rows, hls = { " " .. why }, { { start = true } }, { { 0, 0, #why + 1, "DevTreeGone" } }
  end
  view.rows = rows
  if not vim.deep_equal(lines, view.lines) then
    view.lines = lines
    vim.bo[buf].modifiable = true
    api.nvim_buf_set_lines(buf, 0, -1, false, lines)
    vim.bo[buf].modifiable = false
  end
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    api.nvim_buf_set_extmark(buf, ns, h[1], h[2], { end_col = h[3], hl_group = h[4] })
  end
  local n = w and w.n
  -- The cursor follows the walk, unless the user is in the tree.
  if n ~= view.n or focus then
    view.n = n
    local row = n and row_of(n)
    if row and is_open() and (focus or api.nvim_get_current_win() ~= view.win) then
      api.nvim_win_set_cursor(view.win, { row, 0 })
    end
  end
end

--- Redraws the tree, if it is open; on every change of the review and of its walk.
function M.refresh()
  if is_open() and api.nvim_buf_is_valid(view.buf) then
    draw()
  end
end

--- Goes to the file on the cursor line, or opens or closes the directory there.
local function enter()
  local r = view.rows and view.rows[api.nvim_win_get_cursor(0)[1]]
  if not r then
    return
  end
  if r.dir then
    view.collapsed[r.dir] = not view.collapsed[r.dir] or nil
    return draw()
  end
  if r.slot then
    require("dev.review").visit(r.slot.n)
  elseif r.start then
    require("dev.review").walk_start(view.root)
  end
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
  local function map(lhs, fn, desc)
    vim.keymap.set("n", lhs, fn, { buf = buf, desc = "dev: " .. desc })
  end
  map("<CR>", enter, "go to the file, or open or close the directory")
  map("q", M.close, "close the review tree")
  -- Its window has a jump list of its own, that leads nowhere else.
  map("<C-o>", function()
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
  if not quiet then
    dismissed = true
  end
end

function M.close()
  close()
end

--- Opens the tree on the left of the editor windows; with `focus`, moves the cursor there and
--- starts the walk of the review of the current root unless one runs.
local function open(focus)
  close(true)
  if focus then
    -- The review of the root of the current buffer, before the cursor leaves it.
    require("dev.review").walk_start()
  end
  local panel = require("dev.panel")
  local buf = buffer()
  local win = api.nvim_open_win(buf, focus, { split = "left", win = -1, width = M.WIDTH })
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
  panel.own(win)
  view.win = win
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
  panel.fit()
  draw(focus)
end

--- Opens the tree and moves the cursor there; the walk opens it by itself again.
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
