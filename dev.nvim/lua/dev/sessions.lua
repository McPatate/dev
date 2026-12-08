local api = vim.api
local conn = require("dev.client")

--- The sessions of each context: `main`, which always exists, and those the user makes. One
--- of them is the current one, which the panel shows; the others go on in the background.
---
--- The plugin keys everything that belongs to one conversation (its view, input, draft,
--- state, permissions) by a conversation key: the root itself for `main`, so that a context
--- with only `main` is keyed as before sessions, and for the others a key made once per
--- session and kept across renames.
local M = {}

M.MAIN = "main"

--- By root: `{ list, current, supported?, keys, ids, subscribed, attention }`. `list` holds the
--- session entries as the daemon last told them (`main` first); `supported` is false for a
--- daemon without sessions, nil until known; `keys` maps names to conversation keys, `ids` the
--- daemon's stable session ids (kept across renames) to them;
--- `subscribed` the keys this editor subscribed to; `attention` what a session the user is
--- not looking at has for them, by name (`"done"`).
---@type table<string, table>
local ctx = {}

--- The root, name and id (once the daemon told it) of each conversation key but `main`'s.
---@type table<string, { root: string, name: string, id: string? }>
local info = {}

local made = 0

local function of(root)
  local c = ctx[root]
  if not c then
    c = { list = {}, current = M.MAIN, keys = {}, ids = {}, subscribed = {}, attention = {} }
    ctx[root] = c
  end
  return c
end

--- The conversation key of session `name` (`main` when nil) of `root`.
function M.key(root, name)
  if name == nil or name == vim.NIL or name == M.MAIN then
    return root
  end
  local c = of(root)
  local key = c.keys[name]
  if not key then
    made = made + 1
    key = ("%s\t%d"):format(root, made)
    c.keys[name] = key
    info[key] = { root = root, name = name }
  end
  return key
end

--- The root and session name of conversation key `key`; no name for a deleted session's.
function M.split(key)
  local i = info[key]
  if i then
    return i.root, i.name
  end
  local root = key:match("^(.*)\t%d+$")
  if root then
    return root, nil
  end
  return key, M.MAIN
end

--- Whether the session of `key` was not deleted.
function M.alive(key)
  return select(2, M.split(key)) ~= nil
end

function M.root_of(key)
  return (M.split(key))
end

function M.name_of(key)
  return select(2, M.split(key))
end

--- The key of the current session of `root`.
function M.current(root)
  return M.key(root, ctx[root] and ctx[root].current)
end

function M.current_name(root)
  return ctx[root] and ctx[root].current or M.MAIN
end

function M.is_current(key)
  local root, name = M.split(key)
  return M.current_name(root) == name
end

--- `t` with the root and, but for `main`, the session of `key`: the params of a request
--- about that conversation. An older daemon gets the same params as before sessions.
function M.params(key, t)
  local root, name = M.split(key)
  t.root = root
  if name ~= M.MAIN then
    -- A deleted session's: the daemon refuses it.
    t.session = name or ""
  end
  return t
end

--- The daemon's stable id of the session of `key`, if it told one: a request naming it by its
--- id reaches it after a rename this editor did not hear.
function M.id(key)
  local i = info[key]
  return i and i.id
end

--- Whether the daemon of `root` has sessions: nil until its first subscribe answered.
function M.supported(root)
  return ctx[root] and ctx[root].supported
end

--- The sessions of `root` as last told, `main` first; `main` alone while none were told.
function M.list(root)
  local list = ctx[root] and ctx[root].list or {}
  if #list == 0 then
    return { { name = M.MAIN, state = "idle" } }
  end
  return list
end

--- The list entry of `key`, if told.
function M.entry(key)
  local root, name = M.split(key)
  for _, e in ipairs(ctx[root] and ctx[root].list or {}) do
    if e.name == name then
      return e
    end
  end
end

--- Whether `root` has sessions besides `main`.
function M.several(root)
  return #(ctx[root] and ctx[root].list or {}) > 1
end

--- The keys of the sessions of `root` this editor subscribed to.
function M.subscribed(root)
  local out = { root }
  for key in pairs(ctx[root] and ctx[root].subscribed or {}) do
    if key ~= root then
      out[#out + 1] = key
    end
  end
  return out
end

function M.is_subscribed(key)
  local c = ctx[M.root_of(key)]
  return c ~= nil and c.subscribed[key] == true
end

function M.set_subscribed(key, on)
  of(M.root_of(key)).subscribed[key] = on or nil
end

--- What session `key` is doing: `working`, `waiting` (a permission request), `compacting`,
--- `idle` or `closed`; live from its updates when subscribed, else from the list.
function M.state(key)
  local e = M.entry(key)
  if e and e.state == "closed" then
    return "closed"
  end
  if require("dev.permission").pending(key) > 0 then
    return "waiting"
  end
  local st = conn.states[key]
  if st and (M.is_subscribed(key) or not e) then
    if st.compacting then
      return "compacting"
    end
    return st.session and st.session.state == "working" and "working" or "idle"
  end
  local state = e and conn.val(e.state) or "idle"
  if state ~= "waiting" and e and conn.val(e.compacting) == true then
    return "compacting"
  end
  return state
end

local function busy(state)
  return state == "working" or state == "waiting" or state == "compacting"
end
M.at_work = busy

--- Whether a turn or a compaction runs in a session of `root`.
function M.busy(root)
  for _, e in ipairs(M.list(root)) do
    if busy(M.state(M.key(root, e.name))) then
      return true
    end
  end
  return false
end

--- What the sessions of `root` the user is not looking at have for them: `{ name, what }[]`,
--- `what` being `waiting` (a permission request) or `done` (a turn ended unseen).
function M.attention(root)
  local c = ctx[root]
  if not c then
    return {}
  end
  local out = {}
  for _, e in ipairs(M.list(root)) do
    if e.name ~= c.current then
      local state = M.state(M.key(root, e.name))
      if state == "waiting" then
        out[#out + 1] = { name = e.name, what = "waiting" }
      elseif c.attention[e.name] and not busy(state) then
        out[#out + 1] = { name = e.name, what = c.attention[e.name] }
      end
    end
  end
  return out
end

--- Marks that a turn of `key` ended while the user looked at another session.
function M.turn_ended(key)
  if not M.is_current(key) then
    local root, name = M.split(key)
    of(root).attention[name] = "done"
  end
end

local function redraw(root)
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
  if root then
    require("dev.statusline").update(root)
  end
end

--- Keeps the subagents of the session entries in the states and the views of the sessions
--- this editor subscribed to; `main`'s come with `dev/roots` and its updates.
local function subagents_of(root, list)
  local activity = require("dev.activity")
  for _, e in ipairs(list) do
    local key = e.name ~= M.MAIN and of(root).keys[e.name]
    if key and conn.states[key] then
      local st = conn.states[key]
      st.subagents = conn.val(e.subagents) or {}
      st.compacting = conn.val(e.compacting) == true
      local live = {}
      for _, a in ipairs(st.subagents) do
        local label = conn.val(a.task) and ("%s · %s"):format(a.name, a.task)
        activity.subagent(key, a.id, label)
        live[a.id] = true
      end
      activity.live(key, live)
    end
  end
end

local renamed

--- Follows the sessions by their ids: one known under another name was renamed.
local function follow_ids(root, list)
  local c = of(root)
  for _, e in ipairs(list) do
    local id = conn.val(e.id)
    if id and e.name ~= M.MAIN then
      local key = c.ids[id]
      if key and info[key] and info[key].name ~= e.name then
        renamed(root, info[key].name, e.name)
      elseif not key and c.keys[e.name] then
        key = c.keys[e.name]
        c.ids[id], info[key].id = key, id
      end
    end
  end
end

--- Takes the sessions of `root` as the daemon tells them; a turn that ended in a session the
--- user does not look at, nor gets the updates of, is marked for them.
function M.set_list(root, list)
  list = conn.val(list)
  if type(list) ~= "table" then
    return
  end
  local c = of(root)
  c.supported = true
  follow_ids(root, list)
  local before = {}
  for _, e in ipairs(c.list) do
    before[e.name] = conn.val(e.state)
  end
  for _, e in ipairs(list) do
    local was, now = before[e.name], conn.val(e.state)
    if
      e.name ~= c.current
      and (was == "working" or was == "waiting")
      and now == "idle"
      and not M.is_subscribed(M.key(root, e.name))
    then
      c.attention[e.name] = "done"
    end
  end
  c.list = list
  subagents_of(root, list)
end

--- A daemon without sessions: its contexts have `main` alone.
function M.unsupported(root)
  local c = of(root)
  c.supported = false
  c.list = {}
end

--- Shows session `name` of `root` in the panel, which opens in the current tabpage when
--- closed; subscribes to it the first time it is looked at. `done()` runs once its view holds
--- its conversation.
function M.switch(root, name, done)
  local c = of(root)
  local key = M.key(root, name)
  c.current = name
  c.attention[name] = nil
  if not c.subscribed[key] then
    conn.subscribe(key, done)
    done = nil
  end
  local panel = require("dev.panel")
  panel.sync(root)
  if not panel.is_open(root) then
    conn.ensure(root)
    panel.open(root)
  end
  require("dev.input").hint(key)
  require("dev.permission").retry()
  redraw(root)
  if done then
    done()
  end
end

--- Forgets session `key`, deleted: its view goes, its unsent text goes to the input of `main`;
--- the panel showing it falls back to `main`, which one line says.
local function forget(key)
  local root, name = M.split(key)
  local c = ctx[root]
  if not (c and c.keys[name] == key) then
    return
  end
  local shown = c.current == name
  c.keys[name], c.subscribed[key], c.attention[name] = nil, nil, nil
  if info[key].id then
    c.ids[info[key].id] = nil
  end
  require("dev.permission").forget(key)
  if shown then
    -- Before its buffers go: the panel's windows keep theirs.
    c.current = M.MAIN
    require("dev.panel").sync(root)
  end
  local input = require("dev.input")
  local draft = input.take(key)
  require("dev.activity").drop(key)
  conn.states[key] = nil
  info[key] = nil
  if draft then
    input.append(root, vim.split(draft, "\n", { plain = true }))
  end
  if shown then
    require("dev.permission").retry()
  end
  if shown or draft then
    local text = shown and ("dev: session %s was deleted, back to main"):format(name)
      or ("dev: session %s was deleted"):format(name)
    vim.notify(draft and text .. "; its unsent text is in main's input" or text)
  end
  redraw(root)
end
M.forget = forget

--- Follows the rename of session `from` of `root` to `to`: its key stays, its draft and
--- buffers take the new name.
function renamed(root, from, to)
  local c = ctx[root]
  local key = c and c.keys[from]
  if not key or from == to then
    return
  end
  local old = M.draft_id(key)
  c.keys[from], c.keys[to] = nil, key
  info[key].name = to
  if c.current == from then
    c.current = to
  end
  c.attention[to], c.attention[from] = c.attention[from], nil
  require("dev.history").move_draft(old, M.draft_id(key))
  for _, b in ipairs(api.nvim_list_bufs()) do
    if vim.b[b].dev_conv == key then
      local was = api.nvim_buf_get_name(b)
      local prefix = was:match("^(dev://%a+)")
      if prefix and pcall(api.nvim_buf_set_name, b, M.bufname(prefix, key)) then
        -- A rename leaves a buffer of the old name behind.
        require("dev.activity").free_name(was, b)
      end
    end
  end
  redraw(root)
end

--- `dev/sessions/changed`: the sessions of a context, with what happened to one of them.
function M.changed(params)
  local root = params.root
  local event = conn.val(params.event)
  if event and event.kind == "renamed" then
    renamed(root, event.from, event.session)
  end
  M.set_list(root, params.sessions)
  if event and event.kind == "deleted" then
    local key = ctx[root] and ctx[root].keys[event.session]
    if key then
      forget(key)
    end
  end
  -- The settings of a session come with its entry until its agent tells them.
  require("dev.input").hint(M.current(root))
  redraw(root)
end

--- The subscribe of `key` failed: the session is gone (deleted or renamed while this editor
--- did not hear it).
function M.lost(key)
  forget(key)
end

--- The id the draft and the prompt history of `key` are stored under.
function M.draft_id(key)
  local root, name = M.split(key)
  return name == M.MAIN and root or ("%s@%s"):format(root, name)
end

--- The name of the buffer `prefix` of `key`: `dev://activity/path/to/root#oak`.
function M.bufname(prefix, key)
  local root, name = M.split(key)
  return name == M.MAIN and prefix .. root or ("%s%s#%s"):format(prefix, root, name)
end

-- User actions.

local function notify(msg, level)
  vim.notify("dev: " .. msg, level)
end

--- Whether the daemon of `root` can do sessions; says so when it cannot.
local function can(root)
  if M.supported(root) == false then
    notify("this daemon has no sessions: update it and :DevRestart")
    return false
  end
  return true
end

local function request(root, method, params, cb)
  params.root = root
  conn.request(root, method, params, function(err, result)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        M.unsupported(root)
        notify("this daemon has no sessions: update it and :DevRestart", vim.log.levels.WARN)
      else
        conn.notify_error(message)
      end
      return
    end
    cb(result)
  end, true)
end

--- Picks one of `items`, with fzf-lua when installed, else `vim.ui.select`: `opts` as
--- `vim.ui.select`'s, `prompt` ending in `> `.
function M.choose(items, opts, cb)
  local permission = require("dev.permission")
  local ok, fzf = pcall(require, "fzf-lua")
  if not (ok and type(fzf) == "table" and fzf.fzf_exec) then
    return permission.select(items, opts, cb)
  end
  local lines, picked = {}, {}
  for i, item in ipairs(items) do
    lines[i] = ("%d %s"):format(i, opts.format_item and opts.format_item(item) or tostring(item))
    picked[lines[i]] = item
  end
  local closed = permission.displace()
  local chosen
  fzf.fzf_exec(lines, {
    prompt = opts.prompt,
    fzf_opts = { ["--with-nth"] = "2..", ["--tiebreak"] = "index", ["--multi"] = false },
    actions = {
      default = function(selected)
        chosen = selected and picked[selected[1]]
      end,
    },
    fn_selected = vim.schedule_wrap(function(selected, o)
      fzf.actions.act(selected, o)
      cb(chosen)
      closed(true)
    end),
  })
end

local function confirm(question, cb)
  require("dev.permission").select({ "yes", "no" }, { prompt = question, kind = "dev.confirm" }, function(choice)
    if choice == "yes" then
      cb()
    end
  end)
end

--- Makes a session of the context `root` (a fork of the current one, or `blank`), with `agent`
--- when given, and shows it.
function M.create(root, opts)
  if not can(root) then
    return
  end
  opts = opts or {}
  local params = { mode = opts.blank and "blank" or "fork", agent = opts.agent, name = opts.name }
  if not opts.blank and M.current_name(root) ~= M.MAIN then
    params.source = M.current_name(root)
  end
  request(root, "dev/session/create", params, function(entry)
    local c = of(root)
    if not vim.iter(c.list):any(function(e)
      return e.name == entry.name
    end) then
      if #c.list == 0 then
        c.list[1] = { name = M.MAIN, state = "idle" }
      end
      c.list[#c.list + 1] = entry
    end
    M.switch(root, entry.name)
  end)
end

--- Shows the next open session of `root` (`step` = 1) or the previous one (-1).
function M.cycle(root, step)
  local open = vim.tbl_filter(function(e)
    return e.state ~= "closed" or e.name == M.current_name(root)
  end, M.list(root))
  if #open < 2 then
    return notify("no other session here: <leader>an makes one")
  end
  local at = 1
  for i, e in ipairs(open) do
    if e.name == M.current_name(root) then
      at = i
    end
  end
  M.switch(root, open[(at - 1 + step) % #open + 1].name)
end

--- Shows session `name` of `root`, opening it again first when it is closed; then `done()`.
function M.go(root, name, done)
  local key = M.key(root, name)
  if M.state(key) == "closed" then
    return request(root, "dev/session/open", { session = name }, function(entry)
      M.set_entry(root, entry)
      M.switch(root, name, done)
    end)
  end
  M.switch(root, name, done)
end

--- Replaces the entry of the session `entry` names in the list of `root`.
function M.set_entry(root, entry)
  for i, e in ipairs(of(root).list) do
    if e.name == entry.name then
      of(root).list[i] = entry
    end
  end
end

function M.rename(root, name)
  vim.ui.input({ prompt = ("dev: rename %s to> "):format(name), default = name }, function(to)
    to = to and vim.trim(to)
    if not to or to == "" or to == name then
      return
    end
    request(root, "dev/session/rename", { session = name, name = to }, function()
      renamed(root, name, to)
    end)
  end)
end

function M.close(root, name)
  local key = M.key(root, name)
  local function close(force)
    request(root, "dev/session/close", { session = name, force = force or nil }, function()
      local e = M.entry(key)
      if e then
        e.state = "closed"
      end
      redraw(root)
    end)
  end
  if busy(M.state(key)) then
    return confirm(("dev: %s is at work: close it and cut its turn?"):format(name), function()
      close(true)
    end)
  end
  close(false)
end

function M.delete(root, name)
  local key = M.key(root, name)
  local working = busy(M.state(key))
  local question = ("dev: delete session %s? its conversation is removed%s"):format(
    name,
    working and ", its running turn cut" or ""
  )
  confirm(question, function()
    request(root, "dev/session/delete", { session = name, confirm = true, force = working or nil }, function()
      forget(key)
    end)
  end)
end

local MARKS = { working = "●", waiting = "?", compacting = "◇", idle = "○", closed = "◌" }

--- A session for a picker: its state mark, its name, and what it does.
function M.describe(root, e)
  local key = M.key(root, e.name)
  local state = M.state(key)
  local current = e.name == M.current_name(root)
  local what = state == "waiting" and "waiting for permission" or state
  if ctx[root] and ctx[root].attention[e.name] and not busy(state) then
    what = "done"
  end
  return ("%s %s %s  %s"):format(current and "▸" or " ", MARKS[state] or "○", e.name, what)
end

--- Asks which session of `root` to act on, the current one marked; `cb(name)`.
function M.pick_session(root, prompt, cb, filter)
  local list = vim.tbl_filter(filter or function()
    return true
  end, M.list(root))
  if #list == 0 then
    return notify("no session to choose from")
  end
  M.choose(list, {
    prompt = prompt,
    kind = "dev.session",
    format_item = function(e)
      return M.describe(root, e)
    end,
  }, function(e)
    if e then
      cb(e.name)
    end
  end)
end

--- Asks what to do with session `name` of `root`: rename, close or reopen, delete.
local function manage(root, name)
  local closed = M.state(M.key(root, name)) == "closed"
  local actions = {
    { "rename", M.rename },
    closed and { "reopen", M.go } or { "close", M.close },
    { "delete", M.delete },
  }
  M.choose(actions, {
    prompt = ("dev session %s> "):format(name),
    kind = "dev.session.action",
    format_item = function(a)
      return ("%s %s"):format(a[1], name)
    end,
  }, function(a)
    if a then
      a[2](root, name)
    end
  end)
end

--- The session picker of `root`: a session to show (a closed one opens again), a new one, or
--- one to rename, close, reopen or delete.
function M.pick(root)
  if not can(root) then
    return
  end
  local items = {}
  for _, e in ipairs(M.list(root)) do
    items[#items + 1] = { session = e }
  end
  local from = M.current_name(root)
  vim.list_extend(items, {
    { new = "fork", text = ("+ new session, a fork of %s"):format(from) },
    { new = "blank", text = "+ new blank session" },
    { new = "agent", text = "+ new session with another agent…" },
  })
  if M.several(root) then
    items[#items + 1] = { manage = true, text = "  rename, close, reopen or delete a session…" }
  end
  M.choose(items, {
    prompt = "dev session> ",
    kind = "dev.session",
    format_item = function(item)
      return item.session and M.describe(root, item.session) or item.text
    end,
  }, function(item)
    if not item then
      return
    elseif item.session then
      M.go(root, item.session.name)
    elseif item.new == "agent" then
      M.new_with_agent(root)
    elseif item.new then
      M.create(root, { blank = item.new == "blank" })
    elseif item.manage then
      M.pick_session(root, "dev session to change> ", function(name)
        manage(root, name)
      end, function(e)
        return e.name ~= M.MAIN
      end)
    end
  end)
end

--- Asks how to make a session of `root`: a fork or blank, with the current agent or another.
function M.new_with_agent(root)
  if not can(root) then
    return
  end
  require("dev").pick_agent_for(root, function(agent)
    M.choose({ "fork", "blank" }, {
      prompt = "dev new session> ",
      kind = "dev.session.mode",
      format_item = function(mode)
        return mode == "fork" and ("a fork of %s"):format(M.current_name(root)) or "blank"
      end,
    }, function(mode)
      if mode then
        M.create(root, { blank = mode == "blank", agent = agent })
      end
    end)
  end)
end

return M
