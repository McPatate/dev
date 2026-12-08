local api = vim.api

local M = {}

M.opts = { height = 0.4 }

local MIN_HEIGHT = 10

--- Open panels by tabpage: `{ root, conv, input, status?, autocmds, closing? }`.
---@type table<integer, table>
local panels = {}

local function wo(win, opts)
  for name, value in pairs(opts) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
end

local function panel_wins(p)
  return { p.conv, p.input, p.status and p.status.win }
end

local function teardown(tab)
  local p = panels[tab]
  if not p or p.closing then
    return
  end
  p.closing = true
  panels[tab] = nil
  for _, id in ipairs(p.autocmds or {}) do
    pcall(api.nvim_del_autocmd, id)
  end
  if p.status then
    p.status.stop()
  end
  -- A tabpage cannot lose its last window: leave an empty one when only the panel is left.
  if tab == api.nvim_get_current_tabpage() then
    local others = vim.tbl_filter(function(w)
      return api.nvim_win_get_config(w).relative == "" and not vim.tbl_contains(panel_wins(p), w)
    end, api.nvim_tabpage_list_wins(tab))
    if #others == 0 then
      api.nvim_open_win(api.nvim_create_buf(true, false), true, { split = "above", win = -1 })
    end
  end
  for _, w in ipairs(panel_wins(p)) do
    if api.nvim_win_is_valid(w) then
      pcall(api.nvim_win_close, w, false)
    end
  end
end

local function current()
  local tab = api.nvim_get_current_tabpage()
  local p = panels[tab]
  if p and not (api.nvim_win_is_valid(p.conv) and api.nvim_win_is_valid(p.input)) then
    teardown(tab)
    return nil, tab
  end
  return p, tab
end

--- Whether the panel of the current tabpage is open, showing `root` when given.
function M.is_open(root)
  local p = current()
  return p ~= nil and (root == nil or p.root == root)
end

--- Whether `win` belongs to a panel of any tabpage.
function M.owns(win)
  for _, p in pairs(panels) do
    for _, w in ipairs(panel_wins(p)) do
      if w == win then
        return true
      end
    end
  end
  return false
end

--- The window of the current tabpage to open a file in: `prefer` unless it is part of a panel
--- or floating, else the first window that is neither; nil when there is none.
function M.editor_win(prefer)
  local function usable(win)
    return win
      and win ~= 0
      and api.nvim_win_is_valid(win)
      and api.nvim_win_get_config(win).relative == ""
      and not M.owns(win)
  end
  if usable(prefer) then
    return prefer
  end
  for _, w in ipairs(api.nvim_tabpage_list_wins(0)) do
    if usable(w) then
      return w
    end
  end
end

--- Shows `buf` in an editor window of the current tabpage (a new one above the panel when
--- there is none) and moves the cursor there.
function M.show_in_editor(buf)
  local target = M.editor_win(vim.fn.win_getid(vim.fn.winnr("#")))
  if target then
    api.nvim_set_current_win(target)
  else
    vim.cmd("topleft split")
  end
  api.nvim_win_set_buf(0, buf)
end

--- The conversation window of the panel whose input window is `win`, if any.
function M.conv_of(win)
  for _, p in pairs(panels) do
    if p.input == win then
      return p.conv
    end
  end
end

--- The input window of the current tabpage's panel, if open.
function M.input_win()
  local p = current()
  return p and p.input
end

function M.close()
  local _, tab = current()
  teardown(tab)
end

--- Opens the panel of `root` at the bottom of the current tabpage without focusing it; a
--- panel showing another root is replaced.
function M.open(root)
  local p, tab = current()
  if p and p.root == root then
    return
  end
  teardown(tab)
  local input = require("dev.input")
  local height = math.max(MIN_HEIGHT, math.floor(vim.o.lines * M.opts.height))
  local conv = api.nvim_open_win(require("dev.activity").buf(root), false, {
    split = "below",
    win = -1,
    height = height,
  })
  wo(conv, {
    winfixheight = true,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    statuscolumn = "",
    winbar = "",
    wrap = true,
    linebreak = true,
    -- The editor's `list` would mark the trailing space of every streamed chunk.
    list = false,
    conceallevel = 2,
    foldmethod = "expr",
    foldexpr = "v:lua.require'dev.activity'.foldexpr()",
    foldtext = "v:lua.require'dev.activity'.foldtext()",
    foldenable = true,
    foldlevel = 0,
    foldminlines = 1,
    foldcolumn = "0",
    fillchars = "fold: ",
    winhighlight = "Folded:DevFold",
  })
  local input_win = api.nvim_open_win(input.buf(root), false, {
    split = "below",
    win = conv,
    height = input.MIN_HEIGHT,
  })
  input.setup_win(input_win)
  local status = require("dev.statusline").open(input_win, root)
  p = { root = root, conv = conv, input = input_win, status = status }
  panels[tab] = p
  input.resize(input_win)
  if status then
    api.nvim_win_set_height(status.win, 1)
  end
  -- Splitting the conversation window took its lines: give them back from the editor windows.
  api.nvim_win_set_height(conv, height)
  -- At the end, after the splits: with 'splitkeep' "screen" a split keeps the top line of the
  -- window and pulls the cursor up into view, away from the last line it must stay on to follow
  -- the stream.
  api.nvim_win_set_cursor(conv, { api.nvim_buf_line_count(api.nvim_win_get_buf(conv)), 0 })
  require("dev.activity").update_follow(root)
  local pattern = vim.tbl_map(tostring, panel_wins(p))
  local closed = api.nvim_create_autocmd("WinClosed", {
    pattern = pattern,
    callback = function()
      -- Closing windows is not allowed while one is being closed.
      vim.schedule(function()
        if panels[tab] == p then
          teardown(tab)
        end
      end)
    end,
  })
  local bufs = { [conv] = api.nvim_win_get_buf(conv), [input_win] = api.nvim_win_get_buf(input_win) }
  if status then
    bufs[status.win] = api.nvim_win_get_buf(status.win)
  end
  -- A picker or `:edit` run from a panel window puts its buffer there: the panel is rebuilt
  -- and the buffer goes to an editor window instead.
  local entered = api.nvim_create_autocmd("BufWinEnter", {
    callback = function()
      vim.schedule(function()
        if panels[tab] ~= p or tab ~= api.nvim_get_current_tabpage() then
          return
        end
        for win, buf in pairs(bufs) do
          local got = api.nvim_win_is_valid(win) and api.nvim_win_get_buf(win)
          if got and got ~= buf then
            teardown(tab)
            M.open(root)
            M.show_in_editor(got)
            return
          end
        end
      end)
    end,
  })
  p.autocmds = { closed, entered }
end

--- Closes the panel of the current tabpage if it shows `root`, else opens it for `root`.
function M.toggle(root)
  if M.is_open(root) then
    M.close()
  else
    M.open(root)
  end
end

return M
