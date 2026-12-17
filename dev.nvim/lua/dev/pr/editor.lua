local api = vim.api
local util = require("dev.pr.util")

local M = {}

--- Milliseconds after the last keystroke in insert mode before the draft is written to disk.
M.DRAFT_DELAY = 300

--- The editors whose text is not saved yet, by key: `{ buf, win?, target, timer?, sending? }`.
--- A closed one keeps its hidden buffer, and its text on disk.
local editors = {}

--- The unsaved texts on disk, by root then key: `{ text, title }`; nil until read.
local drafts

local function file()
  return vim.fn.stdpath("state") .. "/dev/pr-drafts.json"
end

local function load()
  if drafts then
    return drafts
  end
  drafts = {}
  local f = io.open(file(), "r")
  if f then
    local ok, data = pcall(vim.json.decode, f:read("*a"), { luanil = { object = true, array = true } })
    f:close()
    if ok and type(data) == "table" then
      drafts = data
    end
  end
  return drafts
end

local function write()
  local path = file()
  vim.fn.mkdir(vim.fs.dirname(path), "p")
  local tmp = path .. ".tmp"
  local ok, err = pcall(vim.fn.writefile, { vim.json.encode(drafts) }, tmp)
  if ok then
    ok, err = os.rename(tmp, path)
  end
  if not ok then
    util.notify("comment draft not saved: " .. tostring(err), vim.log.levels.ERROR)
  end
end

local function set_draft(root, key, draft)
  local d = load()
  local old = d[root] and d[root][key]
  if vim.deep_equal(old, draft) then
    return
  end
  d[root] = d[root] or {}
  d[root][key] = draft
  if next(d[root]) == nil then
    d[root] = nil
  end
  write()
end

local function text_of(buf)
  return table.concat(api.nvim_buf_get_lines(buf, 0, -1, false), "\n")
end

--- Writes the text of editor `e` to disk now.
local function keep(e)
  if e.timer then
    e.timer:stop()
  end
  if e.done or not api.nvim_buf_is_valid(e.buf) then
    return
  end
  local text = text_of(e.buf)
  local draft = vim.trim(text) ~= "" and text ~= (e.target.text or "") and { text = text, title = e.target.title }
  set_draft(e.target.root, e.target.key, draft or nil)
end

local function keep_soon(e)
  e.timer = e.timer or assert(vim.uv.new_timer())
  e.timer:start(
    M.DRAFT_DELAY,
    0,
    vim.schedule_wrap(function()
      keep(e)
    end)
  )
end

local function footer(e, text)
  e.status = text
  if e.win and api.nvim_win_is_valid(e.win) then
    -- Cut at its end: the window would cut its start.
    local cut = util.first_line(text, api.nvim_win_get_width(e.win) - 4)
    api.nvim_win_set_config(e.win, { footer = " " .. cut .. " ", footer_pos = "right" })
  end
end

local HINT = "s or :w saves · q closes, keeping the text"
--- For a target that can also go to GitHub at once (`now`).
local HINT_NOW = "s or :w saves in the review · S sends it now · q closes, keeping the text"

--- Ends editor `e`: its draft, buffer and window go.
local function finish(e)
  e.done = true
  if e.timer then
    e.timer:stop()
    e.timer:close()
    e.timer = nil
  end
  editors[e.target.key .. "\0" .. e.target.root] = nil
  set_draft(e.target.root, e.target.key, nil)
  if e.win and api.nvim_win_is_valid(e.win) then
    pcall(api.nvim_win_close, e.win, true)
  end
  if api.nvim_buf_is_valid(e.buf) then
    pcall(api.nvim_buf_delete, e.buf, { force = true })
  end
end

--- Saves the text of `e`; with `now`, it is also posted on GitHub at once, on its own.
local function save(e, now)
  if e.sending then
    return
  end
  local body = vim.trim(text_of(e.buf))
  if body == "" and not e.target.empty then
    return footer(e, "nothing to save: the text is empty")
  end
  keep(e)
  e.sending = true
  -- What is sent is what gets dropped once saved.
  vim.bo[e.buf].modifiable = false
  footer(e, now and "sending…" or "saving…")
  e.target.send(body, function(err)
    e.sending = false
    if api.nvim_buf_is_valid(e.buf) then
      vim.bo[e.buf].modifiable = true
    end
    if err then
      footer(e, err)
      util.notify(err .. " · your text is kept in the editor", vim.log.levels.WARN)
      return
    end
    finish(e)
  end, now)
end

local function make_buf(e)
  local target = e.target
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].buftype = "acwrite"
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].swapfile = false
  api.nvim_buf_set_name(buf, ("dev://pr/%s/%s"):format(target.root, target.key))
  vim.bo[buf].filetype = "markdown"
  -- A comment is prose: no completion menu over it (the convention completion plugins follow).
  vim.b[buf].completion = false
  local function on(events, fn)
    api.nvim_create_autocmd(events, { buf = buf, callback = fn })
  end
  on("BufWriteCmd", function()
    save(e)
  end)
  on("TextChanged", function()
    -- A draft must not make `:q` or `:qa` fail: it is on disk.
    vim.bo[buf].modified = false
    keep(e)
  end)
  -- Not 'modified' on each keystroke: a change of it redraws every window with a status line.
  on("TextChangedI", function()
    keep_soon(e)
  end)
  on({ "InsertLeave", "BufHidden", "BufUnload" }, function()
    if api.nvim_buf_is_valid(buf) then
      vim.bo[buf].modified = false
    end
    keep(e)
  end)
  vim.keymap.set("n", "s", function()
    save(e)
  end, { buf = buf, desc = "dev: save the comment" })
  vim.keymap.set("n", "S", function()
    if not e.target.now then
      return footer(e, "this text only goes out with the review: s saves it")
    end
    if vim.trim(text_of(e.buf)) == "" then
      return footer(e, "nothing to send: the text is empty")
    end
    util.confirm(("dev: post this %s on GitHub now, on its own?"):format(e.target.now), "send now", function()
      save(e, true)
    end)
  end, { buf = buf, desc = "dev: send the comment now, outside the review" })
  vim.keymap.set("n", "q", function()
    pcall(api.nvim_win_close, 0, false)
  end, { buf = buf, desc = "dev: close, keeping the text" })
  return buf
end

--- Opens the comment editor of `target`: `{ root, key, title, text?, cursor?, empty?, now?,
--- send(body, done, now) }`. `now` ("comment", "reply") says the text can also be posted on GitHub
--- at once, which `S` asks for: `send` then gets `now` true. `key` names what is written (the same key brings the same text back, after the
--- window was closed or the editor restarted), `text` is the text to start from without a
--- draft, `cursor` the place to put the cursor at in a new window, `empty` allows saving an
--- empty text, and `send` saves the text, calling `done(err_message?)`; the editor goes once it
--- is saved, and keeps the text on an error, which it shows.
function M.open(target)
  local id = target.key .. "\0" .. target.root
  local e = editors[id]
  if e and api.nvim_buf_is_valid(e.buf) then
    e.target = target
  else
    e = { target = target }
    editors[id] = e
    e.buf = make_buf(e)
    local saved = (load()[target.root] or {})[target.key]
    local text = saved and saved.text or target.text or ""
    api.nvim_buf_set_lines(e.buf, 0, -1, false, vim.split(text, "\n", { plain = true }))
    vim.bo[e.buf].modified = false
  end
  if e.win and api.nvim_win_is_valid(e.win) then
    api.nvim_set_current_win(e.win)
    return e
  end
  local width = math.min(80, vim.o.columns - 4)
  local height = math.min(math.max(6, api.nvim_buf_line_count(e.buf) + 1), math.floor(vim.o.lines / 2))
  e.win = api.nvim_open_win(e.buf, true, {
    relative = "editor",
    row = math.max(0, math.floor((vim.o.lines - height) / 2) - 1),
    col = math.floor((vim.o.columns - width) / 2),
    width = width,
    height = height,
    border = vim.o.winborder == "" and "rounded" or nil,
    title = " " .. target.title .. " ",
    title_pos = "center",
  })
  footer(e, e.status or (e.target.now and HINT_NOW or HINT))
  for name, value in pairs({
    wrap = true,
    linebreak = true,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    statuscolumn = "",
    winfixbuf = true,
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = e.win })
  end
  if target.cursor then
    pcall(api.nvim_win_set_cursor, e.win, target.cursor)
  end
  if vim.trim(text_of(e.buf)) == "" then
    -- After the picker that may have opened it is done with the mode.
    vim.schedule(function()
      if api.nvim_get_current_win() == e.win then
        vim.cmd.startinsert()
      end
    end)
  end
  return e
end

--- The editor of `key` in `root`, if one holds unsaved text.
function M.get(root, key)
  return editors[key .. "\0" .. root]
end

--- Drops what is written for `key` in `root` (what it was about is gone).
function M.drop(root, key)
  local e = editors[key .. "\0" .. root]
  if e then
    finish(e)
  else
    set_draft(root, key, nil)
  end
end

--- Writes the text of every open editor to disk; for when the editor exits.
function M.keep_all()
  for _, e in pairs(editors) do
    keep(e)
  end
end

function M.setup(group)
  api.nvim_create_autocmd("VimLeavePre", { group = group, callback = M.keep_all })
end

return M
