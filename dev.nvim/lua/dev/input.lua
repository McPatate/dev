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

--- The model, effort and permission mode of the agent of `root`, e.g. `opus 5.5 · medium ·
--- plan`, nil when unknown; set by `dev`.
---@type fun(root: string): string?
M.settings = function()
  return nil
end

--- What the agent of `root` is doing while a turn runs, nil when idle; set by `dev`.
---@type fun(root: string): string?
M.status = function()
  return nil
end

--- What the bar says of the agent of `root` while it is idle; set by `dev`.
---@type fun(root: string): string
M.idle = function()
  return ""
end

--- How full the context of the agent of `root` is, e.g. `ctx 41%`, nil when unknown; set by `dev`.
---@type fun(root: string): string?
M.usage = function()
  return nil
end

--- The live subagents of the agent of `root`: `{ id, name }[]`; set by `dev`.
---@type fun(root: string): table[]
M.subagents = function()
  return {}
end

--- The other roots the daemon has agents on, as `dev/roots` reports them; set by `dev`.
---@type fun(root: string): table[]
M.others = function()
  return {}
end

--- What the review of `root` is at, e.g. `16 changes to review`, nil when nothing waits; set
--- by `dev`.
---@type fun(root: string): string?
M.review = function()
  return nil
end

--- Whether the conversation of `root` follows its end, and whether output landed below while
--- it did not; nil while no window shows it; set by `dev`.
---@type fun(root: string): boolean?, boolean?
M.follow = function()
  return nil
end

--- Whether a restart of the daemon waits for the agents to be idle; set by `dev`.
M.restart_pending = false

--- Called each time the bars are brought up to date (on a change, and with the spinner while an
--- agent works), for what shows the same state; set by `dev`.
M.on_bars = function() end

---@type table<string, integer>
local bufs = {}

local FRAMES = { "⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏" }
local frame = 1
---@type uv.uv_timer_t?
local spinner

local ns = api.nvim_create_namespace("dev.input")

--- Number of sends waiting for the running turn to end, by root.
---@type table<string, integer>
local queues = {}

--- Prompts put back at the top of the input by `restore`, by root, in send order:
--- `{ seq, lines }[]`; forgotten once the input no longer starts with them.
---@type table<string, table[]>
local restored = {}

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
    DevInputReview = "DiagnosticWarn",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local pad_ns = api.nvim_create_namespace("dev.input.pad")

--- Keeps an empty line above the first line of input buffer `buf`, under the bar. The mark stays
--- at the very start whatever is typed or replaced: one that follows the text ends up under a
--- later line, and the window scrolled onto the line that left draws diff filler there.
local function pad(buf)
  api.nvim_buf_set_extmark(buf, pad_ns, 0, 0, {
    id = 1,
    virt_lines = { { { "", "" } } },
    virt_lines_above = true,
    right_gravity = false,
  })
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
  local height = bar + math.min(M.MAX_HEIGHT, math.max(M.MIN_HEIGHT, lines))
  -- Setting a height, even the same one, redraws the windows around: only on a change.
  if height ~= api.nvim_win_get_height(win) then
    api.nvim_win_set_height(win, height)
    if conv_height then
      api.nvim_win_set_height(conv, conv_height)
    end
  end
  if lines <= M.MAX_HEIGHT then
    api.nvim_win_call(win, function()
      -- `topfill` shows the virtual line above the first line.
      vim.fn.winrestview({ topline = 1, topfill = 1 })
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
    local settings = M.settings(root)
    local agent = settings and ("%s · %s"):format(M.agent_name(root), settings) or M.agent_name(root)
    local text = ("ask %s · s send · ↑ history · q close"):format(agent)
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

--- `entries` (`{ seq, lines }[]`) as one text, with an empty line between them.
local function joined(entries)
  local lines = {}
  for i, e in ipairs(entries) do
    if i > 1 then
      lines[#lines + 1] = ""
    end
    vim.list_extend(lines, e.lines)
  end
  return lines
end

--- Puts `text`, the prompt sent `seq`th, back at the top of the input of `root`, with an empty
--- line between it and what the input holds. Prompts put back one after the other keep their
--- send order, whatever order they come back in.
function M.restore(root, text, seq)
  local buf = M.buf(root)
  local lines = M.is_empty(root) and {} or api.nvim_buf_get_lines(buf, 0, -1, false)
  local top = restored[root] or {}
  local prefix = joined(top)
  local n = #prefix
  if n == 0 or not vim.deep_equal(prefix, vim.list_slice(lines, 1, n)) or (lines[n + 1] or "") ~= "" then
    top, n = {}, -1
  end
  local rest = vim.list_slice(lines, n + 2)
  local i = #top + 1
  while i > 1 and top[i - 1].seq > seq do
    i = i - 1
  end
  table.insert(top, i, { seq = seq, lines = vim.split(text, "\n", { plain = true }) })
  restored[root] = top
  local out = joined(top)
  if #rest > 0 then
    out[#out + 1] = ""
    vim.list_extend(out, rest)
  end
  set_text(root, out)
end

--- Appends `lines` to the input of `root` after its text and an empty line, followed by an
--- empty line and one for the cursor; returns the number of that last line.
function M.append(root, lines)
  local buf = M.buf(root)
  local text = M.is_empty(root) and {} or api.nvim_buf_get_lines(buf, 0, -1, false)
  while #text > 0 and vim.trim(text[#text]) == "" do
    text[#text] = nil
  end
  if #text > 0 then
    text[#text + 1] = ""
  end
  vim.list_extend(text, lines)
  -- An empty line ends the block: a line right after a quote would still be in it.
  vim.list_extend(text, { "", "" })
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
  -- Gone with `:bdelete` or `:bwipeout`: back from the draft saved as it went.
  buf = api.nvim_create_buf(false, true)
  bufs[root] = buf
  require("dev.activity").free_name("dev://input" .. root, buf)
  api.nvim_buf_set_name(buf, "dev://input" .. root)
  vim.b[buf].dev_panel = true
  vim.bo[buf].buftype = "acwrite"
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].swapfile = false
  -- Markdown for the highlighting; the second part scopes blink.cmp's sources to the `@`
  -- mentions, the only completion in the prompt.
  vim.bo[buf].filetype = "markdown." .. require("dev.mention").FILETYPE
  vim.b[buf].dev_root = root
  pad(buf)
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
    callback = function(ev)
      -- A draft must not make `:qa` fail with "No write since last change". Not on every
      -- keystroke of insert mode: a change of 'modified' redraws the status lines, and every
      -- window that has one, the conversation's included.
      if ev.event == "TextChanged" then
        vim.bo[buf].modified = false
      end
      resize_all(buf)
      M.hint(root)
      save_draft_soon(root)
    end,
  })
  api.nvim_create_autocmd({ "InsertLeave", "BufLeave", "BufHidden" }, {
    buf = buf,
    callback = function()
      vim.bo[buf].modified = false
      M.save_draft(root)
    end,
  })
  api.nvim_create_autocmd("BufUnload", {
    buf = buf,
    callback = function()
      if bufs[root] ~= buf then
        return
      end
      M.save_draft(root)
      bufs[root] = nil
      vim.schedule(function()
        if api.nvim_buf_is_valid(buf) and vim.v.exiting == vim.NIL then
          pcall(api.nvim_buf_delete, buf, { force = true })
        end
      end)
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
  -- Its window has a jump list of its own, that leads nowhere else.
  vim.keymap.set("n", "<C-o>", function()
    require("dev.panel").back()
  end, { buf = buf, desc = "dev: back to the editor window" })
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

--- `chunks` (`{ group, text }[]`, `{ false, item }` for a statusline item) as statusline text.
local function render(chunks)
  local out = {}
  for i, c in ipairs(chunks) do
    out[i] = c[1] and ("%%#%s#%s"):format(c[1], escape(c[2])) or c[2]
  end
  return table.concat(out)
end

--- Winbar of the input of `root`: a spinner with what the agent is doing while a turn runs, the
--- number of its subagents, of the sends waiting for that turn, the review, whether the
--- conversation follows its end, and on the right the agents of the other roots. Empty while no
--- agent works anywhere and nothing waits or is unseen. Also returns whether it shows a spinner.
local function bar(root)
  local left = {}
  local status, usage = M.status(root), M.usage(root)
  if status then
    left[1] = { "DevInputSpinner", (" %s "):format(FRAMES[frame]) }
    -- Too long for the window, the text is cut after the spinner.
    left[2] = { false, "%<" }
    left[3] = { "DevInputHint", usage and ("%s · %s"):format(status, usage) or status }
  end
  local queued = queues[root] or 0
  local right, working = {}, false
  for _, r in ipairs(M.others(root)) do
    local busy = r.state == "working" or r.compacting == true
    working = working or busy
    local name = vim.fs.basename(r.root)
    if (r.queued or 0) > 0 then
      name = ("%s ⧗%d"):format(name, r.queued)
    end
    right[#right + 1] = { "DevInputHint", #right > 0 and "  " or "" }
    if busy then
      right[#right + 1] = { "DevInputSpinner", FRAMES[frame] .. " " }
      right[#right + 1] = { "DevInputHint", name }
    else
      right[#right + 1] = { "DevInputHint", "○ " .. name }
    end
  end
  local subagents = #M.subagents(root)
  local review = M.review(root)
  local follow, unseen = M.follow(root)
  if not status then
    local idle = M.idle(root)
    left[1] = { "DevInputHint", " ○ " }
    left[2] = { false, "%<" }
    left[3] = { "DevInputHint", usage and ("%s · %s"):format(idle, usage) or idle }
  end
  local function add(group, text)
    left[#left + 1] = { group, text }
  end
  if subagents > 0 then
    add("DevInputHint", ("  %d agent%s running"):format(subagents, subagents == 1 and "" or "s"))
  end
  if queued > 0 then
    add("DevInputQueue", ("  ⧗ %d"):format(queued))
  end
  if review then
    add("DevInputReview", "  " .. review)
  end
  if M.restart_pending then
    add("DevInputQueue", "  ↻ restart pending")
  end
  if follow ~= nil then
    add(follow and "DevFollowOn" or "DevFollowOff", "  •")
    if unseen then
      add("DevInputHint", " ↓ new output")
    end
  end
  local text = render(left)
  local others = render(right)
  if #right > 0 then
    text = ("%s%%=%s "):format(text, others)
  end
  return text, status ~= nil or working
end

--- Updates the winbar of every input window; returns whether one of them shows a spinner.
local function update_bars()
  local running = false
  for root, buf in pairs(bufs) do
    if api.nvim_buf_is_valid(buf) then
      for _, w in ipairs(vim.fn.win_findbuf(buf)) do
        local text, spinning = bar(root)
        running = running or spinning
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
  M.on_bars()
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

--- Sets the number of sends of `root` that wait for the running turn to end.
function M.set_queue(root, count)
  queues[root] = count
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
    -- The editor's `list` would mark the space just typed at the end of the prompt.
    list = false,
    winbar = (bar(vim.b[api.nvim_win_get_buf(win)].dev_root)),
    -- A fixed width: measured again without line 1 on screen, the column came out a cell
    -- narrower and the text moved.
    statuscolumn = "%#DevInputPrompt#%-2.2{v:lnum == 1 && v:virtnum == 0 ? '❯ ' : '  '}",
    -- Whole lines: a line partly scrolled out shows `<<<` over its start.
    smoothscroll = false,
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  -- The spinner only runs while an input window shows it.
  M.refresh()
end

return M
