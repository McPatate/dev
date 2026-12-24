local api = vim.api

local M = {}

M.opts = { height = 0.4 }

local MIN_HEIGHT = 10

--- Open panels by tabpage: `{ root, key, conv, input, status?, strip?, bufs, autocmds, closing? }`,
--- `key` being the conversation shown, the current session of `root` (see `dev.sessions`).
---@type table<integer, table>
local panels = {}

local function wo(win, opts)
  for name, value in pairs(opts) do
    -- Only on a change: setting 'foldmethod' again closes the folds the user opened.
    if vim.wo[win][name] ~= value then
      api.nvim_set_option_value(name, value, { scope = "local", win = win })
    end
  end
end

local CONV_OPTIONS = {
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
  -- The rows under the end of the conversation are empty, not `~`.
  fillchars = "fold: ,eob: ",
  winhighlight = "Folded:DevFold",
  -- Whole lines: a line partly scrolled out shows `<<<` over its start.
  smoothscroll = false,
}

--- The windows the panel is made of: closing one closes the panel. The strip is not one of
--- them: it comes and goes on its own (`M.strip`, `M.fit`).
local function core_wins(p)
  local wins = { p.conv, p.input }
  wins[#wins + 1] = p.status and p.status.win
  return wins
end

local function panel_wins(p)
  local wins = core_wins(p)
  wins[#wins + 1] = p.strip
  return wins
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
  -- A tabpage cannot lose its last window: leave an empty one when only the panel and dev's
  -- other windows are left.
  if tab == api.nvim_get_current_tabpage() then
    local others = vim.tbl_filter(function(w)
      return api.nvim_win_get_config(w).relative == "" and not vim.tbl_contains(panel_wins(p), w) and not M.owns(w)
    end, api.nvim_tabpage_list_wins(tab))
    if #others == 0 then
      M.new_editor_win(api.nvim_create_buf(true, false))
    end
  end
  for _, w in ipairs(panel_wins(p)) do
    if api.nvim_win_is_valid(w) then
      pcall(api.nvim_win_close, w, false)
    end
  end
end

--- Makes `win` a window of dev's own: it keeps its buffer, and a jump list of its own, empty
--- (a new window copies that of the window it is split from).
function M.own(win)
  vim.w[win].dev_panel, vim.w[win].dev_split = true, nil
  api.nvim_set_option_value("winfixbuf", true, { scope = "local", win = win })
  api.nvim_win_call(win, function()
    vim.cmd("clearjumps")
  end)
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

--- Whether `win` is one of dev's own windows: a panel's of any tabpage, the review tree.
function M.owns(win)
  if api.nvim_win_is_valid(win) and vim.w[win].dev_panel then
    return true
  end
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

--- Opens an editor window above everything with `buf` (else an empty buffer that goes once
--- another takes its place) and moves the cursor there. Its jump list starts empty: a split
--- copies that of the window it is made from, which may be a panel window.
function M.new_editor_win(buf)
  if not buf then
    buf = api.nvim_create_buf(false, true)
    vim.bo[buf].bufhidden = "wipe"
  end
  local win = api.nvim_open_win(buf, true, { split = "above", win = -1 })
  vim.cmd("clearjumps")
  return win
end

--- Shows `buf` in an editor window of the current tabpage (a new one above the panel when
--- there is none) and moves the cursor there.
function M.show_in_editor(buf)
  local target = M.editor_win(vim.fn.win_getid(vim.fn.winnr("#")))
  if target then
    api.nvim_set_current_win(target)
    api.nvim_win_set_buf(0, buf)
  else
    M.new_editor_win(buf)
  end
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

--- The root of the panel of the current tabpage, if open.
function M.root()
  local p = current()
  return p and p.root
end

--- The conversation key the panel of the current tabpage shows, if open.
function M.key()
  local p = current()
  return p and p.key
end

--- Puts the conversation `key` (a session of the panel's root) in the windows of panel `p`: the
--- conversation where it was left, the input with its draft.
local function swap(p, key)
  local activity, input = require("dev.activity"), require("dev.input")
  activity.leave(p.key, p.conv)
  local bufs = { [p.conv] = activity.buf(key), [p.input] = input.buf(key) }
  p.key = key
  for win, buf in pairs(bufs) do
    p.bufs[win] = buf
    api.nvim_set_option_value("winfixbuf", false, { scope = "local", win = win })
    api.nvim_win_set_buf(win, buf)
    api.nvim_set_option_value("winfixbuf", true, { scope = "local", win = win })
  end
  -- Window options are the buffer's: those of one not shown in the window yet are not these.
  wo(p.conv, CONV_OPTIONS)
  input.setup_win(p.input)
  input.resize(p.input)
  activity.enter(key, p.conv)
  require("dev.agents").refresh()
  vim.schedule(require("dev.seen").mark)
end

--- Shows the current session of `root` in every panel of `root`.
function M.sync(root)
  local key = require("dev.sessions").current(root)
  for tab, p in pairs(panels) do
    if p.root == root and p.key ~= key then
      if api.nvim_win_is_valid(p.conv) and api.nvim_win_is_valid(p.input) then
        swap(p, key)
      else
        teardown(tab)
      end
    end
  end
end

-- No 'winfixheight': beside the conversation it has its height anyway, and a row with every
-- window fixed takes no lines from an input that shrinks.
local STRIP_OPTIONS = {
  winfixwidth = true,
  number = false,
  relativenumber = false,
  signcolumn = "no",
  foldcolumn = "0",
  statuscolumn = "",
  winbar = "",
  wrap = false,
  cursorline = false,
  list = false,
  spell = false,
}

--- Runs `fn` keeping what the conversation window of `p` shows: its top line and cursor, so
--- that it follows the end, or stays where the user scrolled to, as it did.
local function keep_view(p, fn)
  local view = api.nvim_win_call(p.conv, vim.fn.winsaveview)
  fn()
  if api.nvim_win_is_valid(p.conv) then
    api.nvim_win_call(p.conv, function()
      vim.fn.winrestview(view)
    end)
    require("dev.activity").update_follow(p.key)
  end
end

local function close_strip(p)
  local w = p.strip
  p.strip = nil
  if w and api.nvim_win_is_valid(w) then
    api.nvim_win_close(w, true)
  end
end

local function open_strip(p, buf, width)
  local win = api.nvim_open_win(buf, false, { split = "right", win = p.conv, width = width })
  wo(win, STRIP_OPTIONS)
  M.own(win)
  p.strip, p.strip_width = win, width
  api.nvim_create_autocmd("WinClosed", {
    pattern = tostring(win),
    once = true,
    callback = function()
      -- Closed by the user: not by `strip()`, nor with the panel.
      if p.strip == win and not p.closing then
        p.strip = nil
        vim.schedule(require("dev.agents").closed)
      end
    end,
  })
end

--- Shows `buf` in a strip `width` columns wide right of the conversation window of the current
--- tabpage's panel, as high as it, the input staying under both; closes the strip when `buf` is
--- nil. Takes no width while closed, and leaves the view of the conversation as it is.
function M.strip(buf, width)
  local p = current()
  if not p then
    return
  end
  local open = p.strip ~= nil and api.nvim_win_is_valid(p.strip)
  if not buf and not open then
    p.strip = nil
    return
  end
  if buf and open and api.nvim_win_get_buf(p.strip) == buf then
    p.strip_width = width
    if api.nvim_win_get_width(p.strip) ~= width then
      keep_view(p, function()
        api.nvim_win_set_width(p.strip, width)
      end)
    end
    return
  end
  keep_view(p, function()
    close_strip(p)
    if buf then
      open_strip(p, buf, width)
    end
  end)
end

--- Puts the panel of the current tabpage back across the whole width of the editor, under every
--- other window, after a window was opened beside it (`:topleft vsplit`, a file tree).
function M.fit()
  local p = current()
  if not p or p.fitting or api.nvim_win_get_width(p.input) == vim.o.columns then
    return
  end
  p.fitting = true
  local strip = p.strip and api.nvim_win_is_valid(p.strip) and p.strip
  local strip_buf, strip_width = strip and api.nvim_win_get_buf(strip), p.strip_width
  local conv_height = api.nvim_win_get_height(p.conv)
  keep_view(p, function()
    close_strip(p)
    -- In order, each one at the very bottom, across the whole width.
    for _, w in ipairs({ p.conv, p.input, p.status and p.status.win }) do
      if api.nvim_win_is_valid(w) then
        api.nvim_win_set_config(w, { split = "below", win = -1 })
      end
    end
    if p.status and api.nvim_win_is_valid(p.status.win) then
      api.nvim_win_set_height(p.status.win, 1)
    end
    require("dev.input").resize(p.input)
    api.nvim_win_set_height(p.conv, conv_height)
    if strip_buf then
      open_strip(p, strip_buf, strip_width)
    end
  end)
  p.fitting = nil
end

--- Opens the panel of `root` at the bottom of the current tabpage without focusing it, on the
--- current session of `root`; a panel showing another root is replaced. With `keep`, the
--- conversation comes back where `dev.activity.leave` left it, else at its end.
function M.open(root, keep)
  local p, tab = current()
  local key = require("dev.sessions").current(root)
  if p and p.root == root then
    if p.key ~= key then
      swap(p, key)
    end
    return
  end
  teardown(tab)
  local input = require("dev.input")
  local height = math.max(MIN_HEIGHT, math.floor(vim.o.lines * M.opts.height))
  local conv = api.nvim_open_win(require("dev.activity").buf(key), false, {
    split = "below",
    win = -1,
    height = height,
  })
  wo(conv, CONV_OPTIONS)
  local input_win = api.nvim_open_win(input.buf(key), false, {
    split = "below",
    win = conv,
    height = input.MIN_HEIGHT,
  })
  input.setup_win(input_win)
  local status = require("dev.statusline").open(input_win, root)
  p = { root = root, key = key, conv = conv, input = input_win, status = status }
  for _, w in ipairs(panel_wins(p)) do
    M.own(w)
  end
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
  if keep then
    require("dev.activity").enter(key, conv)
  else
    api.nvim_win_set_cursor(conv, { api.nvim_buf_line_count(api.nvim_win_get_buf(conv)), 0 })
    require("dev.activity").align(conv, true)
    require("dev.activity").update_follow(key)
  end
  -- The windows the panel is made of when one closes, not when it opened: the strip may be open
  -- already (a bar refresh during the open shows it) and `fit` closes it to lay the panel out
  -- again; the status pane comes and goes with the harness of the session shown.
  local closed = api.nvim_create_autocmd("WinClosed", {
    callback = function(ev)
      if not vim.tbl_contains(core_wins(p), tonumber(ev.match)) then
        return
      end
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
  p.bufs = bufs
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
  require("dev.agents").refresh()
  require("dev.tree").auto()
  vim.schedule(require("dev.seen").mark)
end

--- Opens or closes the status pane of panel `p` as the harness of the session shown wants it.
local function restatus(p)
  local statusline = require("dev.statusline")
  local wanted = statusline.wanted(p.root)
  if wanted and not p.status then
    keep_view(p, function()
      local status = statusline.open(p.input, p.root)
      if status then
        M.own(status.win)
        p.status = status
        p.bufs[status.win] = api.nvim_win_get_buf(status.win)
        api.nvim_win_set_height(status.win, 1)
        require("dev.input").resize(p.input)
      end
    end)
  elseif not wanted and p.status then
    local status = p.status
    p.status, p.bufs[status.win] = nil, nil
    status.stop()
    keep_view(p, function()
      pcall(api.nvim_win_close, status.win, true)
    end)
  end
end

--- Brings the status pane of the current tabpage's panel up to date with the session shown:
--- there or not, and run again when what it is told changed. With the bars of the input.
function M.check_status()
  local p = current()
  if not p then
    return
  end
  -- Not while an autocmd forbids changing the layout: the next bar update does it.
  pcall(restatus, p)
  require("dev.statusline").check(p.root)
end

--- The editor window the cursor was last in, by tabpage.
local came_from = {}

--- Goes back to the editor window the cursor came from to a panel window.
function M.back()
  local win = M.editor_win(came_from[api.nvim_get_current_tabpage()]) or M.new_editor_win()
  api.nvim_set_current_win(win)
end

--- Puts back a window that is not the panel's but shows one of its buffers (the jump list of
--- a window split from a panel window, `:buffer`, a buffer line): closes it if it was split
--- off a panel window, else puts it on the buffer it showed before; then goes to the panel's
--- own window for that buffer.
local function guard()
  local win, buf = api.nvim_get_current_win(), api.nvim_get_current_buf()
  if not vim.b[buf].dev_panel or vim.w[win].dev_panel or api.nvim_win_get_config(win).relative ~= "" then
    return
  end
  vim.bo[buf].buflisted = false
  vim.cmd("clearjumps")
  local alt = vim.fn.bufnr("#")
  local editors = vim.tbl_filter(function(w)
    return api.nvim_win_get_config(w).relative == "" and not vim.w[w].dev_panel
  end, api.nvim_tabpage_list_wins(0))
  if vim.w[win].dev_split and #editors > 1 then
    api.nvim_win_close(win, true)
  elseif alt > 0 and alt ~= buf and api.nvim_buf_is_loaded(alt) and not vim.b[alt].dev_panel then
    api.nvim_win_set_buf(win, alt)
  elseif #editors > 1 then
    api.nvim_win_close(win, true)
  else
    api.nvim_win_set_buf(win, api.nvim_create_buf(true, false))
  end
  local root = vim.b[buf].dev_root
  if root and api.nvim_buf_is_valid(buf) then
    local sessions = require("dev.sessions")
    local key = vim.b[buf].dev_conv
    -- The buffer of another session than the one shown: that session is shown.
    if key and not sessions.is_current(key) then
      sessions.switch(root, sessions.name_of(key))
    end
    M.open(root)
    for _, w in ipairs(vim.fn.win_findbuf(buf)) do
      if vim.w[w].dev_panel then
        return api.nvim_set_current_win(w)
      end
    end
  end
end

function M.setup(group)
  -- A window opened beside the panel (neo-tree's on the left, a `:vertical topleft` split)
  -- narrows it: it takes the whole width back.
  api.nvim_create_autocmd("WinResized", {
    group = group,
    callback = function()
      local p = current()
      if not p or p.fitting then
        return
      end
      if api.nvim_win_get_width(p.input) ~= vim.o.columns then
        M.fit()
      end
      -- Windows evened out give the strip their share of the width: it keeps its own.
      if p.strip and api.nvim_win_is_valid(p.strip) and api.nvim_win_get_width(p.strip) ~= p.strip_width then
        api.nvim_win_set_width(p.strip, p.strip_width)
      end
    end,
  })
  api.nvim_create_autocmd("WinLeave", {
    group = group,
    callback = function()
      local win = api.nvim_get_current_win()
      if not vim.w[win].dev_panel and api.nvim_win_get_config(win).relative == "" then
        came_from[api.nvim_get_current_tabpage()] = win
      end
    end,
  })
  api.nvim_create_autocmd("WinNew", {
    group = group,
    callback = function()
      if vim.b.dev_panel then
        vim.w.dev_split = true
      end
    end,
  })
  api.nvim_create_autocmd({ "BufWinEnter", "WinEnter" }, {
    group = group,
    callback = function(ev)
      if vim.b[ev.buf].dev_panel or vim.b.dev_panel then
        -- Not while the buffer is being switched.
        vim.schedule(guard)
      end
    end,
  })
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
