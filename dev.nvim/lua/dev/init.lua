local api = vim.api
local conn = require("dev.client")
local activity = require("dev.activity")
local permission = require("dev.permission")
local history = require("dev.history")
local input = require("dev.input")
local panel = require("dev.panel")
local statusline = require("dev.statusline")
local top = require("dev.top")
local review = require("dev.review")
local agents = require("dev.agents")
local sessions = require("dev.sessions")

local M = {}

local defaults = {
  ---@type string[]|function? server command; nil = `vim.lsp.config.dev.cmd` ({ "dev-ls" })
  cmd = nil,
  ---@type string? agent id; nil = saved choice, else the daemon's default
  agent = nil,
  keys = true,
  ---@type number height of the conversation window, as a fraction of the editor height
  height = 0.4,
  ---@type false|{ command: string?, interval: number? }|table<string, false|{ command: string?, interval: number? }>|nil
  --- status pane under the input box: one `{ command, interval }` for every harness, or one per
  --- harness by agent id (`{ claude = {...}, opencode = false, default = {...} }`, false hiding
  --- the pane for it); nil = the `statusline` commands of dev's plugins, else Claude Code's
  --- `statusLine` command when one is configured, for every harness; false = none. The command
  --- gets a JSON object on stdin shaped like the one Claude Code gives its `statusLine` command,
  --- with dev's own fields under `dev`.
  statusline = nil,
  ---@type "winbar"|"statusline" where the header of the review hunk under the cursor shows:
  --- the bar at the top of its window, or a status line of yours that calls
  --- `require("dev").hunk()` (lualine: `lualine_x = { function() return require("dev").hunk() end }`).
  hunk_header = "winbar",
  --- Show the landing page when nvim starts with no file, unless another start screen is set up.
  landing = true,
  --- The sessions strip right of the conversation: `width` a share of the editor's columns
  --- (kept within 28..56), or a number of columns.
  strip = { width = 0.25 },
}

M.opts = vim.deepcopy(defaults)

local MAX_DIAGNOSTICS = 200

local function agent_file()
  return vim.fn.stdpath("state") .. "/dev/agent"
end

-- Cached because the input box's winbar asks for it on every redraw; false = no saved choice.
local saved

local function saved_agent()
  if saved == nil then
    saved = false
    local f = io.open(agent_file(), "r")
    if f then
      local id = vim.trim(f:read("*a") or "")
      f:close()
      saved = id ~= "" and id
    end
  end
  return saved or nil
end

--- The agent chosen in this editor with `:DevAgent`, over the `agent` option.
local picked

local function save_agent(id)
  picked = id
  local path = agent_file()
  vim.fn.mkdir(vim.fs.dirname(path), "p")
  vim.fn.writefile({ id }, path)
  saved = id
end

local function available_agents(root, cb)
  conn.request(root, "dev/agents", {}, function(err, result)
    if err or not result then
      return
    end
    local list = {}
    for _, a in ipairs(result.agents or {}) do
      conn.agents[a.id] = a
      if a.available then
        list[#list + 1] = a
      end
    end
    cb(list)
  end)
end

local model_of

--- Asks which of the agents `list` to use, marking `current` (an id) and saying each one's model
--- where known, and the plugins connected to it or not.
local function pick_agent(list, cb, current)
  permission.select(list, {
    prompt = "dev agent> ",
    kind = "dev.agent",
    format_item = function(a)
      local text = (current and (a.id == current and "● " or "  ") or "") .. a.name
      local model = model_of(a)
      text = model and ("%s — %s"):format(text, model) or text
      local marks = require("dev.plugins").marks(a.id)
      return marks and ("%s  %s"):format(text, marks) or text
    end,
  }, function(choice)
    cb(choice and choice.id)
  end)
end

--- The agent of the conversation `key`, if it has one.
local function current_agent(key)
  local st = conn.states[key]
  if st and st.session and st.session.agent then
    return st.session.agent
  end
  if key == sessions.root_of(key) then
    for _, r in ipairs(conn.roots) do
      if r.root == key and conn.val(r.agent) then
        return conn.val(r.agent)
      end
    end
  else
    local e = sessions.entry(key)
    if e and conn.val(e.agent) then
      return conn.val(e.agent)
    end
  end
  return st and st.agent
end

conn.wanted_agent = function()
  return picked or M.opts.agent or saved_agent()
end

--- Calls `cb(agent_id_or_nil)` with the agent to send to; asks once if nothing was chosen yet
--- and several agents are available. Calls `dismissed()` instead if the user dismisses that
--- question.
local function resolve_agent(key, cb, dismissed)
  -- The conversation goes on with its agent: the daemon refuses a send to another one.
  local id = current_agent(key) or picked or M.opts.agent or saved_agent()
  if id then
    return cb(id)
  end
  available_agents(sessions.root_of(key), function(list)
    if #list <= 1 then
      return cb(nil)
    end
    pick_agent(list, function(choice)
      if choice then
        save_agent(choice)
        cb(choice)
      else
        dismissed()
      end
    end)
  end)
end

local function write_buffers(root)
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if
      conn.is_file_buf(buf)
      and vim.bo[buf].modified
      and require("dev.workspace").holds(root, conn.normal(api.nvim_buf_get_name(buf)))
    then
      local ok, err = pcall(api.nvim_buf_call, buf, function()
        vim.cmd("silent update")
      end)
      if not ok then
        conn.notify_error(err)
      end
    end
  end
end

--- Errors and warnings of files under `root`, one per line, excluding the `dev` client's own.
local function collect_diagnostics(root)
  local own = {}
  for ns, info in pairs(vim.diagnostic.get_namespaces()) do
    if info.name:match("^nvim%.lsp%.dev%.") then
      own[ns] = true
    end
  end
  local items = {}
  for _, d in ipairs(vim.diagnostic.get(nil, { severity = { min = vim.diagnostic.severity.WARN } })) do
    local path = api.nvim_buf_is_valid(d.bufnr) and conn.normal(api.nvim_buf_get_name(d.bufnr))
    if path and not own[d.namespace] and require("dev.workspace").holds(root, path) then
      items[#items + 1] = { path = require("dev.workspace").agent_path(root, path), d = d }
    end
  end
  table.sort(items, function(a, b)
    if a.path ~= b.path then
      return a.path < b.path
    end
    if a.d.lnum ~= b.d.lnum then
      return a.d.lnum < b.d.lnum
    end
    return a.d.col < b.d.col
  end)
  local lines = {}
  for i = 1, math.min(#items, MAX_DIAGNOSTICS) do
    local it = items[i]
    local d = it.d
    local line = ("%s:%d:%d: %s: %s"):format(
      it.path,
      d.lnum + 1,
      d.col + 1,
      d.severity == vim.diagnostic.severity.ERROR and "error" or "warning",
      (d.message:gsub("\r?\n", " "))
    )
    if d.source then
      line = line .. " [" .. d.source .. "]"
    end
    lines[i] = line
  end
  return table.concat(lines, "\n")
end

local UNQUEUED = "removed from the queue"

local sends = 0

--- Sends not taken yet by the agent, by `client_id`: `{ key, note?, seq }`, `note` being the
--- text the user typed (a raw prompt, or the note of a sketch), `key` the conversation's.
---@type table<string, table>
local unsent = {}

--- Waiting sends of other clients the user took back here, by conversation key and queue id.
---@type table<string, table<any, true>>
local taking = {}

--- The waiting sends taken out of the queue to go into what the agent is doing, by `client_id`.
---@type table<string, true>
local hastened = {}

local send

--- The waiting sends taken out of the queue to go, as one prompt, into what the agent of a
--- conversation is doing, by its key: `{ order, notes, left }`, `order` their `client_id`s as
--- they waited, `notes` the text of each once it is out of the queue, `left` how many are not.
local hastening = {}

--- Send `client_id` of `key` is out of the queue, with `note` when it is to go: once they all
--- are, they go as one prompt, in the order they waited in.
local function hasten_took(key, client_id, note)
  local h = hastening[key]
  if not h then
    return
  end
  h.notes[client_id] = note
  h.left = h.left - 1
  if h.left > 0 then
    return
  end
  hastening[key] = nil
  local notes = {}
  for _, id in ipairs(h.order) do
    notes[#notes + 1] = h.notes[id]
  end
  if #notes == 0 then
    return
  end
  local text = table.concat(notes, "\n\n")
  if sessions.alive(key) then
    send(key, { note = text, raw = true, steer = true })
  else
    -- Its session was deleted meanwhile: what was typed is not lost.
    input.restore(sessions.root_of(key), text)
  end
end

--- Puts the prompt of send `client_id` back in the input box, once; in `main`'s when its
--- session was deleted. One taken out of the queue to be sent now is sent so instead.
local function give_back(client_id)
  local s = unsent[client_id]
  unsent[client_id] = nil
  if s and hastened[client_id] then
    hastened[client_id] = nil
    hasten_took(s.key, client_id, s.note)
    return false
  end
  if s and s.note then
    input.restore(sessions.alive(s.key) and s.key or sessions.root_of(s.key), s.note, s.seq)
    return true
  end
  return false
end

--- Sends `params` as a turn; the daemon queues it behind a running turn. The text of a send
--- that does not get its turn (failed, taken out of the queue, dropped by a cancel) goes back
--- to the input box; it is in the prompt history either way.
function send(key, params)
  sends = sends + 1
  local client_id = ("%d-%d"):format(vim.fn.getpid(), sends)
  params.client_id = client_id
  sessions.params(key, params)
  local seq = activity.pend(key, client_id, params.note, params.raw and "raw" or "sketch")
  unsent[client_id] = { key = key, note = params.note, seq = seq, params = params }
  local function failed(message)
    if message then
      conn.notify_error(message)
    end
    activity.unpend(key, client_id)
    if give_back(client_id) then
      vim.notify("dev: your prompt is back in the input box")
    end
  end
  resolve_agent(key, function(agent)
    params.agent = agent
    conn.state(key).agent = agent
    conn.request(params.root, "dev/send", params, function(err)
      if not err then
        unsent[client_id] = nil
        activity.unpend(key, client_id)
        return
      end
      local message = err.message or vim.inspect(err)
      if message:find(UNQUEUED, 1, true) then
        activity.unpend(key, client_id)
        give_back(client_id)
      else
        failed(message)
      end
    end, true)
  end, failed)
end

--- Puts the prompts of the sends of `root` (of every root when nil) that the agent did not take
--- yet back in the input box; returns how many came back.
local function reclaim(root)
  local n = 0
  for client_id, s in pairs(unsent) do
    if root == nil or sessions.root_of(s.key) == root then
      activity.unpend(s.key, client_id)
      if give_back(client_id) then
        n = n + 1
      end
    end
  end
  return n
end

-- The answers to sends of a client that exited never come.
conn.on_exit = function(root)
  reclaim(root)
  permission.gone(root)
end

conn.on_update = function(key, u)
  local client_id = conn.val(u.client_id)
  if u.kind == "turn_started" or u.kind == "steered" then
    if client_id then
      unsent[client_id], hastened[client_id] = nil, nil
    end
    for _, m in ipairs(conn.val(u.merged) or {}) do
      local along = conn.val(m.client_id)
      if along then
        unsent[along], hastened[along] = nil, nil
      end
    end
  elseif u.kind == "unqueued" then
    if client_id and unsent[client_id] then
      give_back(client_id)
    elseif taking[key] and taking[key][u.id] then
      taking[key][u.id] = nil
      local p = vim.iter(activity.queue(key)):find(function(q)
        return q.id == u.id
      end)
      if p and p.note then
        input.restore(key, p.note, p.seq)
      end
    end
  end
end

--- Records `text` in the prompt history of `root` before it is sent.
local function remember(root, text)
  local err = history.add(root, text)
  if err then
    conn.notify_error("prompt not saved to the history: " .. err)
  end
end

--- Sends the working-tree edits since the agent's last turn, with an optional `note`.
function M.send(note)
  local root = conn.root()
  write_buffers(root)
  local diagnostics = collect_diagnostics(root)
  if note and note ~= "" then
    remember(root, note)
  end
  send(sessions.current(root), {
    note = note ~= "" and note or nil,
    diagnostics = diagnostics ~= "" and diagnostics or nil,
  })
end

input.on_send = function(key, text, steer)
  send(key, { note = text, raw = true, steer = steer or nil })
end

--- Sends the prompts of this editor that wait behind what the agent of `key` is doing into it,
--- as one prompt, in their order: they are taken out of the queue, then sent together as one
--- sent now is. Those another editor sent stay where they are. Returns how many go.
function M.hasten(key)
  if hastening[key] then
    return hastening[key].left
  end
  local going = {}
  for _, p in ipairs(activity.queue(key)) do
    if p.client_id and unsent[p.client_id] and not hastened[p.client_id] then
      hastened[p.client_id] = true
      going[#going + 1] = p
    end
  end
  if #going == 0 then
    return 0
  end
  hastening[key] = {
    order = vim.tbl_map(function(p)
      return p.client_id
    end, going),
    notes = {},
    left = #going,
  }
  for _, p in ipairs(going) do
    local params = sessions.params(key, { id = p.id })
    conn.request(params.root, "dev/unqueue", params, function(err)
      -- Not in the queue any more: its turn started meanwhile, without the others.
      if err and hastened[p.client_id] then
        hastened[p.client_id] = nil
        hasten_took(key, p.client_id, nil)
      end
    end, true)
  end
  return #going
end
input.on_hasten = M.hasten

--- Name of the agent the next send of `key` goes to, as far as known.
function input.agent_name(key)
  local id = current_agent(key) or picked or M.opts.agent or saved_agent()
  local agent = id and conn.agents[id]
  return agent and agent.name or id or "agent"
end

local compact = activity.compact

--- `text` after the name of the session of `key` but for `main`'s: `oak · Claude Code idle`.
local function named(key, text)
  local name = sessions.name_of(key)
  return name == sessions.MAIN and text or ("%s · %s"):format(name, text)
end

--- What the agent of `key` is doing while a turn or a compaction runs, with the seconds since
--- the turn started when known; nil when idle.
function input.status(key)
  local st = conn.states[key]
  local working = st and st.session and st.session.state == "working"
  if not (working or st and st.compacting) then
    return nil
  end
  local doing = permission.unprompted(key) and (" is waiting for permission · %s to answer"):format(permission.key())
    or permission.pending(key) > 0 and " is waiting for permission"
    or st.compacting and " is compacting"
    or " is working"
  local text = input.agent_name(key) .. doing
  if working and st.turn_started then
    text = ("%s · %s"):format(text, top.duration((vim.uv.now() - st.turn_started) / 1000))
  end
  if st.streamed > 0 then
    -- About 4 characters per token.
    text = ("%s · ↓ ~%s tokens"):format(text, compact(math.floor(st.streamed / 4 + 0.5)))
  end
  return text
end

--- The idle bar: who answers here and how far the conversation is, or a welcome before the
--- first prompt of the conversation; after the context it is, `acme/widget#12` or
--- `acme/widget:branch`.
function input.idle(key)
  local name = input.agent_name(key)
  local session = conn.states[key] and conn.states[key].session
  local turns = session and session.agent and session.turns or 0
  local text
  if sessions.state(key) == "closed" then
    text = ("closed · your next prompt opens it again with %s"):format(name)
  elseif turns == 0 then
    text = ("welcome · %s starts with your first prompt"):format(name)
  else
    text = ("%s is idle"):format(name)
  end
  local where = require("dev.pr").label(sessions.root_of(key))
  return where and ("%s · %s"):format(where, text) or text
end

function input.usage(key)
  local usage = conn.states[key] and conn.states[key].usage
  local used, size = usage and tonumber(conn.val(usage.used)), usage and tonumber(conn.val(usage.size))
  if not (used and size and size > 0) then
    return nil
  end
  return ("ctx %d%%"):format(math.floor(used / size * 100 + 0.5))
end

--- The config option `id` of the session of `key`, else its first option of `category`, if given.
local function config_option(key, id, category)
  local options = conn.states[key] and conn.states[key].config or {}
  for _, o in ipairs(options) do
    if o.id == id then
      return o
    end
  end
  for _, o in ipairs(category and options or {}) do
    if conn.val(o.category) == category then
      return o
    end
  end
  -- An agent that names the option after its category (`thought_level`) without saying it.
  for _, o in ipairs(category and options or {}) do
    if o.id == category then
      return o
    end
  end
end

--- Name of the current choice of config option `o`.
local function chosen(o)
  for _, c in ipairs(o and o.options or {}) do
    if c.value == o.value then
      return c.name
    end
  end
end

--- The model, effort and permission mode of the session of `key`, by display name.
local function model_effort(key)
  local entry = key == sessions.root_of(key) and vim.iter(conn.roots):find(function(r)
    return r.root == key
  end) or sessions.entry(key) or {}
  return chosen(config_option(key, "model", "model")) or conn.val(entry.model),
    chosen(config_option(key, "effort", "thought_level")) or conn.val(entry.effort),
    chosen(config_option(key, "mode", "mode")) or conn.val(entry.mode)
end

--- The model agent `a` (a `dev/agents` entry) runs, as far as this editor knows: its session's
--- here, else the one it runs at another root, else what the daemon says of it.
function model_of(a)
  local key = sessions.current(conn.root())
  local st = conn.states[key]
  local here = st and (st.session and st.session.agent or st.agent)
  if here == a.id then
    local model = model_effort(key)
    if model then
      return model
    end
  end
  for _, r in ipairs(conn.roots) do
    if conn.val(r.agent) == a.id and conn.val(r.model) then
      return conn.val(r.model)
    end
  end
  return conn.val(a.model)
end

--- The settings the input of each conversation showed when the daemon restarted: `{ agent,
--- text? }`. The daemon tells a session's options once its agent runs again, and keeps the
--- choices.
local carried = {}

function input.settings(key)
  local st = conn.states[key]
  if st and st.config then
    carried[key] = nil
  end
  local model, effort, mode = model_effort(key)
  local all, parts = { model, effort, mode }, {}
  for i = 1, 3 do
    parts[#parts + 1] = all[i]
  end
  if #parts > 0 then
    return table.concat(parts, " · ")
  end
  local c = carried[key]
  return c and c.agent == input.agent_name(key) and c.text or nil
end

--- The model and effort of subagent `a` of `key` where they differ from its session's,
--- e.g. `haiku · low`; nil when they do not.
local function subagent_settings(key, a)
  local model, effort = model_effort(key)
  local parts = {}
  for _, p in ipairs({ { conn.val(a.model), model }, { conn.val(a.effort), effort } }) do
    if p[1] and p[1] ~= p[2] then
      parts[#parts + 1] = p[1]
    end
  end
  return #parts > 0 and table.concat(parts, " · ") or nil
end

function input.subagents(key)
  local st = conn.states[key]
  return st and st.subagents or {}
end

function input.shells(key)
  local st = conn.states[key]
  return st and st.shells or {}
end

input.review = review.indicator
input.follow = activity.follow
input.on_bars = function()
  agents.refresh()
  panel.check_status()
end

conn.on_roots = function(entry)
  input.hint(entry.root)
  if conn.val(entry.sessions) then
    sessions.set_list(entry.root, entry.sessions)
  end
  local st = conn.state(entry.root)
  local count, files = tonumber(conn.val(entry.review)), tonumber(conn.val(entry.review_files))
  if count ~= st.review or files ~= st.files then
    st.review, st.files = count, files
    review.refresh(entry.root)
    vim.cmd.redrawstatus()
  end
  if require("dev.workspace").set_counts(entry.root, conn.val(entry.trees), count, files) then
    -- A tree's count moved while the home's total did not: the file lists fetched before are old.
    review.refresh(entry.root)
    require("dev.tree").refresh()
    input.refresh()
  end
  local live = {}
  for _, a in ipairs(conn.val(entry.subagents) or {}) do
    -- Without a task, the name is the task, as the tool call's title says.
    local label = conn.val(a.task) and ("%s · %s"):format(a.name, a.task)
    activity.subagent(entry.root, a.id, label, subagent_settings(entry.root, a))
    live[a.id] = true
  end
  activity.live(entry.root, live)
end

--- Asks for the choice of config option `id` (else the first of `category`) of the current
--- session of the current root, and sets it; `label` names it for the user, `missing` says why
--- there is no such option.
local function pick_config(id, category, label, missing)
  local key = sessions.current(conn.root())
  local option = config_option(key, id, category)
  if not option then
    vim.notify(
      "dev: " .. (missing or ("no %s to choose from yet: the agent tells them once a session runs"):format(label))
    )
    return
  end
  permission.select(option.options, {
    prompt = ("dev %s> "):format(label),
    kind = "dev.config",
    format_item = function(c)
      local text = (c.value == option.value and "● " or "  ") .. c.name
      local description = conn.val(c.description)
      return description and ("%s — %s"):format(text, description) or text
    end,
  }, function(choice)
    if not choice or choice.value == option.value then
      return
    end
    local params = sessions.params(key, { id = option.id, value = choice.value, agent = conn.wanted_agent() })
    conn.request(params.root, "dev/setConfig", params, function(err)
      if not err then
        option.value = choice.value
        input.hint(key)
      end
    end)
  end)
end

--- Asks for the model of the agent of the current root.
function M.model()
  pick_config("model", "model", "model")
end

--- Asks for the effort of the agent of the current root.
function M.effort()
  pick_config("effort", "thought_level", "effort")
end

--- Asks for the permission mode of the agent of the current root.
function M.mode()
  pick_config("mode", "mode", "mode")
end

--- Asks whether the daemon asks before the agent's edits and commands or accepts them all, for
--- an agent without a permission mode of its own.
function M.approvals()
  pick_config(
    "approvals",
    "approvals",
    "approvals",
    "no approvals switch here: the daemon has one only for agents without a permission mode of their own (:DevMode)"
  )
end

--- The other roots the daemon has agents on.
function input.others(root)
  return vim.tbl_filter(function(r)
    return r.root ~= root
  end, conn.roots)
end

--- `lines` in a fenced block longer than any run of backticks they contain.
local function fenced(lines, info)
  local longest = 2
  for _, l in ipairs(lines) do
    for run in l:gmatch("`+") do
      longest = math.max(longest, #run)
    end
  end
  local fence = ("`"):rep(longest + 1)
  local out = { fence .. (info or "") }
  vim.list_extend(out, lines)
  out[#out + 1] = fence
  return out
end

--- What the tree holding `path` has checked out, in a line: the PR of the context `c` (number
--- `number`, else its own) and the tree's branch, for the agent to find it without that tree.
--- Nil when neither is known.
local function origin(c, number, path)
  number = number or (c and c.number)
  local ws = require("dev.workspace")
  local tree = path and ws.tree_at(ws.of(path), path)
  local branch = tree and conn.val(tree.branch) or c and conn.val(c.branch)
  local line = number and (c and c.repo and ("PR #%d of %s"):format(number, c.repo) or ("PR #%d"):format(number))
  if branch then
    line = line and ("%s, branch %s"):format(line, branch) or ("branch %s"):format(branch)
  end
  return line
end

--- `block` under its `origin`, when there is one: which PR or branch lines or a hunk are of is
--- not in their path.
local function of_pr(block, c, number, path)
  local line = origin(c, number, path)
  if line then
    table.insert(block, 1, line)
  end
  return block
end

--- The tree of the workspace at `root` the editor is in, as a line for a prompt that quotes
--- nothing: the agent knows which tree is asked about. Nil outside a tree of a workspace.
local function whereabouts(root)
  local ws = require("dev.workspace")
  local w = ws.get(root)
  local tree = w and ws.tree_at(w, ws.focus(root))
  if not tree then
    return nil
  end
  local line = origin(require("dev.pr.context").github(tree.path), nil, tree.path)
  local name = ws.agent_path(root, tree.path)
  if name == tree.path and tree.path == (w.cwd or root) then
    return line and { line }
  end
  return { line and ("In %s: %s"):format(name, line) or ("In %s"):format(name) }
end

--- `block` (of `whereabouts`), unless the prompt of `key` says it already.
local function unsaid(key, block)
  if block and not input.is_empty(key) then
    for _, l in ipairs(api.nvim_buf_get_lines(input.buf(key), 0, -1, false)) do
      if l == block[1] then
        return nil
      end
    end
  end
  return block
end

--- The visual selection of the current buffer: a fenced block with its place for a file under
--- `root`, else a blockquote; ends visual mode.
local function selection(root)
  local mode = vim.fn.mode()
  local from, to = vim.fn.getpos("v"), vim.fn.getpos(".")
  local lines = vim.fn.getregion(from, to, { type = mode })
  vim.cmd("normal! \27")
  local buf = api.nvim_get_current_buf()
  local path = conn.normal(api.nvim_buf_get_name(buf))
  if not (conn.is_file_buf(buf) and require("dev.workspace").holds(root, path)) then
    return vim.tbl_map(function(l)
      return l == "" and ">" or "> " .. l
    end, lines)
  end
  local block = fenced(lines, vim.bo[buf].filetype)
  local first, last = math.min(from[2], to[2]), math.max(from[2], to[2])
  local name = require("dev.workspace").agent_path(root, path)
  table.insert(block, 1, ("%s:%d-%d"):format(name, first, last))
  return of_pr(block, require("dev.pr.context").of_file(path), nil, path)
end

--- Sends `text` as a plain prose prompt; without text, opens the panel if needed and starts
--- insert mode at the end of its input box, after appending the visual selection or, in
--- normal mode, the review hunk under the cursor.
--- What `<leader>aa` quotes in a prompt: the visual selection or, in normal mode, the review hunk
--- under the cursor; nil when there is neither, and the prompt then gets `whereabouts`.
local function attachment(root)
  if vim.fn.mode():find("^[vV\22]") then
    return selection(root)
  end
  local hunk = review.hunk_at_cursor()
  if not hunk then
    return nil
  end
  local patch = review.patch(hunk)
  local tree, number = review.shown()
  -- The agent works from the workspace's directory: a hunk of a tree below it says which.
  local path = require("dev.workspace").agent_path(root, tree .. "/" .. hunk.file.path)
  if path:sub(1, 1) ~= "/" then
    patch[1], patch[2] = "--- a/" .. path, "+++ b/" .. path
  end
  return of_pr(fenced(patch, "diff"), require("dev.pr.context").github(tree), number, tree)
end

--- Opens the panel of `root` if needed, on its current session, and starts insert mode at the
--- end of its input box, after appending `block` when given.
local function focus_input(root, block)
  -- Without a file buffer nothing started the client yet, and the panel would stay empty.
  conn.ensure(root)
  panel.open(root)
  local win = panel.input_win()
  api.nvim_set_current_win(win)
  local buf = api.nvim_win_get_buf(win)
  local line = block and input.append(sessions.current(root), block) or api.nvim_buf_line_count(buf)
  api.nvim_win_set_cursor(win, { line, 0 })
  vim.cmd.startinsert({ bang = true })
end

--- Adds the lines `block` to the prompt of the current session of `root`, the cursor after them.
function M.add_to_prompt(root, block)
  focus_input(root, block)
end

--- Sends `text` as a plain prose prompt to the current session; without text, opens the panel
--- if needed and starts insert mode at the end of its input box, after appending the visual
--- selection or, in normal mode, the review hunk under the cursor.
function M.ask(text)
  local root = conn.root()
  if text and text ~= "" then
    remember(root, text)
    send(sessions.current(root), { note = text, raw = true })
    return
  end
  focus_input(root, attachment(root) or unsaid(sessions.current(root), whereabouts(root)))
end

--- As `M.ask` without text, into the input of a session asked for first: one the panel does not
--- show gets the selection or hunk in its draft, and the panel stays where it is.
function M.ask_in()
  local root = conn.root()
  local block = attachment(root)
  local where = not block and whereabouts(root) or nil
  if sessions.supported(root) == false then
    return focus_input(root, block or unsaid(sessions.current(root), where))
  end
  local current = sessions.current_name(root)
  local items = vim.tbl_map(function(e)
    return { session = e }
  end, sessions.list(root))
  -- With something to send, it can also go at once to another session, as a message from this one.
  if block then
    for _, e in ipairs(sessions.list(root)) do
      if e.name ~= current and e.state ~= "closed" then
        items[#items + 1] = { tell = e.name }
      end
    end
  end
  sessions.choose(items, {
    prompt = "dev add to session> ",
    kind = "dev.session",
    format_item = function(item)
      return item.session and sessions.describe(root, item.session)
        or ("◆ send to %s now, as a message from %s"):format(item.tell, current)
    end,
  }, function(item)
    if not item then
      return
    elseif item.tell then
      return M.tell(root, item.tell, table.concat(block, "\n"))
    end
    local name = item.session.name
    if name == current then
      return focus_input(root, block or unsaid(sessions.current(root), where))
    elseif not block then
      return sessions.go(root, name, function()
        focus_input(root, unsaid(sessions.current(root), where))
      end)
    end
    input.append(sessions.key(root, name), block)
    vim.notify(("dev: added to the prompt of %s"):format(name))
  end)
end

--- Sends `text` to the session of `key` as a prompt of the user's.
function M.prompt(key, text)
  send(key, { note = text, raw = true })
end

--- Sends `text` to session `to` of `root` at once, as a message from the current session: it
--- runs there now, or after the running turn.
function M.tell(root, to, text)
  local from = sessions.current(root)
  local params = { session = to, from = sessions.id(from) or sessions.name_of(from), message = text }
  sessions.call(root, "dev/session/tell", params, "send messages between sessions", function(err, r)
    if not err then
      vim.notify("dev: " .. (r and conn.val(r.text) or ("sent to " .. to)))
    end
  end)
end

--- The always-allow rules of the workspace of `root`: one to remove, or all of them to clear,
--- once confirmed.
function M.rules(root)
  root = root or conn.root()
  sessions.call(root, "dev/rules", {}, "keep always-allow rules", function(err, r)
    if err then
      return
    end
    local rules = conn.val(r.rules) or {}
    if #rules == 0 then
      return vim.notify("dev: no always-allow rule in this workspace")
    end
    local items = vim.list_extend({}, rules)
    items[#items + 1] = { clear = true }
    sessions.choose(items, {
      prompt = "dev rule to remove> ",
      kind = "dev.rules",
      format_item = function(rule)
        if rule.clear then
          return #rules == 1 and "✗ clear the one rule of this workspace…"
            or ("✗ clear all %d rules of this workspace…"):format(#rules)
        end
        local agent = conn.agents[rule.agent]
        return ("%s  · %s · %s"):format(
          rule.description,
          agent and agent.name or rule.agent,
          os.date("%Y-%m-%d", tonumber(rule.created) or 0)
        )
      end,
    }, function(rule)
      if not rule then
        return
      end
      local question = rule.clear and ("dev: clear all %d always-allow rules of this workspace?"):format(#rules)
        or ("dev: remove the rule %s?"):format(rule.description)
      permission.select({ "yes", "no" }, { prompt = question, kind = "dev.confirm" }, function(choice)
        if choice ~= "yes" then
          return
        end
        local method, params = "dev/rules/remove", { id = rule.id }
        if rule.clear then
          method, params = "dev/rules/clear", { confirm = true }
        end
        sessions.call(root, method, params, "keep always-allow rules", function(e)
          if not e then
            vim.notify(rule.clear and "dev: every rule of this workspace cleared" or "dev: rule removed")
          end
        end)
      end)
    end)
  end)
end

--- Cancels the running turn of the current session. The daemon drops the waiting sends too:
--- their prompts come back in the input box.
function M.cancel()
  local key = sessions.current(conn.root())
  taking[key] = taking[key] or {}
  for _, p in ipairs(activity.queue(key)) do
    if not (p.client_id and unsent[p.client_id]) then
      taking[key][p.id] = true
    end
  end
  local params = sessions.params(key, {})
  conn.request(params.root, "dev/cancel", params)
end

--- Drops the agent session of the current session and clears its conversation; `done()` runs
--- first once the daemon did.
function M.reset(done)
  local key = sessions.current(conn.root())
  local params = sessions.params(key, {})
  conn.request(params.root, "dev/reset", params, function(err)
    if not err then
      if done then
        done()
      end
      -- The options, usage and commands were the dropped session's; the next send says which
      -- agent it goes to.
      local st = conn.state(key)
      st.session, st.config, st.usage, st.commands, st.agent = nil, nil, nil, nil, nil
      activity.clear_queue(key)
      activity.clear(key, ("a new conversation starts with %s"):format(input.agent_name(key)))
      input.hint(key)
      input.refresh()
      vim.cmd.redrawstatus()
    end
  end)
end

--- Takes the last prompt waiting behind the running turn of the current session out of the
--- queue and puts it back at the top of the input box.
function M.unqueue()
  local key = sessions.current(conn.root())
  local queue = activity.queue(key)
  local last = queue[#queue]
  if not last then
    vim.notify("dev: nothing is queued")
    return
  end
  if not (last.client_id and unsent[last.client_id]) then
    taking[key] = taking[key] or {}
    taking[key][last.id] = true
  end
  local params = sessions.params(key, { id = last.id })
  conn.request(params.root, "dev/unqueue", params)
end

--- Opens or closes the panel of the current root, without moving the cursor into it.
function M.toggle()
  local root = conn.root()
  conn.ensure(root)
  panel.toggle(root)
end

local session_agent = current_agent

local function agent_label(id)
  return conn.agents[id] and conn.agents[id].name or id
end

--- What handing the conversation over to `to` costs, as `dev/switch` estimates it (`h`), in
--- the words of the question asked before switching.
local function handover_text(h, from, to)
  local tokens = activity.compact(tonumber(conn.val(h.tokens)) or 0)
  if h.how == "summary_by_compaction" then
    local context = tonumber(conn.val(h.context))
    return ("%s will first summarise its %s for %s when you send your next prompt"):format(
      agent_label(from),
      context and ("~%s tokens"):format(activity.compact(context)) or "conversation",
      agent_label(to)
    )
  end
  local text = ("switching hands over ~%s tokens of the conversation to %s with your next prompt"):format(
    tokens,
    agent_label(to)
  )
  if h.how == "cut" then
    text = text .. ", earlier parts left out"
  elseif h.how == "summary_stored" then
    text = text .. ", from its stored summary"
  end
  return text
end

--- Shows that the conversation `key` goes on with agent `to`: its options, commands and usage
--- were the previous agent's; the new one tells its own once it runs.
local function switched(key, to)
  local st = conn.state(key)
  if st.session then
    st.session.agent = to
  end
  st.agent = to
  st.config, st.commands, st.usage = nil, nil, nil
  local entry = sessions.entry(key)
  if entry then
    entry.agent, entry.model, entry.effort, entry.mode = to, nil, nil, nil
  end
  for _, r in ipairs(key == sessions.root_of(key) and conn.roots or {}) do
    if r.root == key then
      r.agent, r.model, r.effort, r.mode = to, nil, nil, nil
    end
  end
  carried[key] = nil
  input.hint(key)
  input.refresh()
  vim.cmd.redrawstatus()
end

conn.on_switch = switched

--- Asks for one of the available agents, the current session's of `root` marked; `cb(id)`.
function M.pick_agent_for(root, cb)
  available_agents(root, function(list)
    if #list == 0 then
      conn.notify_error("no agent available")
      return
    end
    pick_agent(list, function(id)
      if id then
        cb(id)
      end
    end, session_agent(sessions.current(root)))
  end)
end

--- Asks which agent to go on with and switches the current session to it, once confirmed when
--- that hands the conversation over; the choice is also the agent of the roots without one yet.
function M.select_agent()
  local root = conn.root()
  local key = sessions.current(root)
  available_agents(root, function(list)
    if #list == 0 then
      conn.notify_error("no agent available")
      return
    end
    local current = session_agent(key) or conn.states[key] and conn.states[key].agent
    pick_agent(list, function(id)
      if not id then
        return
      end
      save_agent(id)
      if id == current then
        return
      end
      local function switch()
        conn.request(root, "dev/switch", sessions.params(key, { agent = id }), function(err, r)
          if not err and r and r.switched then
            switched(key, id)
          end
        end)
      end
      conn.request(root, "dev/switch", sessions.params(key, { agent = id, dry_run = true }), function(err, r)
        local h = not err and r and conn.val(r.handover)
        if err or not r then
          return
        end
        if not h then
          return switch()
        end
        local question = ("dev: switch to %s? %s"):format(agent_label(id), handover_text(h, conn.val(r.from), id))
        permission.select({ "yes", "no" }, { prompt = question, kind = "dev.confirm" }, function(choice)
          if choice == "yes" then
            switch()
          end
        end)
      end)
    end, current or picked or M.opts.agent or saved_agent())
  end)
end

--- Stops the daemon (to pick up a rebuilt binary) and restarts the `dev` clients `clients`.
local function restart_daemon(clients)
  local done = false
  local function restart_all()
    if done then
      return
    end
    done = true
    local roots = {}
    for _, c in ipairs(clients) do
      roots[c.root_dir] = vim.tbl_keys(c.attached_buffers)
      c:stop()
    end
    local deadline = vim.uv.now() + 3000
    local function start_when_stopped()
      local running = vim.tbl_filter(function(c)
        return not c:is_stopped()
      end, clients)
      if #running > 0 and vim.uv.now() < deadline then
        vim.defer_fn(start_when_stopped, 50)
        return
      end
      for _, c in ipairs(running) do
        c:stop(true)
      end
      for root, bufs in pairs(roots) do
        conn.ensure(root)
        for _, buf in ipairs(bufs) do
          if api.nvim_buf_is_valid(buf) then
            conn.ensure(root, buf)
          end
        end
      end
    end
    start_when_stopped()
  end
  -- The daemon may take dev-ls down with it before the answer arrives.
  clients[1]:request("dev/shutdown", {}, function()
    vim.schedule(restart_all)
  end)
  vim.defer_fn(restart_all, 2000)
end

--- Whether a `:DevRestart` waits for every agent to be idle.
local restart_waiting = false

local function wait_restart(on)
  restart_waiting = on
  input.restart_pending = on
  input.refresh()
end

--- Gives this editor's waiting prompts back to the input and restarts the daemon.
local function restart_now()
  local clients = vim.lsp.get_clients({ name = "dev" })
  wait_restart(false)
  for key in pairs(conn.states) do
    carried[key] = { agent = input.agent_name(key), text = input.settings(key) }
  end
  local n = reclaim()
  if n > 0 then
    vim.notify(("dev: %d prompt%s back in the input box"):format(n, n == 1 and " is" or "s are"))
  end
  if #clients == 0 then
    conn.ensure(conn.root())
    return
  end
  restart_daemon(clients)
end

--- Whether the `dev/roots` or `dev/top` entry (or session entry) `r` runs a turn or a
--- compaction, or has sends waiting.
local function at_work(r)
  return r.state == "working"
    or r.state == "waiting"
    or conn.val(r.compacting) == true
    or (tonumber(conn.val(r.queued)) or 0) > 0
end

--- The `dev/roots` or `dev/top` entries of `roots` of which a session is at work.
local function active(roots)
  return vim.tbl_filter(function(r)
    return at_work(r) or vim.iter(conn.val(r.sessions) or {}):any(at_work)
  end, roots)
end

conn.on_roots_changed = function(roots)
  require("dev.seen").roots(roots)
  local listed = {}
  for _, r in ipairs(roots) do
    listed[r.root] = true
  end
  local recounted = false
  for _, w in ipairs(require("dev.workspace").list() or {}) do
    if not listed[w.home] and require("dev.workspace").set_counts(w.home, {}) then
      recounted = true
    end
  end
  if recounted then
    require("dev.tree").refresh()
  end
  for key, st in pairs(conn.states) do
    local root = sessions.root_of(key)
    if not listed[root] then
      activity.live(key, {})
    end
    if key == root and st.review and not listed[root] then
      st.review, st.files = nil, nil
      review.refresh(root)
      vim.cmd.redrawstatus()
    end
  end
  require("dev.tree").sessions_moved()
  if restart_waiting and #active(roots) == 0 then
    vim.notify("dev: every agent is idle, restarting the daemon")
    restart_now()
  end
end

--- What the `dev/top` entries `roots` are doing, one line each (one per session at work for a
--- context with several), their subagents under them.
local function describe(roots)
  local lines = {}
  for _, r in ipairs(roots) do
    local where = vim.fn.fnamemodify(r.root, ":~")
    local list = conn.val(r.sessions)
    for _, s in ipairs(list and vim.tbl_filter(at_work, list) or { r }) do
      local doing = (conn.val(s.permission) or s.state == "waiting") and "waiting for permission"
        or conn.val(s.compacting) and "compacting"
        or conn.val(s.activity)
        or s.state
      local who = list and ("%s %s"):format(where, s.name) or where
      local line = ("%s: %s"):format(who, (tostring(doing):gsub("%s+", " ")))
      local queued = tonumber(conn.val(s.queued)) or 0
      if queued > 0 then
        line = ("%s · %d queued"):format(line, queued)
      end
      lines[#lines + 1] = line
      for _, a in ipairs(conn.val(s.subagents) or {}) do
        local what = conn.val(a.activity) or conn.val(a.task)
        lines[#lines + 1] = ("  ↳ %s%s"):format(a.name, what and " · " .. what:gsub("%s+", " ") or "")
      end
    end
  end
  return table.concat(lines, "\n")
end

--- Restarts the daemon (to pick up a rebuilt binary), which cuts the running turns and drops
--- the waiting sends: asks first while any agent is busy, unless `force`.
function M.restart(force)
  local clients = vim.lsp.get_clients({ name = "dev" })
  if force or #clients == 0 then
    return restart_now()
  end
  if restart_waiting then
    permission.select({ "restart now", "cancel the wait" }, {
      prompt = "dev: the restart waits for the agents to be idle",
      kind = "dev.restart",
    }, function(choice)
      if choice == "restart now" then
        restart_now()
      elseif choice == "cancel the wait" then
        wait_restart(false)
        vim.notify("dev: restart cancelled")
      end
    end)
    return
  end
  clients[1]:request("dev/top", {}, function(err, result)
    local busy = active(not err and result and conn.val(result.roots) or conn.roots)
    if #busy == 0 then
      return restart_now()
    end
    vim.notify("dev: busy agents\n" .. describe(busy))
    permission.select({ "restart now", "restart when idle", "cancel" }, {
      prompt = "dev: restarting cuts their turns",
      kind = "dev.restart",
    }, function(choice)
      if choice == "restart now" then
        restart_now()
      elseif choice == "restart when idle" then
        if #active(conn.roots) == 0 then
          return restart_now()
        end
        wait_restart(true)
        vim.notify("dev: the daemon restarts once every agent is idle")
      end
    end)
  end)
end

--- Short description of the current session of the current root for a statusline, after its
--- name but for `main`; empty without one.
function M.status()
  local root = conn.root()
  local key = sessions.current(root)
  local st = conn.states[key]
  local session = st and st.session
  local changes = review.indicator(root)
  if not session then
    return changes or ""
  end
  local agent = conn.agents[session.agent or ""]
  local name = agent and agent.name or session.agent or "agent"
  local state = session.state or "idle"
  if permission.pending(key) > 0 then
    state = "waiting for permission"
  end
  local text = named(key, name .. " " .. state)
  if #st.shells > 0 then
    text = ("%s · %d in background"):format(text, #st.shells)
  end
  return changes and ("%s · %s"):format(text, changes) or text
end

--- The header of the review hunk the cursor is on, for a status line; `""` off one.
function M.hunk()
  return review.header() or ""
end

function M.show_status()
  local root = conn.root()
  local st = conn.states[sessions.current(root)]
  local session = st and st.session
  if not session then
    vim.notify("dev: no session for " .. root)
    return
  end
  vim.notify(
    ("dev: %s (%d turns)%s"):format(M.status(), session.turns or 0, conn.get(root) and "" or ", client not running")
  )
end

local function commands()
  local cmd = api.nvim_create_user_command
  cmd("DevSend", function(o)
    M.send(o.args)
  end, { nargs = "?", desc = "dev: send edits since the agent's last turn" })
  cmd("DevAsk", function(o)
    M.ask(o.args)
  end, { nargs = "?", desc = "dev: send a prose prompt" })
  cmd("DevCancel", M.cancel, { desc = "dev: cancel the agent's turn" })
  cmd("DevUnqueue", M.unqueue, { desc = "dev: take the last queued prompt back into the input" })
  cmd("DevPermission", function()
    if not permission.ask() then
      vim.notify("dev: no permission is waiting")
    end
  end, { desc = "dev: show the permission prompt that is waiting again" })
  cmd("DevReset", function()
    M.reset()
  end, { desc = "dev: drop the session" })
  cmd("DevStatus", M.show_status, { desc = "dev: show the session state" })
  cmd("DevActivity", M.toggle, { desc = "dev: toggle the panel" })
  cmd("DevAgent", M.select_agent, { desc = "dev: choose the agent" })
  cmd("DevModel", M.model, { desc = "dev: choose the agent's model" })
  cmd("DevEffort", M.effort, { desc = "dev: choose the agent's effort" })
  cmd("DevMode", M.mode, { desc = "dev: choose the agent's permission mode" })
  cmd("DevApprovals", M.approvals, { desc = "dev: ask before the agent's actions, or accept them all" })
  cmd("DevRestart", function(o)
    M.restart(o.bang)
  end, { bang = true, desc = "dev: restart the daemon and the client, asking first while agents are busy" })
  cmd("DevPeer", function(o)
    if o.bang then
      require("dev.peers").leave()
    else
      require("dev.peers").pick()
    end
  end, { bang = true, desc = "dev: go to a workspace of another host's daemon; with !, back to the local one" })
  cmd("DevPeers", function()
    require("dev.peers").status()
  end, { desc = "dev: the other hosts' daemons this one knows, and whether each is reached" })
  cmd("DevPeerDelete", function()
    require("dev.peers").delete()
  end, { desc = "dev: delete a workspace of another host's daemon" })
  cmd("DevTakeover", function()
    require("dev.peers").takeover()
  end, { desc = "dev: take over a session of another host's daemon, as far as it is mirrored here" })
  cmd("DevMove", function()
    require("dev.peers").move()
  end, { desc = "dev: move the session shown to a workspace of another host's daemon" })
  cmd("DevArchives", function()
    require("dev.archives").pick(conn.root())
  end, { desc = "dev: the archived conversations of this host, to read or to go on from in a new session" })
  cmd("DevFiles", function()
    require("dev.files").pick()
  end, { desc = "dev: open a file of the peer's workspace the editor is in" })
  cmd("DevTop", top.toggle, { desc = "dev: what every agent is doing" })
  cmd("DevPlugins", function()
    require("dev.plugins").open()
  end, { desc = "dev: dev's plugins by harness: connect one, ask again later, read the config again" })
  cmd("DevAgents", agents.toggle, { desc = "dev: show or hide the sessions strip beside the conversation" })
  cmd("DevSession", function(o)
    local root = conn.root()
    if o.args == "" then
      return sessions.pick(root)
    end
    local known = vim.iter(sessions.list(root)):any(function(e)
      return e.name == o.args
    end)
    if not known then
      return conn.notify_error(("there is no session %s here"):format(o.args))
    end
    sessions.go(root, o.args)
  end, {
    nargs = "?",
    complete = function()
      return vim.tbl_map(function(e)
        return e.name
      end, sessions.list(conn.root()))
    end,
    desc = "dev: show session {name}, or pick a session to show, make, rename, close, reopen or retire",
  })
  cmd("DevSessionNew", function(o)
    local isolated = vim.tbl_contains(o.fargs, "++worktree")
    local name = vim.tbl_filter(function(a)
      return a ~= "++worktree"
    end, o.fargs)[1]
    sessions.new(conn.root(), { blank = o.bang, name = name, isolated = isolated })
  end, {
    nargs = "*",
    bang = true,
    complete = function()
      return { "++worktree" }
    end,
    desc = "dev: new session [name], a fork of the current one; with ! blank; ++worktree in its own worktree",
  })
  local function session_arg(o)
    return o.args ~= "" and o.args or sessions.current_name(conn.root())
  end
  local function complete_sessions()
    return vim.tbl_map(function(e)
      return e.name
    end, sessions.list(conn.root()))
  end
  cmd("DevSessionIsolate", function(o)
    sessions.isolate(conn.root(), session_arg(o))
  end, { nargs = "?", complete = complete_sessions, desc = "dev: move session [name] into its own worktree" })
  cmd("DevSessionLand", function(o)
    sessions.land(conn.root(), session_arg(o))
  end, {
    nargs = "?",
    complete = complete_sessions,
    desc = "dev: land the branch of isolated session [name] where it was made from",
  })
  cmd("DevRules", function()
    M.rules()
  end, { desc = "dev: the always-allow rules of this workspace: remove one, or clear them" })
  cmd("DevSessionNext", function()
    sessions.cycle(conn.root(), 1)
  end, { desc = "dev: show the next session" })
  cmd("DevSessionPrev", function()
    sessions.cycle(conn.root(), -1)
  end, { desc = "dev: show the previous session" })
  cmd("DevReviewTree", function()
    require("dev.tree").toggle()
  end, { desc = "dev: toggle the tree of the files of the review" })
  cmd("DevReviewNext", function(o)
    review.go(1, o.count)
  end, { count = 0, desc = "dev: next file to review, or file number {count}" })
  cmd("DevReviewPrev", function()
    review.go(-1)
  end, { desc = "dev: previous file to review" })
  cmd("DevReviewHunk", function(o)
    review.hunk(o.bang and -1 or 1)
  end, { bang = true, desc = "dev: next hunk of the file to review, with ! the previous one" })
  cmd("DevReviewDiff", function(o)
    review.toggle_diff(o.bang)
  end, { bang = true, desc = "dev: toggle the inline diff of the review hunk, or with ! of every hunk of the file" })
  cmd("DevDiff", function()
    require("dev.diff").toggle()
  end, { desc = "dev: toggle the whole diff of the file against the base of its review, inline" })
  cmd("DevReviewApprove", function(o)
    if o.range > 0 then
      review.approve(o.line1, o.line2)
    elseif o.bang then
      review.approve()
    else
      review.approve_file()
    end
  end, {
    bang = true,
    range = true,
    desc = "dev: approve the file, or with ! the review hunk under the cursor, or those of the range",
  })
  cmd("DevReviewApproveAll", review.approve_all, { desc = "dev: approve every change, once confirmed" })
  cmd("DevReviewList", review.list, { desc = "dev: pick a file to review" })
  cmd("DevReviewRestart", review.restart, { desc = "dev: number the files of the review again" })
  cmd("DevReviewOrigin", review.origin, { desc = "dev: the edit that made the review hunk, in the transcript" })
  cmd("DevReviewUnapprove", review.unapprove_file, { desc = "dev: take back the approval of the file" })
end

local function keymaps()
  local map = function(lhs, fn, desc)
    vim.keymap.set("n", lhs, fn, { desc = desc })
  end
  map("<leader>as", function()
    M.send()
  end, "dev: send sketch")
  map("<leader>aS", function()
    vim.ui.input({ prompt = "dev note: " }, function(note)
      if note then
        M.send(note)
      end
    end)
  end, "dev: send sketch with a note")
  vim.keymap.set({ "n", "x" }, "<leader>aa", function()
    M.ask()
  end, { desc = "dev: ask (selection or hunk attached)" })
  vim.keymap.set({ "n", "x" }, "<leader>ai", function()
    M.ask_in()
  end, { desc = "dev: add selection or hunk to a session's prompt" })
  map("<leader>an", function()
    sessions.create(conn.root())
  end, "dev: new session (fork)")
  map("<leader>aN", function()
    sessions.new_with_agent(conn.root())
  end, "dev: new session, choose agent")
  map("<leader>ab", function()
    sessions.pick(conn.root())
  end, "dev: sessions")
  map("<leader>a]", function()
    sessions.cycle(conn.root(), 1)
  end, "dev: next session")
  map("<leader>a[", function()
    sessions.cycle(conn.root(), -1)
  end, "dev: previous session")
  map("<leader>ac", M.cancel, "dev: cancel the turn")
  map("<leader>au", M.unqueue, "dev: unqueue the last prompt")
  map("<leader>ap", "<Cmd>DevPermission<CR>", "dev: answer the permission")
  map("<leader>am", M.model, "dev: model")
  map("<leader>ae", M.effort, "dev: effort")
  map("<leader>aM", M.mode, "dev: permission mode")
  map("<leader>aA", M.select_agent, "dev: switch agent")
  map("<leader>n", function()
    review.go(1, vim.v.count)
  end, "dev: next file to review")
  map("<leader>N", function()
    review.go(-1)
  end, "dev: previous file to review")
  map("<leader>ah", function()
    review.hunk(1)
  end, "dev: next review hunk")
  map("<leader>aH", function()
    review.hunk(-1)
  end, "dev: previous review hunk")
  map("<leader>at", top.toggle, "dev: all agents (top)")
  map("<leader>ag", agents.toggle, "dev: sessions strip")
  map("<leader>af", function()
    require("dev.tree").toggle()
  end, "dev: review tree")
  map("<leader>ad", function()
    review.toggle_diff()
  end, "dev: inline diff of the hunk")
  map("<leader>aD", function()
    require("dev.diff").toggle()
  end, "dev: whole diff of the file, inline")
  map("<leader>ay", review.approve_file, "dev: approve the file")
  map("<leader>aY", function()
    review.approve()
  end, "dev: approve the hunk")
  vim.keymap.set("x", "<leader>aY", function()
    local first, last = vim.fn.line("v"), vim.fn.line(".")
    vim.cmd("normal! \27")
    review.approve(math.min(first, last), math.max(first, last))
  end, { desc = "dev: approve the selected hunks" })
  map("<leader>ax", review.unapprove_file, "dev: take back the file's approval")
  map("<leader>al", review.list, "dev: files to review")
  map("<leader>aj", review.origin, "dev: origin of the hunk")
end

--- Labels the `<leader>a` prefix in which-key, when it is installed.
function M.which_key()
  local ok, wk = pcall(require, "which-key")
  if ok and type(wk) == "table" and wk.add then
    wk.add({ { "<leader>a", group = "dev", mode = { "n", "x" } } })
  end
end

--- `M.which_key` once the UI is up: a plugin manager may load which-key late.
local function key_group()
  local add = M.which_key
  if vim.v.vim_did_enter == 1 then
    return vim.schedule(add)
  end
  api.nvim_create_autocmd("UIEnter", {
    once = true,
    callback = function()
      vim.schedule(add)
    end,
  })
end

--- The `statusLine` command and refresh interval from Claude Code's user settings, if any.
local function claude_statusline()
  local dir = vim.env.CLAUDE_CONFIG_DIR or vim.fs.joinpath(vim.uv.os_homedir(), ".claude")
  local f = io.open(vim.fs.joinpath(dir, "settings.json"), "r")
  if not f then
    return nil
  end
  local ok, settings = pcall(vim.json.decode, f:read("*a"), { luanil = { object = true } })
  f:close()
  local line = ok and type(settings) == "table" and settings.statusLine
  if type(line) == "table" and line.type == "command" and type(line.command) == "string" then
    return line.command, tonumber(line.refreshInterval)
  end
end

--- The harness the session `key` runs, or the one its next prompt goes to.
local function harness(key)
  return current_agent(key) or picked or M.opts.agent or saved_agent()
end

--- What the status command of the session `root` shows is told on stdin: Claude Code's
--- `statusLine` shape, with dev's own under `dev`.
local function status_context(root)
  local key = sessions.current(root)
  local st = conn.state(key)
  local id = harness(key)
  local agent = id and conn.agents[id]
  local entry = sessions.entry(key) or {}
  local option = config_option(key, "model", "model")
  local model_name, effort, mode = model_effort(key)
  local model
  if option then
    model = { id = option.value, display_name = chosen(option) or option.value }
  elseif model_name then
    model = { id = model_name, display_name = model_name }
  elseif id then
    model = { id = id, display_name = agent and agent.name or id }
  end
  local cwd = conn.val(entry.cwd) or require("dev.workspace").focus(root)
  local w = require("dev.workspace").get(root)
  local usage = st.usage
    and { used = conn.val(st.usage.used), size = conn.val(st.usage.size), cost = conn.val(st.usage.cost) }
  return {
    hook_event_name = "Status",
    cwd = cwd,
    workspace = { current_dir = cwd, project_dir = root },
    model = model,
    dev = {
      agent = id and { id = id, name = agent and agent.name or id } or nil,
      session = { name = sessions.name_of(key), id = sessions.id(key) or conn.val(entry.id) },
      workspace = { name = w and w.name or vim.fs.basename(root), home = root },
      tree = cwd,
      effort = effort,
      mode = mode,
      usage = usage,
      state = sessions.state(key),
    },
  }
end

M.status_context = status_context

local STATUS_KEYS = { command = true, interval = true }

--- The status pane setting `opt` (see `defaults.statusline`) as a function of the session's
--- harness: its command and interval, nil for no pane. A harness given no command of its own
--- gets the `statusline` commands of the daemon's plugins, else, when none declares one,
--- Claude Code's `statusLine`; none while the daemon's answer is awaited.
local function status_resolver(opt)
  local claude, claude_interval = claude_statusline()
  local function fallback()
    local lines = require("dev.plugins").statuslines()
    if lines == nil then
      return nil
    elseif #lines > 0 then
      return lines
    end
    return claude, claude_interval
  end
  local function entry(e)
    if e == false then
      return nil
    end
    e = e or {}
    if e.command then
      return e.command, e.interval or claude_interval or 1
    end
    local command, interval = fallback()
    if command then
      return command, e.interval or interval or 1
    end
  end
  local per = {}
  local default
  if opt == nil or vim.iter(opt):all(function(k)
    return STATUS_KEYS[k]
  end) then
    default = opt
  else
    for k, v in pairs(opt) do
      per[k] = v
    end
    default = per.default
  end
  return function(root)
    local id = harness(sessions.current(root))
    if id and per[id] ~= nil then
      return entry(per[id])
    end
    return entry(default)
  end
end
M.status_resolver = status_resolver

--- In an editor reached over ssh, a link of the web is opened where the user is: the daemon
--- tells the daemons that follow it, and each opens it on its own screen. This host has none
--- to open it on. Anything else, and any link when no daemon answers, is opened as before.
function M.open_remotely()
  local open = vim.ui.open
  vim.ui.open = function(path, opt)
    local client = vim.lsp.get_clients({ name = "dev" })[1]
    if not (client and type(path) == "string" and path:match("^https?://%S+$")) then
      return open(path, opt)
    end
    -- Where the ssh session comes from: the link opens there, not wherever a daemon follows.
    local from = (vim.env.SSH_CONNECTION or ""):match("^%S+")
    client:request("dev/open", { url = path, from = from }, function(err, res)
      if err then
        vim.notify("dev: " .. (err.message or vim.inspect(err)), vim.log.levels.WARN)
      elseif (tonumber(res and conn.val(res.opened)) or 0) > 0 then
        vim.notify("dev: opened where you are: " .. path)
      else
        vim.notify(
          ("dev: no dev daemon follows this host from %s, where you are: nothing opened %s"):format(from or "?", path),
          vim.log.levels.WARN
        )
      end
    end)
  end
end

function M.setup(opts)
  M.opts = vim.tbl_deep_extend("force", vim.deepcopy(defaults), opts or {})
  require("dev.tabs")
  if vim.env.SSH_CONNECTION then
    M.open_remotely()
  end
  panel.opts.height = M.opts.height
  review.opts.header = M.opts.hunk_header
  agents.opts.width = M.opts.strip.width
  if M.opts.statusline ~= false then
    statusline.opts = {
      interval = 1,
      resolve = status_resolver(M.opts.statusline),
      context = status_context,
    }
  end
  vim.o.autoread = true
  local function highlights()
    activity.highlights()
    input.highlights()
    review.highlights()
    top.highlights()
    agents.highlights()
    require("dev.plugins").highlights()
    require("dev.tree").highlights()
    if package.loaded["dev.landing"] then
      require("dev.landing").highlights()
    end
  end
  highlights()
  local group = api.nvim_create_augroup("dev", { clear = true })
  api.nvim_create_autocmd("ColorScheme", { group = group, callback = highlights })
  require("dev.files").setup()
  require("dev.lsp").setup()
  api.nvim_create_autocmd("VimLeavePre", { group = group, callback = input.save_drafts })
  -- At UIEnter, as other start screens: by then stdin is read and a session restored.
  if M.opts.landing and vim.v.vim_did_enter == 0 and vim.fn.argc(-1) == 0 then
    api.nvim_create_autocmd("UIEnter", {
      group = group,
      once = true,
      callback = function()
        require("dev.landing").start()
      end,
    })
  end
  review.setup(group)
  panel.setup(group)
  agents.setup(group)
  require("dev.pr").setup(group)
  conn.setup(M.opts.cmd)
  commands()
  if M.opts.keys then
    keymaps()
    key_group()
  end
end

return M
