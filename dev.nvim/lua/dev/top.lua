local api = vim.api
local conn = require("dev.client")

local M = {}

--- Milliseconds between the starts of two `dev/top` requests: each one costs the daemon a `ps`.
M.INTERVAL = 1000

local DOING_WIDTH = 60
local NAME_WIDTH = 30

local HEADER = { "ROOT", "NAME", "AGENT", "MODEL", "STATE", "TIME", "TOOLS", "CTX", "COST", "CPU", "MEM", "DOING" }
local STATE, DOING = 5, 12

local ns = api.nvim_create_namespace("dev.top")

--- The open view: `{ buf, win, root, timer, group, asking?, paused? }`.
local view

function M.highlights()
  local links = {
    DevTopHeader = "Title",
    DevTopCurrent = "CursorLine",
    DevTopWorking = "DiagnosticWarn",
    DevTopIdle = "Comment",
    DevTopPermission = "DiagnosticInfo",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local function field(x)
  x = conn.val(x)
  return x == nil and "-" or tostring(x)
end

--- `seconds` as `42s`, `3m12s` or `1h05m30s`.
function M.duration(seconds)
  local s = math.max(0, math.floor(seconds))
  local h, m = math.floor(s / 3600), math.floor(s / 60) % 60
  if h > 0 then
    return ("%dh%02dm%02ds"):format(h, m, s % 60)
  end
  return m > 0 and ("%dm%02ds"):format(m, s % 60) or ("%ds"):format(s)
end

--- The time since `since` (unix seconds).
local function elapsed(since, now)
  since = tonumber(conn.val(since))
  return since and M.duration(now - since) or "-"
end

local function bytes(n)
  n = tonumber(conn.val(n))
  if not n then
    return "-"
  end
  local unit = "B"
  for _, larger in ipairs({ "K", "M", "G" }) do
    if n < 1024 then
      break
    end
    n, unit = n / 1024, larger
  end
  return (n < 10 and unit ~= "B") and ("%.1f%s"):format(n, unit) or ("%.0f%s"):format(n, unit)
end

local function money(amount, currency)
  return currency == "USD" and ("$%.2f"):format(amount) or ("%.2f %s"):format(amount, field(currency))
end

--- `text` on one line, cut to `width` (DOING_WIDTH) characters.
local function doing(text, width)
  width = width or DOING_WIDTH
  local line = vim.trim((tostring(conn.val(text) or "")):gsub("%s+", " "))
  if vim.fn.strchars(line) > width then
    line = vim.fn.strcharpart(line, 0, width - 1) .. "…"
  end
  return line
end

--- The table rows of the `dev/top` `roots`: `{ cells, root?, current?, group? }[]`, a root's
--- sessions under it when it has several (each named, its subagents indented under it), else
--- its subagents. A subagent's task shows while it does nothing else. The commands a session
--- left running in the background follow its subagents.
local function rows(roots, current)
  local now = os.time()
  local out = { { cells = HEADER, header = true } }
  local function agent_row(r, root, name)
    local id = conn.val(r.agent)
    local agent = id and conn.agents[id] and conn.agents[id].name or id
    local state = field(r.state)
    if (tonumber(conn.val(r.queued)) or 0) > 0 then
      state = ("%s +%d"):format(state, r.queued)
    end
    local usage = conn.val(r.usage)
    local used, size = usage and tonumber(conn.val(usage.used)), usage and tonumber(conn.val(usage.size))
    local cost = conn.val(r.cost)
    local amount = cost and tonumber(conn.val(cost.amount))
    local cpu = tonumber(conn.val(r.cpu))
    local permission = conn.val(r.permission) == true or r.state == "waiting"
    local compacting = conn.val(r.compacting) == true
    out[#out + 1] = {
      cells = {
        root and vim.fn.fnamemodify(root, ":~") or "",
        name,
        agent or "-",
        field(r.model),
        state,
        elapsed(r.since, now),
        field(r.tools),
        (used and size and size > 0) and ("%d%%"):format(math.floor(used * 100 / size)) or "-",
        amount and money(amount, cost.currency) or "-",
        cpu and ("%.1f%%"):format(cpu) or "-",
        bytes(r.rss),
        permission and "waiting for permission" or compacting and "compacting…" or doing(r.activity),
      },
      current = root ~= nil and root == current,
      working = r.state == "working" or r.state == "waiting" or compacting,
      permission = permission,
      closed = r.state == "closed",
    }
  end
  local function subagent_rows(r, indent)
    for _, a in ipairs(conn.val(r.subagents) or {}) do
      local cells = {
        "",
        indent .. doing(a.name, NAME_WIDTH - #indent),
        "",
        "",
        "",
        elapsed(a.since, now),
        field(a.tools),
        "",
        "",
        "",
        "",
        doing(conn.val(a.activity) or a.task),
      }
      if conn.val(a.background) == true then
        cells[STATE] = "background"
      end
      out[#out + 1] = { cells = cells }
    end
    for _, s in ipairs(conn.val(r.shells) or {}) do
      local name = indent .. "shell"
      out[#out + 1] = {
        cells = { "", name, "", "", "background", elapsed(s.since, now), "", "", "", "", "", doing(s.command) },
      }
    end
  end
  for _, r in ipairs(roots) do
    local list = conn.val(r.sessions)
    if list and #list > 0 then
      for i, s in ipairs(list) do
        agent_row(s, i == 1 and r.root or nil, s.name)
        out[#out].current = r.root == current and s.name == require("dev.sessions").current_name(r.root)
        subagent_rows(s, "  ")
      end
    else
      agent_row(r, r.root, "main")
      subagent_rows(r, "")
    end
  end
  return out
end

--- The lines of `list` in aligned columns, and the highlights `{ row, col, end_col?, group }`.
local function layout(list)
  local widths = {}
  for _, row in ipairs(list) do
    for i, cell in ipairs(row.cells) do
      widths[i] = math.max(widths[i] or 0, api.nvim_strwidth(cell))
    end
  end
  local lines, hls = {}, {}
  for n, row in ipairs(list) do
    local parts, col = {}, 0
    for i, cell in ipairs(row.cells) do
      local text = i < #row.cells and cell .. (" "):rep(widths[i] - api.nvim_strwidth(cell) + 2) or cell
      local group = i == STATE and not row.header and cell ~= "" and (row.working and "DevTopWorking" or "DevTopIdle")
        or i == DOING and row.permission and "DevTopPermission"
        or row.closed and i == 2 and "DevTopIdle"
      if group then
        hls[#hls + 1] = { n - 1, col, col + #cell, group }
      end
      parts[i] = text
      col = col + #text
    end
    lines[n] = (table.concat(parts):gsub("%s+$", ""))
    if row.header then
      hls[#hls + 1] = { n - 1, 0, nil, "DevTopHeader" }
    elseif row.current then
      hls[#hls + 1] = { n - 1, 0, nil, "DevTopCurrent" }
    end
  end
  return lines, hls
end

--- Writes `lines` over the buffer's, changing only the lines that differ; the cursor keeps its row.
local function put(v, lines, hls)
  local buf = v.buf
  local old = api.nvim_buf_get_lines(buf, 0, -1, false)
  local cursor = api.nvim_win_get_cursor(v.win)
  vim.bo[buf].modifiable = true
  for i = 1, math.min(#old, #lines) do
    if old[i] ~= lines[i] then
      api.nvim_buf_set_lines(buf, i - 1, i, false, { lines[i] })
    end
  end
  if #old > #lines then
    api.nvim_buf_set_lines(buf, #lines, -1, false, {})
  elseif #lines > #old then
    api.nvim_buf_set_lines(buf, #old, -1, false, vim.list_slice(lines, #old + 1))
  end
  vim.bo[buf].modifiable = false
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    if h[3] then
      api.nvim_buf_set_extmark(buf, ns, h[1], h[2], { end_col = h[3], hl_group = h[4] })
    else
      api.nvim_buf_set_extmark(buf, ns, h[1], 0, { line_hl_group = h[4] })
    end
  end
  local width = 40
  for _, l in ipairs(lines) do
    width = math.max(width, api.nvim_strwidth(l))
  end
  local config = api.nvim_win_get_config(v.win)
  width = math.min(width, vim.o.columns - 4)
  local height = math.max(1, math.min(#lines, math.floor(vim.o.lines / 2)))
  if config.width ~= width or config.height ~= height then
    api.nvim_win_set_config(v.win, { width = width, height = height })
  end
  pcall(api.nvim_win_set_cursor, v.win, { math.min(cursor[1], #lines), cursor[2] })
end

local function visible(v)
  return api.nvim_win_is_valid(v.win)
    and api.nvim_win_get_buf(v.win) == v.buf
    and api.nvim_win_get_tabpage(v.win) == api.nvim_get_current_tabpage()
end

--- The root to ask through: the view's when its client runs, else any running client's.
local function via(v)
  if conn.get(v.root) then
    return v.root
  end
  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    if not c:is_stopped() and c.root_dir then
      return c.root_dir
    end
  end
  return v.root
end

--- `today $12.34`, `of $50.00` after it with a daily budget: the day's spend of all sessions.
local function spent(today)
  local amount = today and tonumber(conn.val(today.amount))
  if not amount then
    return nil
  end
  local budget = tonumber(conn.val(today.budget))
  local text = ("today %s"):format(money(amount, today.currency))
  return budget and ("%s of %s"):format(text, money(budget, today.currency)) or text
end

local poll

--- Asks `dev/top` and shows the answer, then asks again INTERVAL after this request started;
--- stops asking while the view is not on screen.
function poll(v)
  if view ~= v or v.asking then
    return
  end
  if not visible(v) then
    v.paused = true
    return
  end
  v.paused = false
  v.asking = vim.uv.now()
  conn.request(via(v), "dev/top", {}, function(err, result)
    local started = v.asking
    v.asking = nil
    if view ~= v or not api.nvim_win_is_valid(v.win) then
      return
    end
    local title = " dev top "
    if err then
      title = (" dev top · %s "):format(err.message or "no answer")
    else
      put(v, layout(rows(conn.val(result.roots) or {}, v.root)))
      local today = spent(conn.val(result.today))
      title = today and (" dev top · %s "):format(today) or title
    end
    if api.nvim_win_get_config(v.win).title then
      pcall(api.nvim_win_set_config, v.win, { title = title })
    end
    v.timer:start(
      math.max(0, M.INTERVAL - (vim.uv.now() - started)),
      0,
      vim.schedule_wrap(function()
        poll(v)
      end)
    )
  end, true)
end

local function stop(v)
  if view == v then
    view = nil
  end
  v.timer:stop()
  if not v.timer:is_closing() then
    v.timer:close()
  end
  pcall(api.nvim_del_augroup_by_id, v.group)
end

function M.close()
  local v = view
  if not v then
    return
  end
  stop(v)
  if api.nvim_win_is_valid(v.win) then
    pcall(api.nvim_win_close, v.win, true)
  end
end

--- Whether the view is open in the current tabpage.
function M.is_open()
  return view ~= nil and visible(view)
end

--- Opens a float listing what every agent of the daemon is doing, refreshed once a second while
--- it is on screen; `q` closes it.
function M.open()
  if view then
    if visible(view) then
      api.nvim_set_current_win(view.win)
      return
    end
    M.close()
  end
  local root = conn.root()
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].modifiable = false
  vim.b[buf].dev_panel = true
  api.nvim_buf_set_name(buf, "dev://top")
  local width = math.min(100, vim.o.columns - 4)
  local win = api.nvim_open_win(buf, true, {
    relative = "editor",
    row = 1,
    col = math.floor((vim.o.columns - width) / 2),
    width = width,
    height = 1,
    border = vim.o.winborder == "" and "rounded" or nil,
    title = " dev top ",
    title_pos = "center",
  })
  for name, value in pairs({
    wrap = false,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    statuscolumn = "",
    cursorline = false,
    list = false,
    spell = false,
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  require("dev.panel").own(win)
  local v = { buf = buf, win = win, root = root, timer = assert(vim.uv.new_timer()) }
  v.group = api.nvim_create_augroup("dev.top", { clear = true })
  view = v
  api.nvim_create_autocmd("BufWipeout", {
    group = v.group,
    buf = buf,
    callback = function()
      stop(v)
    end,
  })
  api.nvim_create_autocmd("TabEnter", {
    group = v.group,
    callback = function()
      if v.paused then
        poll(v)
      end
    end,
  })
  for _, lhs in ipairs({ "q", "<Esc>" }) do
    vim.keymap.set("n", lhs, M.close, { buf = buf, desc = "dev: close top" })
  end
  poll(v)
end

function M.toggle()
  if M.is_open() then
    M.close()
  else
    M.open()
  end
end

return M
