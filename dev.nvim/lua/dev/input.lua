local api = vim.api
local history = require("dev.history")

local M = {}

M.MIN_HEIGHT = 3
M.MAX_HEIGHT = 10

--- Milliseconds after the last keystroke before the draft is written to disk.
M.DRAFT_DELAY = 300

--- Called with `(root, text)` when the input of `root` is sent, after `text` went to the
--- prompt history; set by `dev`.
---@type fun(root: string, text: string)
M.on_send = function() end

--- Display name of the agent `root` sends to; set by `dev`.
---@type fun(root: string): string
M.agent_name = function()
  return "agent"
end

---@type table<string, integer>
local bufs = {}

local ns = api.nvim_create_namespace("dev.input")

--- Sends waiting for the running turn to end, by root: `{ id, note? }[]` in queue order.
---@type table<string, table[]>
local queues = {}

--- Position in the prompt history while browsing it, and the draft that was being typed.
---@type table<string, { index: integer, draft: string[] }>
local browsing = {}

---@type table<string, uv.uv_timer_t>
local timers = {}

function M.highlights()
  local links = {
    DevInputHint = "Comment",
    DevInputQueue = "DiagnosticInfo",
    DevInputPrompt = "DevPrompt",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

--- Sets the text height of input window `win` to its content, within MIN_HEIGHT..MAX_HEIGHT.
function M.resize(win)
  if not api.nvim_win_is_valid(win) then
    return
  end
  local lines = api.nvim_win_text_height(win, {}).all
  -- The API's height includes the winbar, `winheight()` does not.
  local bar = api.nvim_win_get_height(win) - vim.fn.winheight(win)
  -- Lines freed by shrinking go to the conversation window: hand them to the editor windows.
  local conv = require("dev.panel").conv_of(win)
  local conv_height = conv and api.nvim_win_is_valid(conv) and api.nvim_win_get_height(conv)
  api.nvim_win_set_height(win, bar + math.min(M.MAX_HEIGHT, math.max(M.MIN_HEIGHT, lines)))
  if conv_height then
    api.nvim_win_set_height(conv, conv_height)
  end
  if lines <= M.MAX_HEIGHT then
    api.nvim_win_call(win, function()
      vim.fn.winrestview({ topline = 1 })
    end)
  end
end

local function resize_all(buf)
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    M.resize(w)
  end
end

--- Shows who the input goes to and the keys while the input of `root` is empty.
function M.hint(root)
  local buf = bufs[root]
  if not (buf and api.nvim_buf_is_valid(buf)) then
    return
  end
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  if api.nvim_buf_line_count(buf) == 1 and api.nvim_buf_get_lines(buf, 0, 1, false)[1] == "" then
    local text = ("ask %s · s send · ^p history · q close"):format(M.agent_name(root))
    api.nvim_buf_set_extmark(buf, ns, 0, 0, {
      virt_text = { { text, "DevInputHint" } },
      virt_text_pos = "overlay",
    })
  end
end

local function text_of(buf)
  return vim.trim(table.concat(api.nvim_buf_get_lines(buf, 0, -1, false), "\n"))
end

--- Writes the unsent text of `root` to disk now, dropping a pending delayed write.
function M.save_draft(root)
  local timer = timers[root]
  if timer then
    timer:stop()
  end
  local buf = bufs[root]
  if buf and api.nvim_buf_is_valid(buf) then
    history.save_draft(root, text_of(buf))
  end
end

local function save_draft_soon(root)
  local timer = timers[root]
  if not timer then
    timer = assert(vim.uv.new_timer())
    timers[root] = timer
  end
  timer:start(
    M.DRAFT_DELAY,
    0,
    vim.schedule_wrap(function()
      M.save_draft(root)
    end)
  )
end

local function set_text(root, lines)
  local buf = bufs[root]
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modified = false
  resize_all(buf)
  M.hint(root)
  M.save_draft(root)
end

function M.is_empty(root)
  return text_of(M.buf(root)) == ""
end

--- Puts `text` back in the input of `root` if it is empty; returns whether it did.
function M.restore(root, text)
  if not M.is_empty(root) then
    return false
  end
  set_text(root, vim.split(text, "\n", { plain = true }))
  return true
end

local function submit(root)
  local buf = bufs[root]
  local text = text_of(buf)
  if text == "" then
    vim.notify("dev: nothing to send", vim.log.levels.WARN)
    return
  end
  local err = history.add(root, text)
  if err then
    vim.notify("dev: prompt not saved to the history: " .. err, vim.log.levels.ERROR)
  end
  browsing[root] = nil
  vim.cmd.stopinsert()
  set_text(root, {})
  M.on_send(root, text)
end

--- Replaces the input with the prompt `step` entries away in the history of `root` (-1 =
--- older). Going past the newest one brings back what was being typed.
local function browse(root, step)
  local list = history.list(root)
  local b = browsing[root]
  local index = (b and b.index or #list + 1) + step
  if index < 1 or index > #list + 1 then
    return
  end
  b = b or { draft = api.nvim_buf_get_lines(bufs[root], 0, -1, false) }
  if index == #list + 1 then
    browsing[root] = nil
    set_text(root, b.draft)
    return
  end
  b.index = index
  browsing[root] = b
  set_text(root, vim.split(list[index], "\n", { plain = true }))
end

--- The input buffer of `root`, created on first use (with the draft left by an earlier
--- session, if any) and kept afterwards.
function M.buf(root)
  local buf = bufs[root]
  if buf and api.nvim_buf_is_valid(buf) then
    return buf
  end
  buf = api.nvim_create_buf(false, true)
  bufs[root] = buf
  api.nvim_buf_set_name(buf, "dev://input" .. root)
  vim.bo[buf].buftype = "acwrite"
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].swapfile = false
  vim.bo[buf].filetype = "markdown"
  vim.b[buf].dev_root = root
  -- blink.cmp's opt-out: the prompt is prose, word and snippet popups are noise there.
  vim.b[buf].completion = false
  local draft = history.draft(root)
  if draft then
    api.nvim_buf_set_lines(buf, 0, -1, false, vim.split(draft, "\n", { plain = true }))
    vim.bo[buf].modified = false
  end
  local function send()
    submit(root)
  end
  api.nvim_create_autocmd("BufWriteCmd", { buf = buf, callback = send })
  api.nvim_create_autocmd({ "TextChanged", "TextChangedI" }, {
    buf = buf,
    callback = function()
      -- A draft must not make `:qa` fail with "No write since last change".
      vim.bo[buf].modified = false
      resize_all(buf)
      M.hint(root)
      save_draft_soon(root)
    end,
  })
  api.nvim_create_autocmd({ "InsertLeave", "BufLeave", "BufHidden" }, {
    buf = buf,
    callback = function()
      M.save_draft(root)
    end,
  })
  -- The agent can change while the input is empty.
  api.nvim_create_autocmd({ "BufWinEnter", "BufEnter" }, {
    buf = buf,
    callback = function()
      M.hint(root)
    end,
  })
  vim.keymap.set("n", "s", send, { buf = buf, desc = "dev: send" })
  vim.keymap.set("n", "<C-p>", function()
    browse(root, -1)
  end, { buf = buf, desc = "dev: older prompt" })
  vim.keymap.set("n", "<C-n>", function()
    browse(root, 1)
  end, { buf = buf, desc = "dev: newer prompt" })
  vim.keymap.set("n", "q", function()
    require("dev.panel").close()
  end, { buf = buf, desc = "dev: close the panel, keeping the draft" })
  return buf
end

--- Writes every unsent text to disk; for when the editor exits.
function M.save_drafts()
  for root in pairs(bufs) do
    M.save_draft(root)
  end
end

--- Winbar of an input window: the sends waiting for the running turn, empty without any.
local function queue_bar(root)
  local queue = queues[root] or {}
  local last = queue[#queue]
  if not last then
    return ""
  end
  local note = last.note and vim.split(vim.trim(last.note), "\n", { plain = true })[1] or "sketch"
  return ("%%#DevInputQueue# ⧗ %d queued%%#DevInputHint# · %s"):format(#queue, (note:gsub("%%", "%%%%")))
end

--- Sets the sends of `root` that wait for the running turn to end, in queue order.
function M.set_queue(root, queue)
  queues[root] = queue
  local buf = bufs[root]
  if not (buf and api.nvim_buf_is_valid(buf)) then
    return
  end
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    api.nvim_set_option_value("winbar", queue_bar(root), { scope = "local", win = w })
    M.resize(w)
  end
end

function M.setup_win(win)
  for name, value in pairs({
    winfixheight = true,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    cursorline = false,
    wrap = true,
    linebreak = true,
    winbar = queue_bar(vim.b[api.nvim_win_get_buf(win)].dev_root),
    statuscolumn = "%#DevInputPrompt#%{v:lnum == 1 && v:virtnum == 0 ? '❯ ' : '  '}",
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
end

return M
