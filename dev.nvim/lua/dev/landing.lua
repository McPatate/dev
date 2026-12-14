local api = vim.api

--- The page nvim opens on without a file: the dad in the door asking, the keys to start from
--- (the workspace picker, a new workspace, the panel), and the workspaces the editor was in last. It goes
--- as soon as a buffer is opened; it is in neither the buffer list nor the jump list.
local M = {}

local ns = api.nvim_create_namespace("dev.landing")

--- The landing page: `{ buf, group, recent? }` while it shows.
local page

M.TITLE = "Are ya winning, son?"

-- The title in big letters on one, two and three lines.
local BIG = {
  {
    [[   _                                            _                 _                                         ___]],
    [[  /_\    _ _   ___     _  _   __ _    __ __ __ (_)  _ _    _ _   (_)  _ _    __ _         ___  ___   _ _   |__ \]],
    [[ / _ \  | '_| / -_)   | || | / _` |   \ V  V / | | | ' \  | ' \  | | | ' \  / _` |       (_-< / _ \ | ' \    /_/]],
    [[/_/ \_\ |_|   \___|    \_, | \__,_|    \_/\_/  |_| |_||_| |_||_| |_| |_||_| \__, |  _    /__/ \___/ |_||_|  (_)]],
    [[                       |__/                                                 |___/  ( )]],
  },
  {
    [[   _]],
    [[  /_\    _ _   ___     _  _   __ _]],
    [[ / _ \  | '_| / -_)   | || | / _` |]],
    [[/_/ \_\ |_|   \___|    \_, | \__,_|]],
    [[                       |__/]],
    [[          _                 _                                         ___]],
    [[__ __ __ (_)  _ _    _ _   (_)  _ _    __ _         ___  ___   _ _   |__ \]],
    [[\ V  V / | | | ' \  | ' \  | | | ' \  / _` |       (_-< / _ \ | ' \    /_/]],
    [[ \_/\_/  |_| |_||_| |_||_| |_| |_||_| \__, |  _    /__/ \___/ |_||_|  (_)]],
    [[                                      |___/  ( )]],
  },
  {
    [[   _]],
    [[  /_\    _ _   ___     _  _   __ _]],
    [[ / _ \  | '_| / -_)   | || | / _` |]],
    [[/_/ \_\ |_|   \___|    \_, | \__,_|]],
    [[                       |__/]],
    [[          _                 _]],
    [[__ __ __ (_)  _ _    _ _   (_)  _ _    __ _]],
    [[\ V  V / | | | ' \  | ' \  | | | ' \  / _` |]],
    [[ \_/\_/  |_| |_||_| |_||_| |_| |_||_| \__, |  _]],
    [[                                      |___/  ( )]],
    [[                   ___]],
    [[ ___  ___   _ _   |__ \]],
    [[(_-< / _ \ | ' \    /_/]],
    [[/__/ \___/ |_||_|  (_)]],
  },
}

-- The dad in the doorway, a stick figure with his hat and his pipe, its smoke rising; the
-- door swung open into the room, towards the son. Shorter ones for shorter windows.
local DADS = {
  {
    [[ _______________]],
    [[|           )   |\]],
    [[|          (    | \]],
    [[|     ___   )   |  \]],
    [[|    _|_|_ (    |   \]],
    [[|     (_)=u     |    |]],
    [[|     /|\       |    |]],
    [[|    / | \      |    |]],
    [[|      |        |    |]],
    [[|     / \       |    |]],
    [[|    /   \      |  o |]],
    [[|_______________|    |]],
    [[                 \   |]],
    [[                  \  |]],
    [[                   \ |]],
    [[                    \|]],
  },
  {
    [[ _______________]],
    [[|           )   |\]],
    [[|          (    | \]],
    [[|     ___   )   |  \]],
    [[|    _|_|_ (    |   \]],
    [[|     (_)=u     |    |]],
    [[|     /|\       |    |]],
    [[|      |        |    |]],
    [[|     / \       |    |]],
    [[|_______________|  o |]],
    [[                 \   |]],
    [[                  \  |]],
    [[                   \ |]],
    [[                    \|]],
  },
  {
    [[ ___________]],
    [[|       )   |\]],
    [[|  ___ (    | \]],
    [[| _|_|_ )   |  |]],
    [[|  (_)=u    |  |]],
    [[|  /|\      |  |]],
    [[|  / \      |o |]],
    [[|___________|  |]],
    [[             \ |]],
    [[              \|]],
  },
}

--- The keys the page offers, with the global key that does the same.
local KEYS = {
  { "p", "pick a workspace or PR", "<leader>aP" },
  { "w", "new workspace", nil },
  { "q", "quit", nil },
}

--- A line of the page: `{ text, kind }[]`, kind one of `title`, `art`, `key`, `text`, `hint`.
local function width_of(line)
  local w = 0
  for _, seg in ipairs(line) do
    w = w + api.nvim_strwidth(seg[1])
  end
  return w
end

local function plain(lines, kind)
  return vim.tbl_map(function(l)
    return { { l, kind } }
  end, lines)
end

--- The keys, then the recent contexts (`recent`: `{ label }[]`) when given.
local function keys_block(recent)
  local out = {}
  for _, k in ipairs(KEYS) do
    out[#out + 1] = { { k[1], "key" }, { ("   %-24s"):format(k[2]), "text" }, { k[3] or "", "hint" } }
  end
  if recent and #recent > 0 then
    out[#out + 1] = {}
    out[#out + 1] = { { "recent", "hint" } }
    for i, r in ipairs(recent) do
      out[#out + 1] = { { tostring(i), "key" }, { "   " .. r.label, "text" } }
    end
  end
  return out
end

local titles = {}

local function title(i)
  if not titles[i] then
    titles[i] = plain(BIG[i], "title")
  end
  return titles[i]
end

local function size(lines)
  local w = 0
  for _, l in ipairs(lines) do
    w = math.max(w, type(l) == "string" and #l or width_of(l))
  end
  return w, #lines
end

--- What the page shows in a window `width` x `height`: the title dead centre, the dad in his
--- door above it at its left, the keys under it; the dad goes first, then the keys, when they
--- do not fit. Returns `{ row, col, lines }[]`, 0-based.
function M.layout(width, height, recent)
  local best, score = nil, -1
  for _, i in ipairs({ 1, 2, 3, 0 }) do
    local tw, th = size(BIG[i] or { M.TITLE })
    if tw <= width and th <= height then
      local top, left = math.floor((height - th) / 2), math.floor((width - tw) / 2)
      local placed = { { top, left, i > 0 and title(i) or plain({ M.TITLE }, "title") } }
      local s = 0
      for d = 1, #DADS do
        local dw, dh = size(DADS[d])
        if dh + 1 <= top and dw <= width then
          placed[2] = { top - 1 - dh, math.min(left, width - dw), plain(DADS[d], "art") }
          s = 2
          break
        end
      end
      local below = top + th + 1
      for _, k in ipairs({ keys_block(recent), keys_block(nil) }) do
        local kw, kh = size(k)
        if below + kh <= height and kw <= width then
          placed[#placed + 1] = { below, math.floor((width - kw) / 2), k }
          s = s + 1
          break
        end
      end
      -- The dad first, then the keys, then the biggest letters.
      if s > score then
        best, score = placed, s
      end
    end
  end
  return best or { { math.floor((height - 1) / 2), 0, plain({ M.TITLE:sub(1, width) }, "title") } }
end

local GROUPS = {
  title = "DevLandingTitle",
  art = "DevLandingArt",
  key = "DevLandingKey",
  hint = "DevLandingHint",
}

function M.highlights()
  local links = {
    DevLandingTitle = "Title",
    DevLandingArt = "Comment",
    DevLandingKey = "Special",
    DevLandingHint = "Comment",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

--- The lines of the page in a window `width` x `height`, and their highlights
--- (`{ row, start, end, group }`), and the place of the first key.
function M.render(width, height, recent)
  local lines, hls, first_key = {}, {}, nil
  for r = 1, height do
    lines[r] = ""
  end
  for _, b in ipairs(M.layout(width, height, recent)) do
    for j, l in ipairs(b[3]) do
      local row = b[1] + j - 1
      local text = #l > 0 and (" "):rep(b[2]) or ""
      for _, seg in ipairs(l) do
        if GROUPS[seg[2]] and seg[1]:find("%S") then
          hls[#hls + 1] = { row, #text, #text + #seg[1], GROUPS[seg[2]] }
        end
        if seg[2] == "key" and not first_key then
          first_key = { row + 1, #text }
        end
        text = text .. seg[1]
      end
      lines[row + 1] = (text:gsub("%s+$", ""))
    end
  end
  return lines, hls, first_key
end

--- Draws the page in `win`.
local function draw(win)
  local buf = page.buf
  local lines, hls, first_key = M.render(api.nvim_win_get_width(win), api.nvim_win_get_height(win), page.recent)
  vim.bo[buf].modifiable = true
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    api.nvim_buf_set_extmark(buf, ns, h[1], h[2], { end_col = math.min(h[3], #lines[h[1] + 1]), hl_group = h[4] })
  end
  if first_key and api.nvim_get_current_win() == win then
    api.nvim_win_set_cursor(win, first_key)
  end
end

local function redraw()
  if not page then
    return
  end
  for _, w in ipairs(vim.fn.win_findbuf(page.buf)) do
    draw(w)
  end
end

--- Takes the page away: a window that shows it is closed, the last one of its tabpage getting
--- an empty buffer.
function M.close()
  local p = page
  page = nil
  if not p then
    return
  end
  pcall(api.nvim_del_augroup_by_id, p.group)
  if api.nvim_buf_is_valid(p.buf) then
    for _, w in ipairs(vim.fn.win_findbuf(p.buf)) do
      local others = vim.iter(api.nvim_tabpage_list_wins(api.nvim_win_get_tabpage(w))):any(function(o)
        return o ~= w
          and api.nvim_win_get_config(o).relative == ""
          and require("dev.client").is_file_buf(api.nvim_win_get_buf(o))
      end)
      if not (others and pcall(api.nvim_win_close, w, true)) then
        api.nvim_win_set_buf(w, api.nvim_create_buf(true, false))
      end
    end
    pcall(api.nvim_buf_delete, p.buf, { force = true })
  end
end

--- Whether the page shows.
function M.is_open()
  return page ~= nil and api.nvim_buf_is_valid(page.buf)
end

local function plural(n, word)
  return ("%d %s%s"):format(n, word, n == 1 and "" or "s")
end

--- The workspaces the editor was in last, newest first, from the daemon's list and the sessions
--- this editor saved when leaving their trees: `name · 2 trees · 4 files to review`.
local function recent_workspaces(list)
  local context = require("dev.pr.context")
  local out = {}
  for _, w in ipairs(list) do
    if not w.missing then
      local at, files = 0, 0
      for _, t in ipairs(#w.trees > 0 and w.trees or { { path = w.home } }) do
        local stat = vim.uv.fs_stat(context.session_file(t.path))
        at = math.max(at, stat and stat.mtime.sec or 0)
        files = files + (tonumber(t.review_files) or 0)
      end
      local parts = { w.name }
      if #w.trees > 1 or require("dev.workspace").named(w) then
        parts[#parts + 1] = plural(#w.trees, "tree")
      end
      if files > 0 then
        parts[#parts + 1] = plural(files, "file") .. " to review"
      end
      -- The one the editor started in comes first, and says so.
      local here = context.here()
      local inside = w.home == here or vim.iter(w.trees):any(function(t)
        return t.path == here
      end)
      if inside then
        parts[#parts + 1] = "you are here"
      end
      out[#out + 1] = { workspace = w, label = table.concat(parts, " · "), at = at, here = inside }
    end
  end
  table.sort(out, function(a, b)
    if a.here ~= b.here then
      return a.here
    end
    return a.at > b.at
  end)
  return vim.list_slice(out, 1, 5)
end

--- The contexts of PRs and branches the editor was in last, newest first, from the daemon's
--- local list and the sessions this editor saved when leaving them; the workspaces with a
--- daemon that has them.
local function load_recent()
  local ws = require("dev.workspace")
  ws.load(function(list)
    if not page or ws.supported() == false then
      return
    end
    page.recent = recent_workspaces(list or {})
    redraw()
  end)
  local context = require("dev.pr.context")
  context.load(function(listed)
    if not page or ws.supported() ~= false then
      return
    end
    local out = {}
    for _, c in ipairs(listed or {}) do
      if c.kind ~= "local" and not c.missing then
        local stat = vim.uv.fs_stat(context.session_file(c.path))
        out[#out + 1] = { path = c.path, label = context.label(c.path) or c.path, at = stat and stat.mtime.sec or 0 }
      end
    end
    table.sort(out, function(a, b)
      return a.at > b.at
    end)
    page.recent = vim.list_slice(out, 1, 5)
    redraw()
  end)
end

local function actions(buf)
  local function map(lhs, fn, desc)
    vim.keymap.set("n", lhs, fn, { buf = buf, nowait = true, desc = "dev: " .. desc })
  end
  map("p", function()
    vim.cmd("DevPR")
  end, "pick a workspace or PR")
  map("w", function()
    require("dev.pr.picker").new_workspace()
  end, "new workspace")
  map("q", "<Cmd>qa<CR>", "quit")
  for i = 1, 5 do
    map(tostring(i), function()
      local r = page and page.recent and page.recent[i]
      if r and r.workspace then
        require("dev.pr.context").switch(require("dev.pr.picker").landing_of(r.workspace))
      elseif r then
        require("dev.pr.context").switch(r.path)
      end
    end, "go to recent workspace " .. i)
  end
end

--- Shows the page in window `win` (default: the current one), in place of its buffer.
function M.show(win)
  win = win or api.nvim_get_current_win()
  M.close()
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  -- No 'filetype': its autocmds and ftplugin search would cost the first paint.
  vim.b[buf].dev_landing = true
  page = { buf = buf, group = api.nvim_create_augroup("dev.landing", { clear = true }) }
  M.highlights()
  local replaced = api.nvim_win_get_buf(win)
  api.nvim_win_set_buf(win, buf)
  -- The empty buffer nvim started with: nothing behind the page in the buffer list.
  if replaced ~= buf and api.nvim_buf_get_name(replaced) == "" and not vim.bo[replaced].modified then
    pcall(api.nvim_buf_delete, replaced, {})
  end
  for name, value in pairs({
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    statuscolumn = "",
    colorcolumn = "",
    cursorline = false,
    list = false,
    spell = false,
    wrap = false,
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  actions(buf)
  draw(win)
  local group = page.group
  api.nvim_create_autocmd({ "VimResized", "WinResized" }, { group = group, callback = redraw })
  api.nvim_create_autocmd("BufWinEnter", {
    group = group,
    callback = function(ev)
      -- The page stays until a file is opened: the panel beside it is no reason to leave.
      if ev.buf ~= buf and api.nvim_win_get_config(0).relative == "" and require("dev.client").is_file_buf(ev.buf) then
        vim.schedule(M.close)
      end
    end,
  })
  api.nvim_create_autocmd("BufWipeout", {
    group = group,
    buf = buf,
    callback = function()
      if page and page.buf == buf then
        pcall(api.nvim_del_augroup_by_id, group)
        page = nil
      end
    end,
  })
  -- After the first paint: the list comes from a dev client, which may have to start.
  vim.schedule(load_recent)
end

--- Another start screen the user set up, if any.
local function other_start_screen()
  local snacks = package.loaded.snacks
  if snacks then
    local ok, on = pcall(function()
      local d = snacks.config.dashboard
      return d and d.enabled
    end)
    if ok and on then
      return true
    end
  end
  return package.loaded.alpha ~= nil
    or package.loaded.dashboard ~= nil
    or package.loaded["mini.starter"] ~= nil
    or vim.g.loaded_startify ~= nil
end

--- Whether nvim started on nothing: no file, no stdin, no session, a UI on a terminal, one
--- window on the empty buffer, and no other start screen.
function M.wanted()
  if vim.fn.argc(-1) > 0 or vim.v.this_session ~= "" then
    return false
  end
  for _, a in ipairs(vim.v.argv) do
    if a == "-" or a == "-S" then
      return false
    end
  end
  local buf = api.nvim_get_current_buf()
  if
    api.nvim_buf_get_name(buf) ~= ""
    or vim.bo[buf].modified
    or vim.bo[buf].buftype ~= ""
    or vim.bo[buf].filetype ~= ""
    or api.nvim_buf_line_count(buf) > 1
    or api.nvim_buf_get_lines(buf, 0, 1, false)[1] ~= ""
  then
    return false
  end
  local wins = vim.tbl_filter(function(w)
    return api.nvim_win_get_config(w).relative == ""
  end, api.nvim_list_wins())
  if #wins ~= 1 then
    return false
  end
  local uis = api.nvim_list_uis()
  if #uis == 0 or (uis[1].stdout_tty and not uis[1].stdin_tty) then
    return false
  end
  return not other_start_screen()
end

--- Shows the page now if nvim started on nothing.
function M.start()
  if M.wanted() then
    M.show()
  end
end

return M
