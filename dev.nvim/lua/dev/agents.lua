local api = vim.api
local conn = require("dev.client")
local sessions = require("dev.sessions")

--- A strip right of the conversation window listing the sessions of its context, each with its
--- state and its live subagents under it, two lines each: the current session highlighted, the
--- closed ones dimmed at the end; `<CR>` on a session shows it. Open with the panel unless the
--- user closed it, which holds for the editor session; a share of the editor's width, hidden
--- when the conversation would be left too little.
local M = {}

--- `width`: a share of the editor's columns (under 1), else a number of columns.
M.opts = { width = 0.25 }
--- The bounds of a width given as a share, and the columns the conversation keeps beside the
--- strip, under which the strip hides.
M.MIN_WIDTH, M.MAX_WIDTH, M.MIN_CONVERSATION = 28, 56, 50

--- The width of the strip in the editor as it is now; 0 when it hides.
function M.width()
  local columns, w = vim.o.columns, M.opts.width
  if w < 1 then
    w = math.min(M.MAX_WIDTH, math.max(M.MIN_WIDTH, math.floor(columns * w + 0.5)))
  end
  w = math.floor(w)
  return columns - w - 1 >= M.MIN_CONVERSATION and w or 0
end

--- Whether the strip shows with the panel.
M.open = true

local ns = api.nvim_create_namespace("dev.agents")

--- The strip buffer of each root, and the lines it shows.
---@type table<string, integer>
local bufs = {}
---@type table<integer, string>
local shown = {}
--- The session of each line of each strip buffer, by buffer and 1-based line.
---@type table<integer, table<integer, string>>
local rows = {}

--- When this editor first saw each subagent, by id (`vim.uv.now()`): their start for a daemon
--- whose `dev/roots` does not say it (`since`).
local seen = {}

local retrying = false

function M.highlights()
  local links = {
    DevAgentsDetail = "Comment",
    DevAgentsSession = "Title",
    DevAgentsCurrent = "CursorLine",
    DevAgentsClosed = "Comment",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local function buffer(root)
  local buf = bufs[root]
  if buf and api.nvim_buf_is_valid(buf) then
    return buf
  end
  buf = api.nvim_create_buf(false, true)
  bufs[root] = buf
  shown[buf] = nil
  require("dev.activity").free_name("dev://agents" .. root, buf)
  api.nvim_buf_set_name(buf, "dev://agents" .. root)
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].modifiable = false
  vim.b[buf].dev_panel = true
  vim.keymap.set("n", "q", function()
    M.set(false)
  end, { buf = buf, desc = "dev: close the agents strip" })
  vim.keymap.set("n", "<C-o>", function()
    require("dev.panel").back()
  end, { buf = buf, desc = "dev: back to the editor window" })
  vim.keymap.set("n", "<CR>", function()
    local name = rows[buf] and rows[buf][api.nvim_win_get_cursor(0)[1]]
    if name then
      sessions.go(root, name)
    end
  end, { buf = buf, desc = "dev: show the session under the cursor" })
  return buf
end

local function cut(text, width)
  text = vim.trim((tostring(text):gsub("%s+", " ")))
  if api.nvim_strwidth(text) > width then
    return vim.fn.strcharpart(text, 0, width - 1) .. "…"
  end
  return text
end

local function elapsed(since)
  return since and require("dev.top").duration((vim.uv.now() - since) / 1000) or ""
end

local function tools_text(n)
  return ("%d tool%s"):format(n, n == 1 and "" or "s")
end

--- Two lines for an agent, indented by `indent` columns: `icon name … elapsed`, then `detail`;
--- and their highlights, the name's in `name_group` when given.
local function entry(out, hls, indent, icon, group, name, time, detail, name_group)
  local width = math.max(M.width(), M.MIN_WIDTH)
  local pad0 = (" "):rep(indent)
  local room = width - indent - api.nvim_strwidth(icon) - 1
  local head = cut(name, room - (time ~= "" and #time + 1 or 0))
  local pad = room - api.nvim_strwidth(head) - #time
  local row = #out
  out[row + 1] = ("%s%s %s%s"):format(pad0, icon, head, time ~= "" and (" "):rep(math.max(1, pad)) .. time or "")
  out[row + 2] = pad0 .. "  " .. cut(detail, width - indent - 2)
  hls[#hls + 1] = { row, indent, indent + #icon, group }
  if name_group then
    hls[#hls + 1] = { row, indent + #icon + 1, indent + #icon + 1 + #head, name_group }
  end
  hls[#hls + 1] = { row, #out[row + 1] - #time, #out[row + 1], "DevAgentsDetail" }
  hls[#hls + 1] = { row + 1, 0, #out[row + 2], "DevAgentsDetail" }
end

local STATES = {
  waiting = { "?", "DevPermission", "permission" },
  compacting = { "◇", "DevCompaction", "compacting" },
  working = { "●", "DevRunning", "working" },
  idle = { "○", "DevPending", "idle" },
  closed = { "◌", "DevAgentsClosed", "closed" },
}

--- The live subagents of session `key` (its entry `e`), noting when each was first seen.
local function subagents_of(key, e, live)
  local st = conn.states[key]
  local list = st and (key == sessions.root_of(key) or sessions.is_subscribed(key)) and st.subagents
    or e and conn.val(e.subagents)
    or {}
  for _, a in ipairs(list) do
    live[a.id] = true
    seen[a.id] = seen[a.id] or vim.uv.now()
  end
  return list
end

--- The lines of the strip of `root`, their highlights, and the session of each line.
local function render(root, live)
  local activity = require("dev.activity")
  local list = sessions.list(root)
  local several = #list > 1
  local main_agent = conn.val(list[1].agent)
  local order = {}
  for _, e in ipairs(list) do
    if e.state ~= "closed" then
      order[#order + 1] = e
    end
  end
  for _, e in ipairs(list) do
    if e.state == "closed" then
      order[#order + 1] = e
    end
  end
  local out, hls, at = {}, {}, {}
  local current = sessions.current_name(root)
  for _, e in ipairs(order) do
    local key = sessions.key(root, e.name)
    local st = conn.states[key]
    local state = sessions.state(key)
    local icon, group, word = unpack(STATES[state] or STATES.idle)
    local attention = several
      and e.name ~= current
      and not sessions.at_work(state)
      and vim.iter(sessions.attention(root)):any(function(a)
        return a.name == e.name
      end)
    local held = tonumber(conn.val(e.held)) or 0
    if held > 0 then
      icon, group, word = "◆", "DevMessage", ("%d message%s held"):format(held, held == 1 and "" or "s")
    elseif attention then
      icon, group, word = "✓", "DevDone", "done"
    end
    local working = state == "working" or state == "waiting" or state == "compacting"
    local detail = working and ("%s · %s"):format(word, tools_text(activity.tool_calls(key))) or word
    local agent = conn.val(e.agent)
    if several and agent and main_agent and agent ~= main_agent then
      detail = ("%s · %s"):format(detail, conn.agents[agent] and conn.agents[agent].name or agent)
    end
    local time = ""
    if working then
      local since = tonumber(conn.val(e.since))
      time = st and st.turn_started and elapsed(st.turn_started)
        or since and require("dev.top").duration(math.max(0, os.time() - since))
        or ""
    end
    local first = #out
    local isolated = conn.val(e.isolated)
    local name = isolated and ("%s ⎇ %s"):format(e.name, isolated.branch) or e.name
    entry(out, hls, 0, icon, group, name, time, detail, several and "DevAgentsSession" or nil)
    for _, a in ipairs(state == "closed" and {} or subagents_of(key, e, live)) do
      local tools = math.max(tonumber(conn.val(a.tools)) or 0, activity.tool_calls(key, a.id))
      local task = conn.val(a.task)
      local text = task and ("%s · %s"):format(tools_text(tools), task) or tools_text(tools)
      local since = tonumber(conn.val(a.since))
      local t = since and require("dev.top").duration(math.max(0, os.time() - since)) or elapsed(seen[a.id])
      entry(out, hls, 2, "●", "DevRunning", a.name or "agent", t, text)
    end
    for row = first + 1, #out do
      at[row] = e.name
      if state == "closed" then
        hls[#hls + 1] = { row - 1, 0, #out[row], "DevAgentsClosed" }
      end
    end
    if several and e.name == current then
      for row = first, #out - 1 do
        hls[#hls + 1] = { row, 0, nil, "DevAgentsCurrent" }
      end
    end
  end
  return out, hls, at
end

local function draw(buf, lines, hls, at)
  rows[buf] = at
  -- The highlights change without the text: the current session, a state of the same width.
  local parts = { table.concat(lines, "\n") }
  for _, h in ipairs(hls) do
    parts[#parts + 1] = ("%d,%d,%s,%s"):format(h[1], h[2], h[3] or "", h[4])
  end
  local text = table.concat(parts, ";")
  if shown[buf] == text then
    return
  end
  shown[buf] = text
  vim.bo[buf].modifiable = true
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    if not h[3] then
      api.nvim_buf_set_extmark(buf, ns, h[1], 0, { line_hl_group = h[4] })
    elseif h[3] > h[2] then
      api.nvim_buf_set_extmark(buf, ns, h[1], h[2], { end_col = h[3], hl_group = h[4] })
    end
  end
end

--- Brings the strip of the current tabpage's panel up to date: shown or not, and what it says.
--- Runs with the bar of the input (its changes, and its spinner while an agent works).
function M.refresh()
  local panel = require("dev.panel")
  local root = panel.root()
  if not root then
    return
  end
  local buf
  local width = M.width()
  if M.open and width > 0 then
    buf = buffer(root)
    local live = {}
    local lines, hls, at = render(root, live)
    for id in pairs(seen) do
      if not live[id] then
        seen[id] = nil
      end
    end
    draw(buf, lines, hls, at)
  end
  -- Not while an autocmd forbids changing the layout: once it is done, once.
  if not pcall(panel.strip, buf, width) and not retrying then
    retrying = true
    vim.schedule(function()
      M.refresh()
      retrying = false
    end)
  end
end

--- Whether the strip shows beside the conversation.
function M.shown()
  return M.open and M.width() > 0 and require("dev.panel").is_open()
end

--- Shows the strip with the panel, or not.
function M.set(open)
  M.open = open
  -- The bar counts the sessions that need the user while the strip is closed.
  require("dev.input").refresh()
end

function M.toggle()
  M.set(not M.open)
end

--- The user closed the strip's window: it stays closed.
function M.closed()
  M.set(false)
end

function M.setup(group)
  api.nvim_create_autocmd({ "TabEnter", "VimResized" }, { group = group, callback = M.refresh })
end

return M
