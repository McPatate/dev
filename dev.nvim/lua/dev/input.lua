local api = vim.api
local history = require("dev.history")
local sessions = require("dev.sessions")

--- The input of each conversation: its buffer, its draft and its bar. Keyed by conversation
--- key (see `dev.sessions`); the functions `dev` sets get that key too.
local M = {}

M.MIN_HEIGHT = 3
M.MAX_HEIGHT = 10

--- Milliseconds after the last keystroke before the draft is written to disk.
M.DRAFT_DELAY = 300

M.SPINNER_INTERVAL = 100

--- Called with `(key, text)` when the input of `key` is sent, after `text` went to the prompt
--- history of its root; set by `dev`.
---@type fun(key: string, text: string)
M.on_send = function() end
--- Sends what waits now; returns how many prompts go. Set by `dev.init`.
M.on_hasten = function()
  return 0
end

--- Display name of the agent `key` sends to; set by `dev`.
---@type fun(key: string): string
M.agent_name = function()
  return "agent"
end

--- The model, effort and permission mode of the agent of `key`, e.g. `opus 5.5 · medium ·
--- plan`, nil when unknown; set by `dev`.
---@type fun(key: string): string?
M.settings = function()
  return nil
end

--- What the agent of `key` is doing while a turn runs, nil when idle; set by `dev`.
---@type fun(key: string): string?
M.status = function()
  return nil
end

--- What the bar says of the agent of `key` while it is idle; set by `dev`.
---@type fun(key: string): string
M.idle = function()
  return ""
end

--- How full the context of the agent of `key` is, e.g. `ctx 41%`, nil when unknown; set by `dev`.
---@type fun(key: string): string?
M.usage = function()
  return nil
end

--- The commands the agent of `key` left running in the background; set by `dev`.
---@type fun(key: string): table[]
M.shells = function()
  return {}
end

--- The live subagents of the agent of `key`: `{ id, name }[]`; set by `dev`.
---@type fun(key: string): table[]
M.subagents = function()
  return {}
end

--- The other roots the daemon has agents on than `root`, as `dev/roots` reports them; set by
--- `dev`.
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

--- Whether the conversation of `key` follows its end, and whether output landed below while
--- it did not; nil while no window shows it; set by `dev`.
---@type fun(key: string): boolean?, boolean?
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

--- Number of sends waiting for the running turn to end, by key.
---@type table<string, integer>
local queues = {}

--- Prompts put back at the top of the input by `restore`, by key, in send order:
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
    DevInputSpinner = "DevRunning",
    DevInputPrompt = "DevPromptMark",
    DevInputReview = "DiagnosticWarn",
    DevInputAttention = "DiagnosticInfo",
    DevInputDone = "DevDone",
    DevInputSession = "Title",
  }
  require("dev.attach").highlights()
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
  local height = bar + math.min(M.MAX_HEIGHT, math.max(M.MIN_HEIGHT, lines))
  -- Setting a height, even the same one, redraws the windows around: only on a change.
  if height ~= api.nvim_win_get_height(win) then
    local conv = require("dev.panel").conv_of(win)
    conv = conv and api.nvim_win_is_valid(conv) and conv
    local conv_height = conv and api.nvim_win_get_height(conv)
    api.nvim_win_set_height(win, height)
    -- The lines go to or come from the conversation window: hand them to the editor window
    -- above it, which gives them to or takes them from the window below it first.
    local above = conv and api.nvim_win_call(conv, function()
      return vim.fn.win_getid(vim.fn.winnr("k"))
    end)
    if above and above ~= conv and above ~= 0 then
      local moved = api.nvim_win_get_height(conv) - conv_height
      if moved ~= 0 then
        api.nvim_win_set_height(above, math.max(1, api.nvim_win_get_height(above) + moved))
      end
    elseif conv then
      api.nvim_win_set_height(conv, conv_height)
    end
  end
  if lines <= M.MAX_HEIGHT then
    api.nvim_win_call(win, function()
      -- `topfill` shows the virtual line above the first line; none is drawn above a closed
      -- fold, and a `topfill` with nothing to fill draws diff filler (`---`) instead.
      vim.fn.winrestview({ topline = 1, topfill = vim.fn.foldclosed(1) == -1 and 1 or 0 })
    end)
  end
end

local function resize_all(buf)
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    M.resize(w)
  end
end

--- The folds of the attachments of each input buffer: `{ tick, key, levels, labels }`, by
--- buffer; `key` sums up their ranges, to tell when they moved.
---@type table<integer, table>
local attachments = {}

local function folds(buf)
  local tick = api.nvim_buf_get_changedtick(buf)
  local f = attachments[buf]
  if f and f.tick == tick then
    return f
  end
  f = { tick = tick, levels = {}, labels = {} }
  local key = {}
  for _, b in ipairs(require("dev.attach").blocks(api.nvim_buf_get_lines(buf, 0, -1, false))) do
    f.levels[b[1]], f.labels[b[1]] = ">1", b[3]
    for l = b[1] + 1, b[2] do
      f.levels[l] = "1"
    end
    key[#key + 1] = b[1] .. "-" .. b[2]
  end
  f.key = table.concat(key, ",")
  attachments[buf] = f
  return f
end

--- 'foldexpr' of an input window: each attachment longer than a few lines is a fold.
function M.foldexpr()
  return folds(api.nvim_get_current_buf()).levels[vim.v.lnum] or "0"
end

--- 'foldtext' of an input window: what the attachment is, e.g. `[review.lua L12-162]`.
function M.foldtext()
  local label = folds(api.nvim_get_current_buf()).labels[vim.v.foldstart]
  return label and { { label, "DevAttachment" } } or vim.fn.foldtext()
end

--- Asks 'foldexpr' about every line of `buf` again once its attachments moved: an edit has
--- it asked about the changed lines only, and a fence typed or deleted moves a fold's start.
local refolded = {}

local function refold(buf)
  local key = folds(buf).key
  if refolded[buf] == key then
    return
  end
  refolded[buf] = key
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    if vim.wo[w].foldmethod == "expr" then
      if vim._foldupdate then
        vim._foldupdate(w, 0, api.nvim_buf_line_count(buf))
      else
        vim.wo[w].foldmethod = "expr"
      end
    end
  end
end

--- Shows who the input goes to and the keys while the input of `key` is empty.
function M.hint(key)
  local buf = bufs[key]
  if not (buf and api.nvim_buf_is_valid(buf)) then
    return
  end
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  if api.nvim_buf_line_count(buf) == 1 and api.nvim_buf_get_lines(buf, 0, 1, false)[1] == "" then
    local settings = M.settings(key)
    local agent = settings and ("%s · %s"):format(M.agent_name(key), settings) or M.agent_name(key)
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

--- Writes the unsent text of `key` to disk now, dropping a pending delayed write.
function M.save_draft(key)
  local timer = timers[key]
  if timer then
    timer:stop()
  end
  local buf = bufs[key]
  if buf and api.nvim_buf_is_loaded(buf) then
    history.save_draft(sessions.draft_id(key), text_of(buf))
  end
end

--- The unsent text of `key`, whose session was deleted, nil when empty; its input buffer and
--- its stored draft go.
function M.take(key)
  local buf = bufs[key]
  local text
  if buf and api.nvim_buf_is_valid(buf) then
    text = text_of(buf)
    bufs[key] = nil
    pcall(api.nvim_buf_delete, buf, { force = true })
  else
    text = history.draft(sessions.draft_id(key)) or ""
  end
  local timer = timers[key]
  timers[key] = nil
  if timer then
    timer:stop()
    timer:close()
  end
  history.save_draft(sessions.draft_id(key), "")
  browsing[key], restored[key], queues[key] = nil, nil, nil
  text = vim.trim(text)
  return text ~= "" and text or nil
end

local function save_draft_soon(key)
  local timer = timers[key]
  if not timer then
    timer = assert(vim.uv.new_timer())
    timers[key] = timer
  end
  timer:start(
    M.DRAFT_DELAY,
    0,
    vim.schedule_wrap(function()
      M.save_draft(key)
    end)
  )
end

local function set_text(key, lines)
  local buf = bufs[key]
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modified = false
  pad(buf)
  refold(buf)
  resize_all(buf)
  M.hint(key)
  M.save_draft(key)
end

function M.is_empty(key)
  return text_of(M.buf(key)) == ""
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

--- Puts `text`, the prompt sent `seq`th, back at the top of the input of `key`, with an empty
--- line between it and what the input holds. Prompts put back one after the other keep their
--- send order, whatever order they come back in.
function M.restore(key, text, seq)
  local buf = M.buf(key)
  local lines = M.is_empty(key) and {} or api.nvim_buf_get_lines(buf, 0, -1, false)
  local top = restored[key] or {}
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
  restored[key] = top
  local out = joined(top)
  if #rest > 0 then
    out[#out + 1] = ""
    vim.list_extend(out, rest)
  end
  set_text(key, out)
end

--- Appends `lines` to the input of `key` after its text and an empty line, followed by an
--- empty line and one for the cursor; returns the number of that last line.
function M.append(key, lines)
  local buf = M.buf(key)
  local text = M.is_empty(key) and {} or api.nvim_buf_get_lines(buf, 0, -1, false)
  while #text > 0 and vim.trim(text[#text]) == "" do
    text[#text] = nil
  end
  if #text > 0 then
    text[#text + 1] = ""
  end
  vim.list_extend(text, lines)
  -- An empty line ends the block: a line right after a quote would still be in it.
  vim.list_extend(text, { "", "" })
  set_text(key, text)
  return #text
end

--- Sends what the input of `key` holds. While the agent works it waits for it to be done,
--- unless `steer`: the agent then gets it at its next step.
local function submit(key, steer)
  if vim.b[bufs[key]].dev_pasting then
    vim.notify("dev: wait for the image to attach before sending")
    return
  end
  local buf = bufs[key]
  local text = text_of(buf)
  if text == "" then
    -- Nothing typed: sent now, it is what waits that is meant.
    if not (steer and M.on_hasten(key) > 0) then
      vim.notify("dev: nothing to send", vim.log.levels.WARN)
    end
    return
  end
  local err = history.add(sessions.root_of(key), text)
  if err then
    vim.notify("dev: prompt not saved to the history: " .. err, vim.log.levels.ERROR)
  end
  browsing[key] = nil
  vim.cmd.stopinsert()
  set_text(key, {})
  M.on_send(key, text, steer)
end

--- Replaces the input with the prompt `step` entries away in the history of its root (-1 =
--- older). Going past the newest one brings back what was being typed; a recalled prompt
--- that was edited counts as being typed.
local function browse(key, step)
  local list = history.list(sessions.root_of(key))
  local lines = api.nvim_buf_get_lines(bufs[key], 0, -1, false)
  local b = browsing[key]
  if b and table.concat(lines, "\n") ~= list[b.index] then
    b = nil
  end
  local index = (b and b.index or #list + 1) + step
  if index < 1 or index > #list + 1 then
    return
  end
  b = b or { draft = lines }
  if index == #list + 1 then
    browsing[key] = nil
    set_text(key, b.draft)
    return
  end
  b.index = index
  browsing[key] = b
  set_text(key, vim.split(list[index], "\n", { plain = true }))
end

--- The input buffer of `key`, created on first use (with the draft left by an earlier
--- editor session, if any) and kept afterwards.
function M.buf(key)
  local buf = bufs[key]
  if buf and api.nvim_buf_is_valid(buf) then
    return buf
  end
  -- Gone with `:bdelete` or `:bwipeout`: back from the draft saved as it went.
  buf = api.nvim_create_buf(false, true)
  bufs[key] = buf
  local name = sessions.bufname("dev://input", key)
  require("dev.activity").free_name(name, buf)
  api.nvim_buf_set_name(buf, name)
  vim.b[buf].dev_panel = true
  vim.bo[buf].buftype = "acwrite"
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].swapfile = false
  -- Markdown for the highlighting; the second part scopes blink.cmp's sources to the `@`
  -- mentions, the only completion in the prompt.
  vim.bo[buf].filetype = "markdown." .. require("dev.mention").FILETYPE
  vim.b[buf].dev_root = sessions.root_of(key)
  vim.b[buf].dev_conv = key
  pad(buf)
  require("dev.mention").attach(buf, sessions.root_of(key))
  local draft = history.draft(sessions.draft_id(key))
  if draft then
    api.nvim_buf_set_lines(buf, 0, -1, false, vim.split(draft, "\n", { plain = true }))
    vim.bo[buf].modified = false
  end
  local function send()
    submit(key)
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
      refold(buf)
      resize_all(buf)
      M.hint(key)
      save_draft_soon(key)
    end,
  })
  api.nvim_create_autocmd({ "InsertLeave", "BufLeave", "BufHidden" }, {
    buf = buf,
    callback = function()
      vim.bo[buf].modified = false
      M.save_draft(key)
    end,
  })
  api.nvim_create_autocmd("BufUnload", {
    buf = buf,
    callback = function()
      attachments[buf], refolded[buf] = nil, nil
      if bufs[key] ~= buf then
        return
      end
      M.save_draft(key)
      bufs[key] = nil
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
      M.hint(key)
    end,
  })
  -- Opening or closing a fold changes the height of the text, which no event tells.
  local function fold_key(keys)
    return function()
      pcall(vim.cmd, "normal! " .. (vim.v.count > 0 and vim.v.count or "") .. keys)
      resize_all(buf)
    end
  end
  for _, z in ipairs({ "za", "zA", "zo", "zO", "zc", "zC", "zv", "zx", "zX", "zm", "zM", "zr", "zR", "zn", "zN", "zi" }) do
    vim.keymap.set("n", z, fold_key(z), { buf = buf, desc = "dev: fold " .. z })
  end
  vim.keymap.set("n", "<Tab>", fold_key("za"), { buf = buf, desc = "dev: open or close the attachment" })
  -- A move into a closed fold opens it.
  api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      local w = api.nvim_get_current_win()
      local height = api.nvim_win_text_height(w, {}).all
      if vim.w[w].dev_text_height ~= height then
        vim.w[w].dev_text_height = height
        M.resize(w)
      end
    end,
  })
  local function paste_image()
    if vim.b[buf].dev_pasting then
      return
    end
    local count = 0
    for _, line in ipairs(api.nvim_buf_get_lines(buf, 0, -1, false)) do
      if line:match("^%[dev%-image:[%w_-]+%]$") then
        count = count + 1
      end
    end
    if count >= 8 then
      vim.notify("dev: at most eight images per prompt", vim.log.levels.WARN)
      return
    end
    vim.b[buf].dev_pasting = true
    local function finish(err, result)
      if bufs[key] ~= buf or not api.nvim_buf_is_loaded(buf) then
        return vim.notify("dev: input closed before image attached", vim.log.levels.WARN)
      end
      vim.b[buf].dev_pasting = nil
      if err or not result or not result.id then
        return vim.notify("dev: " .. (err and err.message or "could not attach image"), vim.log.levels.WARN)
      end
      -- Keep the reference on its own line, above the caption, even while typing.
      local at = 0
      for _, line in ipairs(api.nvim_buf_get_lines(buf, 0, count, false)) do
        if not line:match("^%[dev%-image:[%w_-]+%]$") then
          break
        end
        at = at + 1
      end
      api.nvim_buf_set_lines(buf, at, at, false, { "[dev-image:" .. result.id .. "]" })
      pad(buf)
      vim.bo[buf].modified = false
      M.save_draft(key)
      resize_all(buf)
      M.hint(key)
    end
    require("dev.clipboard").read(function(err, data)
      if err then
        return finish({ message = err })
      end
      local params = sessions.params(key, { data = data })
      require("dev.client").request(params.root, "dev/image/put", params, finish, true)
    end)
  end
  api.nvim_buf_create_user_command(buf, "DevPasteImage", paste_image, {})
  vim.keymap.set({ "n", "i" }, "<C-g>p", paste_image, { buf = buf, desc = "dev: attach clipboard image" })
  vim.keymap.set("n", "s", send, { buf = buf, desc = "dev: send; waits while the agent works" })
  vim.keymap.set("n", "gs", function()
    submit(key, true)
  end, {
    buf = buf,
    desc = "dev: send now, into what the agent is doing; with nothing typed, the prompts that wait",
  })
  -- The prompts that wait alone: what is typed stays in the input, where a key meant for them
  -- would otherwise send it in their place.
  for _, mode in ipairs({ "n", "i" }) do
    vim.keymap.set(mode, "<C-CR>", function()
      if M.on_hasten(key) == 0 then
        vim.notify("dev: no prompt waits; gs sends what is typed now", vim.log.levels.WARN)
      end
    end, { buf = buf, desc = "dev: send the prompts that wait now, into what the agent is doing" })
  end
  for lhs, step in pairs({ ["<Up>"] = -1, ["<Down>"] = 1 }) do
    vim.keymap.set("n", lhs, function()
      browse(key, step)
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
  -- Killed by a signal (the terminal closed), nvim has dropped the buffers' lines already: the
  -- drafts on disk, written as they changed, are the right ones.
  if vim.v.dying > 0 then
    return
  end
  for key in pairs(bufs) do
    M.save_draft(key)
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

--- How many other sessions of the context of `key` have something for the user, while the
--- strip that marks each of them is closed: `  2 sessions need you`; as a bar chunk.
local function attention(key, add)
  if require("dev.agents").shown() then
    return
  end
  local n = #sessions.attention(sessions.root_of(key))
  if n > 0 then
    add("DevInputAttention", ("  %d session%s need%s you"):format(n, n == 1 and "" or "s", n == 1 and "s" or ""))
  end
end

--- Winbar of the input of `key`: a spinner with what the agent is doing while a turn runs, the
--- number of its subagents, of the sends waiting for that turn, what the other sessions of its
--- context have for the user, the review, whether the conversation follows its end, and on the
--- right the agents of the other roots. Also returns whether it shows a spinner, which runs
--- while an agent works anywhere (the strip shows the time of every session).
local function bar(key)
  local left = {}
  local status, usage = M.status(key), M.usage(key)
  if status then
    left[1] = { "DevInputSpinner", (" %s "):format(FRAMES[frame]) }
    -- Too long for the window, the text is cut after the spinner and the session's name.
    left[2] = { false, "%<" }
    left[3] = { "DevInputHint", usage and ("%s · %s"):format(status, usage) or status }
  end
  local queued = queues[key] or 0
  local root = sessions.root_of(key)
  local right, working = {}, sessions.several(root) and sessions.busy(root)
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
  local subagents = #M.subagents(key)
  local review = M.review(root)
  local follow, unseen = M.follow(key)
  if not status then
    local idle = M.idle(key)
    left[1] = { "DevInputHint", " ○ " }
    left[2] = { false, "%<" }
    left[3] = { "DevInputHint", usage and ("%s · %s"):format(idle, usage) or idle }
  end
  local name = sessions.name_of(key)
  if name then
    table.insert(left, 2, { "DevInputSession", name .. " · " })
  end
  local function add(group, text)
    left[#left + 1] = { group, text }
  end
  if subagents > 0 then
    add("DevInputHint", ("  %d agent%s running"):format(subagents, subagents == 1 and "" or "s"))
  end
  local shells = #M.shells(key)
  if shells > 0 then
    add("DevInputHint", ("  %d command%s in background"):format(shells, shells == 1 and "" or "s"))
  end
  if queued > 0 then
    add("DevInputQueue", ("  ⧗ %d"):format(queued))
  end
  attention(key, add)
  local entry = sessions.entry(key)
  local held = tonumber(entry and entry.held ~= vim.NIL and entry.held) or 0
  if held > 0 then
    add(
      "DevInputAttention",
      ("  ◆ %d message%s held: <CR> on it to release or drop"):format(held, held == 1 and "" or "s")
    )
  end
  if review then
    add("DevInputReview", "  " .. review)
  end
  if M.restart_pending then
    add("DevInputQueue", "  ↻ restart pending")
  end
  if follow ~= nil then
    add(follow and "DevFollowOn" or "DevFollowOff", follow and "  -" or "  ↓")
    if unseen then
      add("DevInputHint", " new output")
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
  for key, buf in pairs(bufs) do
    if api.nvim_buf_is_valid(buf) then
      for _, w in ipairs(vim.fn.win_findbuf(buf)) do
        local text, spinning = bar(key)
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

--- Sets the number of sends of `key` that wait for the running turn to end.
function M.set_queue(key, count)
  queues[key] = count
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
    winbar = (bar(vim.b[api.nvim_win_get_buf(win)].dev_conv)),
    -- A fixed width: measured again without line 1 on screen, the column came out a cell
    -- narrower and the text moved.
    statuscolumn = "%#DevInputPrompt#%-2.2{v:lnum == 1 && v:virtnum == 0 ? '❯ ' : '  '}",
    -- Whole lines: a line partly scrolled out shows `<<<` over its start.
    smoothscroll = false,
    -- What is typed is what shows: markdown's conceal (the fence lines hidden whole) would hide
    -- the fold of an attachment that starts on a fence, and the fences the user types.
    conceallevel = 0,
    foldmethod = "expr",
    foldexpr = "v:lua.require'dev.input'.foldexpr()",
    foldtext = "v:lua.require'dev.input'.foldtext()",
    foldenable = true,
    foldlevel = 0,
    fillchars = "fold: ",
    winhighlight = "Folded:Normal",
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  -- The spinner only runs while an input window shows it.
  M.refresh()
end

return M
