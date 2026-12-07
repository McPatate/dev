local api = vim.api
local history = require("dev.history")

local M = {}

M.MIN_HEIGHT = 3
M.MAX_HEIGHT = 10

--- Milliseconds after the last keystroke before the draft is written to disk.
M.DRAFT_DELAY = 300

M.SPINNER_INTERVAL = 100

--- Called with `(root, text)` when the input of `root` is sent, after `text` went to the
--- prompt history; set by `dev`.
---@type fun(root: string, text: string)
M.on_send = function() end

--- Display name of the agent `root` sends to; set by `dev`.
---@type fun(root: string): string
M.agent_name = function()
  return "agent"
end

--- What the agent of `root` is doing while a turn runs, nil when idle; set by `dev`.
---@type fun(root: string): string?
M.status = function()
  return nil
end

--- The other roots the daemon has agents on, as `dev/roots` reports them; set by `dev`.
---@type fun(root: string): table[]
M.others = function()
  return {}
end

---@type table<string, integer>
local bufs = {}

local FRAMES = { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏" }
local frame = 1
---@type uv.uv_timer_t?
local spinner

local ns = api.nvim_create_namespace("dev.input")

--- Sends waiting for the running turn to end, by root: `{ id, note? }[]` in queue order.
---@type table<string, table[]>
local queues = {}

--- Position in the prompt history while browsing it, and the text that was being typed.
---@type table<string, { index: integer, draft: string[] }>
local browsing = {}

---@type table<string, uv.uv_timer_t>
local timers = {}

function M.highlights()
  local links = {
    DevInputHint = "Comment",
    DevInputQueue = "DiagnosticInfo",
    DevInputSpinner = "DiagnosticWarn",
    DevInputPrompt = "DevPromptMark",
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
    local text = ("ask %s · s send · ↑ history · q close"):format(M.agent_name(root))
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

--- Appends `lines` to the input of `root` on a new line after its text, followed by an empty
--- line; returns the number of that empty line.
function M.append(root, lines)
  local buf = M.buf(root)
  local text = M.is_empty(root) and {} or api.nvim_buf_get_lines(buf, 0, -1, false)
  while #text > 0 and vim.trim(text[#text]) == "" do
    text[#text] = nil
  end
  vim.list_extend(text, lines)
  text[#text + 1] = ""
  set_text(root, text)
  return #text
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
--- older). Going past the newest one brings back what was being typed; a recalled prompt
--- that was edited counts as being typed.
local function browse(root, step)
  local list = history.list(root)
  local lines = api.nvim_buf_get_lines(bufs[root], 0, -1, false)
  local b = browsing[root]
  if b and table.concat(lines, "\n") ~= list[b.index] then
    b = nil
  end
  local index = (b and b.index or #list + 1) + step
  if index < 1 or index > #list + 1 then
    return
  end
  b = b or { draft = lines }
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
  -- Markdown for the highlighting; the second part scopes blink.cmp's sources to the `@`
  -- mentions, the only completion in the prompt.
  vim.bo[buf].filetype = "markdown." .. require("dev.mention").FILETYPE
  vim.b[buf].dev_root = root
  require("dev.mention").attach(buf, root)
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
  for lhs, step in pairs({ ["<Up>"] = -1, ["<Down>"] = 1 }) do
    vim.keymap.set("n", lhs, function()
      browse(root, step)
    end, { buf = buf, desc = "dev: prompt history" })
  end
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

local function escape(text)
  return (text:gsub("%%", "%%%%"))
end

--- Winbar of an input window: a spinner with what the agent is doing while a turn runs, the
--- sends waiting for that turn, and on the right the agents of the other roots. Empty while
--- no agent works anywhere and nothing is queued. Also returns whether it shows a spinner.
local function bar(root)
  local parts = {}
  local status = M.status(root)
  if status then
    parts[#parts + 1] = ("%%#DevInputSpinner# %s %%#DevInputHint#%s"):format(FRAMES[frame], escape(status))
  end
  local queue = queues[root] or {}
  local last = queue[#queue]
  if last then
    local note = last.note and vim.split(vim.trim(last.note), "\n", { plain = true })[1] or "sketch"
    parts[#parts + 1] = ("%%#DevInputQueue# ⧗ %d queued%%#DevInputHint# · %s"):format(#queue, escape(note))
  end
  local others, working = {}, false
  for _, r in ipairs(M.others(root)) do
    local busy = r.state == "working"
    working = working or busy
    local name = escape(vim.fs.basename(r.root))
    if (r.queued or 0) > 0 then
      name = ("%s ⧗%d"):format(name, r.queued)
    end
    others[#others + 1] = busy and ("%%#DevInputSpinner#%s %%#DevInputHint#%s"):format(FRAMES[frame], name)
      or ("%%#DevInputHint#○ %s"):format(name)
  end
  local text = table.concat(parts, " ")
  if #others > 0 and (text ~= "" or working) then
    text = ("%s%%=%s "):format(text, table.concat(others, "  "))
  end
  return text, status ~= nil or working
end

--- Updates the winbar of every input window; returns whether one of them shows a spinner.
local function update_bars()
  local running = false
  for root, buf in pairs(bufs) do
    if api.nvim_buf_is_valid(buf) then
      local text, spinning = bar(root)
      running = running or spinning
      for _, w in ipairs(vim.fn.win_findbuf(buf)) do
        local old = vim.wo[w].winbar
        if old ~= text then
          api.nvim_set_option_value("winbar", text, { scope = "local", win = w })
          if (old == "") ~= (text == "") then
            M.resize(w)
          end
        end
      end
    end
  end
  return running
end

--- Brings the winbars up to date with the agents' state and animates them while a turn runs.
function M.refresh()
  if update_bars() and not spinner then
    spinner = assert(vim.uv.new_timer())
    spinner:start(
      M.SPINNER_INTERVAL,
      M.SPINNER_INTERVAL,
      vim.schedule_wrap(function()
        frame = frame % #FRAMES + 1
        if spinner and not update_bars() then
          spinner:stop()
          spinner:close()
          spinner = nil
        end
      end)
    )
  end
end

--- Sets the sends of `root` that wait for the running turn to end, in queue order.
function M.set_queue(root, queue)
  queues[root] = queue
  M.refresh()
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
    winbar = (bar(vim.b[api.nvim_win_get_buf(win)].dev_root)),
    statuscolumn = "%#DevInputPrompt#%{v:lnum == 1 && v:virtnum == 0 ? '❯ ' : '  '}",
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
end

return M
