local api = vim.api
local conn = require("dev.client")
local permission = require("dev.permission")

--- dev's plugins (tools that install themselves into a harness, hippo the first): what the
--- daemon says of them, its offers to connect one, `:DevPlugins`.
local M = {}

--- The last `dev/plugins` answer, or `dev/plugins/changed`: `{ config, error, plugins }`.
M.snapshot = nil
--- False once the daemon refused `dev/plugins`: it predates plugins.
M.supported = nil

local val = conn.val

function M.highlights()
  local links = {
    DevPluginsTitle = "Title",
    DevPluginsConnected = "DiagnosticOk",
    DevPluginsMissing = "DiagnosticWarn",
    DevPluginsOff = "Comment",
    DevPluginsError = "DiagnosticError",
    DevPluginsAction = "Special",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

local function name_of(harness)
  local a = conn.agents[harness]
  return a and a.name or harness
end

local function plugins()
  return M.snapshot and val(M.snapshot.plugins) or {}
end

--- The entry of `harness` of `plugin` in the last answer.
local function row(plugin, harness)
  for _, p in ipairs(plugins()) do
    if p.name == plugin then
      for _, h in ipairs(val(p.harnesses) or {}) do
        if h.harness == harness then
          return h
        end
      end
    end
  end
end

--- The root to ask the daemon through: `root`'s when its client runs, else any running client's.
local function via(root)
  root = root or conn.root()
  if conn.get(root) then
    return root
  end
  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    if not c:is_stopped() and c.root_dir then
      return c.root_dir
    end
  end
  return root
end

--- The `statusline` commands of the daemon's plugins in the order it lists them, `{ cmd, env }[]`
--- (whatever their state for any harness: the line describes the plugin); empty when none
--- declares one or the daemon knows no plugins; nil while its answer is awaited.
function M.statuslines()
  if M.supported == false then
    return {}
  end
  if not M.snapshot then
    return nil
  end
  local out = {}
  for _, p in ipairs(plugins()) do
    local s = val(p.statusline)
    local cmd = s and val(s.command)
    if type(cmd) == "table" and #cmd > 0 then
      local env = val(s.env)
      out[#out + 1] = { cmd = cmd, env = type(env) == "table" and next(env) and env or nil }
    end
  end
  return out
end

local MARKS = {
  connected = "%s ✓",
  not_connected = "%s ·not connected",
  unsupported = "%s ✗ unsupported",
}

--- What the plugins are to `harness`, for the agent picker: `hippo ✓  other ·not connected`;
--- nil when there is nothing to say.
function M.marks(harness)
  local parts = {}
  for _, p in ipairs(plugins()) do
    local h = row(p.name, harness)
    local mark = h and MARKS[h.state]
    if mark then
      parts[#parts + 1] = mark:format(p.name)
    end
  end
  return #parts > 0 and table.concat(parts, "  ") or nil
end

local render

--- The offers waiting to be asked or answered, by plugin and harness: a token each.
local offers = {}

local function offer_key(plugin, harness)
  return plugin .. "\0" .. harness
end

--- Whether the pair is settled since: connected, or declined (by another editor maybe).
local function settled(plugin, harness)
  local h = row(plugin, harness)
  return h and (h.state == "connected" or val(h.declined) == true)
end

local function set(result)
  M.snapshot, M.supported = result, true
  for k in pairs(offers) do
    local plugin, harness = k:match("^(.-)%z(.*)$")
    if settled(plugin, harness) then
      offers[k] = nil
    end
  end
  render()
  require("dev.input").refresh()
end

--- Asks for the plugins through the started client `client`, which hears of their changes from
--- then on.
function M.client_ready(client)
  client:request("dev/plugins", {}, function(err, result)
    if err or not result then
      M.snapshot, M.supported = nil, false
      require("dev.input").refresh()
      return
    end
    set(result)
  end)
end

function M.changed(params)
  set(params)
end

--- Connects `plugin` to `harness` (the user said yes) and says how it went in one line.
local function connect(root, plugin, harness)
  local name = name_of(harness)
  if row(plugin, harness) and row(plugin, harness).state == "connected" then
    return vim.notify(("dev: %s already connected to %s"):format(plugin, name))
  end
  local params = { plugin = plugin, harness = harness, confirm = true }
  conn.request(via(root), "dev/plugin/connect", params, function(err, r)
    if err or not r then
      return conn.notify_error(("%s not connected to %s: %s"):format(plugin, name, err and err.message or "no answer"))
    end
    if r.ok or r.state == "connected" then
      local restart = r.ok and val(r.restart) and "; its agents restart with your next prompt" or ""
      return vim.notify(("dev: %s connected to %s%s"):format(plugin, name, restart))
    end
    local outcome = val(r.outcome) or {}
    local text = ("%s not connected to %s: %s"):format(plugin, name, val(outcome.error) or "it failed")
    local hint = val(outcome.hint)
    conn.notify_error(hint and ("%s · %s"):format(text, hint) or text)
  end, true)
end

local function decline(root, plugin, harness)
  local name = name_of(harness)
  if settled(plugin, harness) then
    return
  end
  conn.request(via(root), "dev/plugin/decline", { plugin = plugin, harness = harness }, function(err)
    if not err then
      vim.notify(
        ("dev: %s stays off %s; :DevPlugins connects it, or asks again when its agents start"):format(plugin, name)
      )
    end
  end)
end

--- `dev/plugin/offer`: asks once, when the user paused and nothing else is asked, whether to
--- connect the plugin; another editor may have answered meanwhile.
function M.offer(params)
  local plugin, harness = val(params.plugin), val(params.harness)
  if not (plugin and harness) then
    return
  end
  local k = offer_key(plugin, harness)
  if offers[k] then
    return
  end
  local token = {}
  offers[k] = token
  permission.later(function()
    if offers[k] ~= token then
      return
    end
    if settled(plugin, harness) then
      offers[k] = nil
      return
    end
    local name = name_of(harness)
    permission.select({ "yes", "no" }, {
      prompt = ("dev: connect %s to %s? it edits %s's own config (y/n)"):format(plugin, name, name),
      kind = "dev.plugin",
    }, function(choice)
      if offers[k] == token then
        offers[k] = nil
      end
      if choice == "yes" then
        connect(params.root, plugin, harness)
      elseif choice == "no" then
        decline(params.root, plugin, harness)
      end
    end)
  end)
end

--- Asks before connecting `plugin` to `harness` from `:DevPlugins`.
local function confirm_connect(plugin, harness)
  local name = name_of(harness)
  permission.select({ "yes", "no" }, {
    prompt = ("dev: connect %s to %s? it edits %s's own config"):format(plugin, name, name),
    kind = "dev.confirm",
  }, function(choice)
    if choice == "yes" then
      connect(nil, plugin, harness)
    end
  end)
end

local function forget(plugin, harness)
  conn.request(via(), "dev/plugin/forget", { plugin = plugin, harness = harness }, function(err)
    if not err then
      vim.notify(("dev: %s is offered again for %s when its agents start"):format(plugin, name_of(harness)))
    end
  end)
end

local function refresh()
  conn.request(via(), "dev/plugins", { refresh = true }, function(err, result)
    if not err and result then
      set(result)
    end
  end)
end

--- The open `:DevPlugins` view: `{ buf, win, rows }`, `rows` the action of each line.
local view

local STATES = {
  connected = { "✓ connected", "DevPluginsConnected" },
  not_connected = { "· not connected", "DevPluginsMissing" },
  unsupported = { "✗ unsupported", "DevPluginsOff" },
  unknown = { "? unknown", "DevPluginsOff" },
}

local ns = api.nvim_create_namespace("dev.plugins")

--- The lines of the view, their highlights `{ row, col, end_col, group }` and the action of
--- each line: `{ connect?, forget?, config?, refresh? }`.
local function layout()
  local s = M.snapshot or {}
  local lines, hls, acts = {}, {}, {}
  local function add(text, group, act)
    lines[#lines + 1] = text
    if group then
      hls[#hls + 1] = { #lines - 1, 0, #text, group }
    end
    acts[#lines] = act
  end
  local path = val(s.config)
  local err = val(s.error)
  if err then
    add("config  " .. err, "DevPluginsError", path and { config = path })
  else
    add(
      "config  " .. (path and vim.fn.fnamemodify(path, ":~") or "none"),
      "DevPluginsTitle",
      path and { config = path }
    )
  end
  add("")
  local list = plugins()
  if #list == 0 and not err then
    add("no plugin declared: [plugins.<name>] in the config file", "DevPluginsOff")
  end
  local pw, hw = 0, 0
  for _, p in ipairs(list) do
    pw = math.max(pw, api.nvim_strwidth(p.name))
    for _, h in ipairs(val(p.harnesses) or {}) do
      hw = math.max(hw, api.nvim_strwidth(name_of(h.harness)))
    end
  end
  for _, p in ipairs(list) do
    for _, h in ipairs(val(p.harnesses) or {}) do
      local state = STATES[h.state] or STATES.unknown
      local declined = val(h.declined) == true
      local prefix = ("%s  %s  "):format(
        p.name .. (" "):rep(pw - api.nvim_strwidth(p.name)),
        name_of(h.harness) .. (" "):rep(hw - api.nvim_strwidth(name_of(h.harness)))
      )
      local text = prefix .. state[1] .. (declined and ", declined" or "")
      local act
      if h.state == "not_connected" then
        act = { connect = { p.name, h.harness }, forget = declined and { p.name, h.harness } or nil }
      end
      local hint = act and (act.forget and "<CR> connect · a ask again later" or "<CR> connect")
      local line = hint and ("%s   %s"):format(text, hint) or text
      add(line, nil, act)
      hls[#hls + 1] = { #lines - 1, #prefix, #text, state[2] }
      if hint then
        hls[#hls + 1] = { #lines - 1, #line - #hint, #line, "DevPluginsAction" }
      end
    end
    if val(p.error) then
      add(("  %s: %s"):format(p.name, (tostring(p.error):gsub("%s+", " "))), "DevPluginsError")
    end
  end
  add("")
  add("↻ refresh", "DevPluginsAction", { refresh = true })
  return lines, hls, acts
end

function render()
  local v = view
  if not v then
    return
  end
  if not (api.nvim_win_is_valid(v.win) and api.nvim_buf_is_valid(v.buf)) then
    view = nil
    return
  end
  local lines, hls, acts = layout()
  vim.bo[v.buf].modifiable = true
  api.nvim_buf_set_lines(v.buf, 0, -1, false, lines)
  vim.bo[v.buf].modifiable = false
  api.nvim_buf_clear_namespace(v.buf, ns, 0, -1)
  for _, h in ipairs(hls) do
    api.nvim_buf_set_extmark(v.buf, ns, h[1], h[2], { end_col = h[3], hl_group = h[4] })
  end
  v.rows = acts
  local width = 40
  for _, l in ipairs(lines) do
    width = math.max(width, api.nvim_strwidth(l))
  end
  api.nvim_win_set_config(v.win, {
    width = math.min(width, vim.o.columns - 4),
    height = math.max(1, math.min(#lines, vim.o.lines - 4)),
  })
end

--- The action of the line under the cursor of the view.
local function act_here()
  return view and view.rows[api.nvim_win_get_cursor(view.win)[1]]
end

function M.close()
  local v = view
  view = nil
  if v and api.nvim_win_is_valid(v.win) then
    pcall(api.nvim_win_close, v.win, true)
  end
end

--- Lists the plugins by harness with their state, each line's action under `<CR>`: connect, or
--- the config file; `a` on a declined one asks again when its agents start; `r` reads the
--- config and asks the plugins again. Follows `dev/plugins/changed` while open.
function M.open()
  if M.supported == false then
    return vim.notify("dev: this daemon has no plugins: update it and :DevRestart")
  end
  if view and api.nvim_win_is_valid(view.win) then
    api.nvim_set_current_win(view.win)
    return
  end
  local buf = api.nvim_create_buf(false, true)
  vim.bo[buf].bufhidden = "wipe"
  vim.bo[buf].modifiable = false
  vim.b[buf].dev_panel = true
  local width = math.min(60, vim.o.columns - 4)
  local win = api.nvim_open_win(buf, true, {
    relative = "editor",
    row = 1,
    col = math.floor((vim.o.columns - width) / 2),
    width = width,
    height = 1,
    border = vim.o.winborder == "" and "rounded" or nil,
    title = " dev plugins ",
    title_pos = "center",
  })
  for name, value in pairs({ wrap = false, number = false, relativenumber = false, signcolumn = "no" }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
  view = { buf = buf, win = win, rows = {} }
  api.nvim_create_autocmd("BufWipeout", {
    buf = buf,
    once = true,
    callback = function()
      if view and view.buf == buf then
        view = nil
      end
    end,
  })
  local function map(lhs, fn, desc)
    vim.keymap.set("n", lhs, fn, { buf = buf, desc = "dev: " .. desc })
  end
  map("q", M.close, "close")
  map("<Esc>", M.close, "close")
  map("r", refresh, "read the config and ask the plugins again")
  map("<CR>", function()
    local a = act_here()
    if not a then
      return
    elseif a.connect then
      confirm_connect(a.connect[1], a.connect[2])
    elseif a.refresh then
      refresh()
    elseif a.config then
      M.close()
      vim.cmd.edit(vim.fn.fnameescape(a.config))
    end
  end, "the action of the line")
  map("a", function()
    local a = act_here()
    if a and a.forget then
      forget(a.forget[1], a.forget[2])
    end
  end, "ask again later")
  render()
  conn.request(via(), "dev/plugins", {}, function(err, result)
    if err or not result then
      M.snapshot, M.supported = nil, false
      M.close()
      return vim.notify("dev: this daemon has no plugins: update it and :DevRestart")
    end
    set(result)
  end, true)
end

return M
