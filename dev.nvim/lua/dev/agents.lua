local api = vim.api
local conn = require("dev.client")

--- A strip right of the conversation window listing the agents of its root at work: `main`,
--- then its live subagents, two lines each. It shows while subagents run, unless the user keeps
--- it open or closed.
local M = {}

M.WIDTH = 24

--- `auto` (while subagents run), `open` or `closed`.
M.mode = "auto"

local ns = api.nvim_create_namespace("dev.agents")

--- The strip buffer of each root, and the lines it shows.
---@type table<string, integer>
local bufs = {}
---@type table<integer, string>
local shown = {}

--- When this editor first saw each subagent, by id (`vim.uv.now()`): their start for a daemon
--- whose `dev/roots` does not say it (`since`).
local seen = {}

local retrying = false

function M.highlights()
  api.nvim_set_hl(0, "DevAgentsDetail", { link = "Comment", default = true })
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
    M.set("closed")
  end, { buf = buf, desc = "dev: keep the agents strip closed" })
  vim.keymap.set("n", "<C-o>", function()
    require("dev.panel").back()
  end, { buf = buf, desc = "dev: back to the editor window" })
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

--- Two lines for an agent: `icon name … elapsed`, then `detail`; and their highlights.
local function entry(out, hls, icon, group, name, time, detail)
  local room = M.WIDTH - api.nvim_strwidth(icon) - 1
  local head = cut(name, room - (time ~= "" and #time + 1 or 0))
  local pad = room - api.nvim_strwidth(head) - #time
  local row = #out
  out[row + 1] = ("%s %s%s"):format(icon, head, time ~= "" and (" "):rep(math.max(1, pad)) .. time or "")
  out[row + 2] = "  " .. cut(detail, M.WIDTH - 2)
  hls[#hls + 1] = { row, 0, #icon, group }
  hls[#hls + 1] = { row, #out[row + 1] - #time, #out[row + 1], "DevAgentsDetail" }
  hls[#hls + 1] = { row + 1, 0, #out[row + 2], "DevAgentsDetail" }
end

--- The lines of the strip of `root` and their highlights.
local function render(root, subagents)
  local st = conn.states[root] or {}
  local activity = require("dev.activity")
  local working = st.session and st.session.state == "working"
  local permission = require("dev.permission").pending(root) > 0
  local icon, group, state
  if permission then
    icon, group, state = "?", "DevPermission", "permission"
  elseif st.compacting then
    icon, group, state = "◇", "DevCompaction", "compacting"
  elseif working then
    icon, group, state = "●", "DevRunning", "working"
  else
    icon, group, state = "○", "DevPending", "idle"
  end
  local out, hls = {}, {}
  local busy = working or permission or st.compacting
  local detail = busy and ("%s · %s"):format(state, tools_text(activity.tool_calls(root))) or state
  entry(out, hls, icon, group, "main", working and elapsed(st.turn_started) or "", detail)
  for _, a in ipairs(subagents) do
    local tools = math.max(tonumber(conn.val(a.tools)) or 0, activity.tool_calls(root, a.id))
    local task = conn.val(a.task)
    local text = task and ("%s · %s"):format(tools_text(tools), task) or tools_text(tools)
    local since = tonumber(conn.val(a.since))
    local time = since and require("dev.top").duration(math.max(0, os.time() - since)) or elapsed(seen[a.id])
    entry(out, hls, "●", "DevRunning", a.name or "agent", time, text)
  end
  return out, hls
end

local function draw(buf, lines, hls)
  local text = table.concat(lines, "\n")
  if shown[buf] == text then
    return
  end
  shown[buf] = text
  vim.bo[buf].modifiable = true
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].modifiable = false
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    if h[3] > h[2] then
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
  local st = conn.states[root]
  local subagents = st and st.subagents or {}
  local live = {}
  for _, a in ipairs(subagents) do
    live[a.id] = true
    seen[a.id] = seen[a.id] or vim.uv.now()
  end
  for id in pairs(seen) do
    if not live[id] then
      seen[id] = nil
    end
  end
  local buf
  if M.mode == "open" or (M.mode == "auto" and #subagents > 0) then
    buf = buffer(root)
    draw(buf, render(root, subagents))
  end
  -- Not while an autocmd forbids changing the layout: once it is done, once.
  if not pcall(panel.strip, buf, M.WIDTH) and not retrying then
    retrying = true
    vim.schedule(function()
      M.refresh()
      retrying = false
    end)
  end
end

local NOTES = {
  auto = "shows while subagents run",
  open = "kept open (:DevAgents auto to show it only while subagents run)",
  closed = "kept closed (:DevAgents auto to show it while subagents run)",
}

--- Sets the mode of the strip: `auto`, `open` or `closed`.
function M.set(mode)
  if not NOTES[mode] then
    return vim.notify(("dev: no agents strip mode %s: auto, open or closed"):format(tostring(mode)))
  end
  M.mode = mode
  M.refresh()
  vim.notify("dev: the agents strip " .. NOTES[mode])
end

--- Keeps the strip closed when it shows, else open.
function M.toggle()
  local root = require("dev.panel").root()
  local buf = root and bufs[root]
  local tab = api.nvim_get_current_tabpage()
  local open = buf
    and vim.iter(vim.fn.win_findbuf(buf)):any(function(w)
      return api.nvim_win_get_tabpage(w) == tab
    end)
  M.set(open and "closed" or "open")
end

--- The user closed the strip's window: it stays closed.
function M.closed()
  M.set("closed")
end

function M.setup(group)
  api.nvim_create_autocmd("TabEnter", { group = group, callback = M.refresh })
end

return M
