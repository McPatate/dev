local api = vim.api

local M = {}

--- `resolve(root)` gives the command and interval for the session `root` shows (its harness's),
--- nil for no pane; without it, `command` and `interval` hold for every session. A command is a
--- shell line, or commands run without a shell, `{ cmd: string[], env: table? }[]`, whose
--- outputs show one under the other.
---@alias dev.StatusCommand string|{ cmd: string[], env: table<string, string>? }[]
---@type { command: dev.StatusCommand?, interval: number, resolve: (fun(root: string): dev.StatusCommand?, number?)?, context: fun(root: string): table, working: (fun(root: string): boolean)? }
M.opts = { interval = 1 }

local function command_of(root)
  if M.opts.resolve then
    return M.opts.resolve(root)
  end
  return M.opts.command, M.opts.interval
end

--- Whether the session `root` shows gets a status pane.
function M.wanted(root)
  return command_of(root) ~= nil
end

--- The open panes.
---@type table<table, true>
local panes = {}

local ns = api.nvim_create_namespace("dev.statusline")
local BASIC = { "#000000", "#cd3131", "#0dbc79", "#e5e510", "#2472c8", "#bc3fbc", "#11a8cd", "#e5e5e5" }

local function basic(n)
  return vim.g["terminal_color_" .. n] or BASIC[n % 8 + 1]
end

local function group(st)
  if not (st.fg or st.bg or st.bold or st.dim or st.italic) then
    return nil
  end
  local key = table.concat(
    { st.fg or "", st.bg or "", st.bold and "b" or "", st.dim and "d" or "", st.italic and "i" or "" },
    "_"
  )
  local name = "DevStatus_" .. key:gsub("[^%w_]", "")
  api.nvim_set_hl(0, name, { fg = st.fg, bg = st.bg, bold = st.bold, dim = st.dim, italic = st.italic })
  return name
end

local function sgr(st, params)
  local codes = {}
  for c in (params == "" and "0" or params):gmatch("[^;]+") do
    codes[#codes + 1] = tonumber(c) or 0
  end
  local i = 1
  while i <= #codes do
    local c = codes[i]
    if c == 0 then
      st.fg, st.bg, st.bold, st.dim, st.italic = nil, nil, nil, nil, nil
    elseif c == 1 then
      st.bold = true
    elseif c == 2 then
      st.dim = true
    elseif c == 3 then
      st.italic = true
    elseif c == 22 then
      st.bold, st.dim = nil, nil
    elseif c == 23 then
      st.italic = nil
    elseif c >= 30 and c <= 37 then
      st.fg = basic(c - 30)
    elseif c >= 90 and c <= 97 then
      st.fg = basic(c - 82)
    elseif c == 39 then
      st.fg = nil
    elseif c >= 40 and c <= 47 then
      st.bg = basic(c - 40)
    elseif c >= 100 and c <= 107 then
      st.bg = basic(c - 92)
    elseif c == 49 then
      st.bg = nil
    elseif (c == 38 or c == 48) and codes[i + 1] == 2 then
      local hex = ("#%02x%02x%02x"):format(codes[i + 2] or 0, codes[i + 3] or 0, codes[i + 4] or 0)
      if c == 38 then
        st.fg = hex
      else
        st.bg = hex
      end
      i = i + 4
    elseif (c == 38 or c == 48) and codes[i + 1] == 5 then
      i = i + 2
    end
    i = i + 1
  end
end

--- Splits terminal output into plain lines and `{ row, col, end_col, hl_group }` spans.
--- Colours and bold/dim/italic are kept; 256-colour codes and other escapes are dropped.
local function parse(out)
  local clean = out:gsub("\r", ""):gsub("%s+$", ""):gsub("\27%[[%d;?]*[^%d;?m]", "")
  local lines, spans, st = {}, {}, {}
  for raw in vim.gsplit(clean, "\n", { plain = true }) do
    local text, pos, row = "", 1, #lines
    while true do
      local s, e, params = raw:find("\27%[([%d;]*)m", pos)
      local chunk = raw:sub(pos, (s or 0) - 1)
      if chunk ~= "" then
        local g = group(st)
        if g then
          spans[#spans + 1] = { row, #text, #text + #chunk, g }
        end
        text = text .. chunk
      end
      if not s then
        break
      end
      sgr(st, params)
      pos = e + 1
    end
    lines[#lines + 1] = text
  end
  return lines, spans
end

local function render(pane, out)
  if out == pane.last or not api.nvim_buf_is_valid(pane.buf) then
    return
  end
  pane.last = out
  local lines, spans = parse(out)
  api.nvim_buf_clear_namespace(pane.buf, ns, 0, -1)
  api.nvim_buf_set_lines(pane.buf, 0, -1, false, lines)
  for _, s in ipairs(spans) do
    api.nvim_buf_set_extmark(pane.buf, ns, s[1], s[2], { end_col = s[3], hl_group = s[4] })
  end
  if api.nvim_win_is_valid(pane.win) then
    api.nvim_win_set_height(pane.win, math.max(1, #lines))
  end
end

--- The runs of `command`: a shell line, else `{ cmd, env? }[]` run without a shell.
local function runs_of(command)
  return type(command) == "string" and { { cmd = { "sh", "-c", command } } } or command
end

-- Runs with the same output after which an idle agent's pane is taken as settled, and how
-- often it is then looked at, in milliseconds: an animation of the command's goes on to its
-- end, and one that starts with no event of the agent's is seen.
local SETTLED, IDLE = 3, 5000

local refresh

--- Runs the command of `pane` again later: at its interval while its agent works or its output
--- still changes, else every `IDLE`.
local function again(pane)
  if not panes[pane] or pane.timer:is_closing() then
    return
  end
  local lively = pane.working or (pane.same or 0) < SETTLED
  pane.timer:stop()
  pane.timer:start(
    lively and pane.every or math.max(pane.every, IDLE),
    0,
    vim.schedule_wrap(function()
      refresh(pane)
    end)
  )
end

refresh = function(pane)
  local command = command_of(pane.root)
  -- One run at a time: a slow command is not started again until it is done (or timed out).
  if pane.running or not command then
    return
  end
  local runs = runs_of(command)
  pane.running = true
  local input = vim.json.encode(M.opts.context(pane.root))
  local outs, left = {}, #runs
  local function done()
    left = left - 1
    if left > 0 then
      return
    end
    pane.running = false
    local parts = {}
    for i = 1, #runs do
      parts[#parts + 1] = outs[i]
    end
    vim.schedule(function()
      local out = #parts > 0 and table.concat(parts, "\n") or pane.last
      pane.same = out == pane.last and (pane.same or 0) + 1 or 0
      if #parts > 0 then
        render(pane, out)
      end
      again(pane)
    end)
  end
  for i, run in ipairs(runs) do
    local started = pcall(
      vim.system,
      run.cmd,
      { stdin = input, text = true, timeout = 5000, env = run.env },
      function(res)
        if res.code == 0 then
          outs[i] = (res.stdout or ""):gsub("%s+$", "")
        end
        done()
      end
    )
    if not started then
      done()
    end
  end
end

--- What the command of the panes of `root` was last told, but the usage, which changes with
--- every turn and is told at the next run anyway; with the command, run again once it changes.
local told = {}

local function told_key(root)
  local context = M.opts.context(root)
  if context.dev then
    context.dev.usage = nil
  end
  return vim.json.encode({ context, (command_of(root)) })
end

--- Runs the command of the panes of `root` now, then every `opts.interval` seconds while
--- its agent works or the output still changes (see `again`).
function M.update(root)
  local working, every
  for pane in pairs(panes) do
    if pane.root == root then
      if not every then
        told[root] = told_key(root)
        working = M.opts.working and M.opts.working(root)
        every = math.max(1, select(2, command_of(root)) or M.opts.interval or 1) * 1000
      end
      pane.working, pane.every, pane.same = working, every, 0
      pane.timer:stop()
      refresh(pane)
    end
  end
end

--- Runs the command of the panes of `root` again when what it would be told changed: another
--- session shown, its harness, model, effort, mode or state.
function M.check(root)
  for pane in pairs(panes) do
    if pane.root == root then
      if told[root] ~= told_key(root) then
        M.update(root)
      end
      return
    end
  end
end

--- Shows the output of `opts.command` in a pane under window `win`, refreshed when the agent
--- of `root` starts or ends a turn, every `opts.interval` seconds while it works or the output
--- still changes, and every few seconds otherwise. The
--- command gets a JSON object on stdin, shaped like the one Claude Code gives its `statusLine`
--- command. Returns nil without a command, else `{ win, stop }`: the caller owns the pane's
--- window and calls `stop()` when it closes.
function M.open(win, root)
  if not command_of(root) then
    return nil
  end
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  vim.b[buf].dev_panel = true
  local pane_win = api.nvim_open_win(buf, false, { split = "below", win = win, height = 1 })
  for name, value in pairs({
    winfixheight = true,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    statuscolumn = "",
    winbar = "",
    wrap = false,
    cursorline = false,
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = pane_win })
  end
  local pane = { root = root, buf = buf, win = pane_win, timer = assert(vim.uv.new_timer()) }
  panes[pane] = true
  M.update(root)
  return {
    win = pane_win,
    stop = function()
      panes[pane] = nil
      if not pane.timer:is_closing() then
        pane.timer:stop()
        pane.timer:close()
      end
    end,
  }
end

return M
