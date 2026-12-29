local M = {}

-- Requests are prompted one at a time: `vim.ui.select` UIs do not stack well. `queue` holds the
-- waiting requests in the order they are asked; a dismissed one goes to its end and is asked
-- again only by `M.ask`, so that `:DevPermission` reaches each waiting request in turn. Only
-- the requests of the session the panel shows are prompted for; those of the other sessions
-- of its context wait until the user goes there. A request is keyed by its conversation
-- (`p.key`, see `dev.sessions`).
local queue = {}
local active
-- Whether the prompt of `active` is open: it waits for the user to pause otherwise.
local shown = false
-- dev's own questions put off until no request waits to be asked, none of dev's questions is
-- open and the user paused (see `M.later`), in the order they came.
local later = {}
-- How many of dev's own questions (`M.select`) are open.
local asking = 0

local function same(a, b)
  return a and a.key == b.key and a.id == b.id
end

local function current(p)
  return require("dev.sessions").is_current(p.key)
end

--- The requests waiting for an answer, the one being asked first.
local function waiting()
  return active and { active, unpack(queue) } or queue
end

--- Whether request `p` waits for the user to ask for it: dismissed, or no prompt is open.
local function unprompted(p)
  return p.dismissed or not shown
end

local key

--- The keys that ask a waiting request again, as the user would write them; looked up again
--- whenever the waiting requests change.
function M.key()
  if key then
    return key
  end
  key = ":DevPermission"
  local leader = vim.g.mapleader or "\\"
  for _, m in ipairs(vim.api.nvim_get_keymap("n")) do
    if m.rhs and m.rhs:find("DevPermission", 1, true) then
      local lhs = m.lhs
      if leader ~= "" and vim.startswith(lhs, leader) then
        key = "<leader>" .. vim.fn.keytrans(lhs:sub(#leader + 1))
      else
        key = vim.fn.keytrans(lhs)
      end
      break
    end
  end
  return key
end

--- Shows on the line of every waiting request whether it waits for the user to ask for it.
local function sync()
  key = nil
  for _, p in ipairs(waiting()) do
    local hint = unprompted(p)
    if p.hinted ~= hint then
      p.hinted = hint
      require("dev.activity").permission_hint(p.key, p.id, hint and M.key())
    end
  end
  require("dev.input").refresh()
  vim.cmd.redrawstatus()
end

local ask

-- Rank and label of the ACP option kinds; another kind ranks between allows and rejections.
local KINDS = {
  allow_once = { 1, "allow once" },
  allow_always = { 2, "always allow" },
  reject_once = { 4, "reject" },
  reject_always = { 5, "always reject" },
}

--- The options of a request in the order they are offered: allow once, always allow, rejections
--- last; the agent's order otherwise.
local function ordered(options)
  local list, rank = {}, {}
  for i, o in ipairs(options or {}) do
    list[i] = o
    rank[o] = (KINDS[o.kind] or { 3 })[1] * 1e6 + i
  end
  table.sort(list, function(a, b)
    return rank[a] < rank[b]
  end)
  return list
end

-- Names that say no more than their kind.
local BARE = {
  [""] = true,
  allow = true,
  ["allow once"] = true,
  ["always allow"] = true,
  ["allow always"] = true,
  reject = true,
  ["reject once"] = true,
  ["always reject"] = true,
  ["reject always"] = true,
  deny = true,
}

--- The daemon's own "always allow" (`dev:always`), told from an agent's: it covers this exact
--- command or file alone, in this workspace, for this agent.
local function rule_label(o)
  local rule = o.dev_rule ~= vim.NIL and o.dev_rule or {}
  local what = rule.command and "this exact command"
    or rule.path and "this exact file"
    or rule.tool and ("every %s call"):format(rule.tool)
    or "this exact call"
  return ("always allow %s (dev rule)"):format(what)
end

--- An option as offered: its kind, then what the agent's name adds to it (Claude's
--- "Yes, and don't ask again for git commands" is "always allow  don't ask again for git commands").
local function label(o)
  if o.id == "dev:always" then
    return rule_label(o)
  elseif o.id == "dev:open" then
    return "open the link     in the browser, then answer here"
  end
  local kind = KINDS[o.kind]
  local name = vim.trim(o.name or "")
  if not kind then
    return name
  end
  local rest = name:gsub("^[Yy]es%f[%A],?%s*", ""):gsub("^[Nn]o%f[%A],?%s*", ""):gsub("^and%s+", "")
  return BARE[rest:lower()] and kind[2] or ("%-12s  %s"):format(kind[2], rest)
end
M.label = label

--- `line` cut into lines of at most `width` cells, at a space when there is one late enough.
local function wrap(line, width, out)
  local chars = vim.fn.split(line, "\\zs")
  local start, cells, space = 1, 0, nil
  for i, c in ipairs(chars) do
    local w = vim.api.nvim_strwidth(c)
    if cells + w > width then
      local stop = (space and space - start >= width / 2) and space or i - 1
      out[#out + 1] = table.concat(chars, "", start, stop):gsub("%s+$", "")
      start, space = stop + 1, nil
      cells = vim.api.nvim_strwidth(table.concat(chars, "", start, i - 1))
    end
    cells = cells + w
    if c == " " then
      space = i
    end
  end
  out[#out + 1] = table.concat(chars, "", start)
  return out
end

local function val(x)
  return x ~= vim.NIL and x or nil
end

--- The link request `p` asks the user to open (an MCP server's sign-in page, as Codex's adapter
--- passes it on), if it is one a browser opens.
local function link(p)
  local input = val(p.input)
  local url = type(input) == "table" and val(input.url)
  return type(url) == "string" and url:match("^https?://%S+$") and url or nil
end
M.link = link

--- The first line of `text`, its spaces squeezed.
local function line_of(text)
  return vim.trim((tostring(text):gsub("%s+", " ")))
end

--- What request `p` is about in one line: the command for a shell call, the file for a file
--- call, else the agent's summary or its title.
function M.subject(p)
  local input = val(p.input)
  local summary = type(input) == "table" and val(input.toolSummary)
  if val(p.command) then
    return "$ " .. line_of(p.command)
  elseif val(p.path) then
    local tool = val(p.tool_name) or val(p.kind)
    return tool and ("%s %s"):format(tool, p.path) or p.path
  end
  return line_of(summary or p.title or "permission")
end

--- The text of request `p` as the picker shows it: the subject, the description under it, then
--- what the call holds (a diff, a text) when told.
function M.text(p)
  local input = val(p.input)
  local summary = type(input) == "table" and val(input.toolSummary)
  local description = val(p.description) or summary
  local lines
  if val(p.command) then
    lines = vim.split("$ " .. vim.trim(p.command), "\n", { plain = true })
  elseif val(p.path) then
    lines = { M.subject(p) }
  else
    lines = vim.split(vim.trim(p.title or "permission"), "\n", { plain = true })
  end
  if description and line_of(description) ~= line_of(lines[1]) then
    vim.list_extend(lines, vim.split(vim.trim(description), "\n", { plain = true }))
  end
  if link(p) then
    lines[#lines + 1] = link(p)
  end
  for _, c in ipairs(type(val(p.content)) == "table" and p.content or {}) do
    if c.type == "diff" then
      lines[#lines + 1] = ""
      lines[#lines + 1] = ("--- %s"):format(val(c.path) or "")
      local function ended(t)
        return t == "" and t or t:gsub("\n?$", "\n")
      end
      local old, new = val(c.oldText) or "", val(c.newText) or ""
      local diff = old == "" and new:gsub("[^\n]+", "+%0") or vim.text.diff(ended(old), ended(new), {})
      vim.list_extend(lines, vim.split(vim.trim(diff), "\n", { plain = true }))
    else
      local block = c.type == "content" and val(c.content) or c
      if type(block) == "table" and val(block.text) then
        lines[#lines + 1] = ""
        vim.list_extend(lines, vim.split(vim.trim(block.text), "\n", { plain = true }))
      end
    end
  end
  if val(p.truncated) then
    lines[#lines + 1] = "… (cut)"
  end
  return table.concat(lines, "\n")
end

-- Columns fzf adds around the text: the border, the pointer and marker, a right margin.
local FZF_COLS = 5
-- Rows it adds: the border, the prompt line, the separator under it.
local FZF_ROWS = 4

--- Asks `p` in fzf-lua, its window sized to its text: the title (the command, for a shell) as
--- the header, wrapped to the editor; one too tall for the editor shows whole in a scrolling
--- preview above the options instead.
local function fzf_pick(fzf, p, items, on_choice)
  local lines, picked, width = {}, {}, 0
  for i, o in ipairs(items) do
    local text = label(o)
    lines[i] = ("%d %s"):format(i, text)
    picked[lines[i]] = o
    width = math.max(width, vim.api.nvim_strwidth(text))
  end
  local prompt = p.form and "dev question> " or "dev permission> "
  -- The prompt, a query and the inline match count.
  width = math.max(width, #prompt + 16)
  local room = vim.o.columns - 2 - FZF_COLS
  local title = {}
  local text = M.text(p)
  for _, line in ipairs(vim.split(text, "\n")) do
    line = line:gsub("\t", "  ")
    if vim.api.nvim_strwidth(line) > room then
      wrap(line, room, title)
    else
      title[#title + 1] = line
    end
  end
  for _, line in ipairs(title) do
    width = math.max(width, vim.api.nvim_strwidth(line))
  end
  local most = vim.o.lines - vim.o.cmdheight - 2
  local fits = FZF_ROWS + #title + #items <= most
  local opts = {
    prompt = prompt,
    winopts = {
      width = math.min(width, room) + FZF_COLS,
      height = math.min(FZF_ROWS + #items + #title, most),
      title = p.form and " dev: question " or " dev: permission ",
    },
    fzf_opts = {
      ["--with-nth"] = "2..",
      ["--tiebreak"] = "index",
      ["--multi"] = false,
      ["--info"] = "inline-right",
      ["--header"] = fits and table.concat(title, "\n") or nil,
    },
  }
  local chosen
  opts.actions = {
    default = function(selected)
      chosen = selected and picked[selected[1]]
    end,
  }
  local file
  if not fits then
    file = vim.fn.tempname()
    vim.fn.writefile(vim.split(text, "\n"), file)
    opts.preview = "cat " .. vim.fn.shellescape(file)
    opts.winopts.preview = {
      hidden = false,
      layout = "vertical",
      vertical = ("up:%d"):format(math.max(1, most - FZF_ROWS - #items - 2)),
      wrap = true,
      title = false,
    }
  end
  opts.fn_selected = vim.schedule_wrap(function(selected, o)
    if file then
      os.remove(file)
    end
    fzf.actions.act(selected, o)
    on_choice(chosen)
  end)
  fzf.fzf_exec(lines, opts)
end

--- Asks for one of `items` of request `p`: with fzf-lua when installed, sized to the request,
--- else with `vim.ui.select`.
local function pick(p, items, on_choice)
  local ok, fzf = pcall(require, "fzf-lua")
  if ok and type(fzf) == "table" and fzf.fzf_exec then
    return fzf_pick(fzf, p, items, on_choice)
  end
  vim.ui.select(items, {
    prompt = "dev: " .. M.text(p),
    kind = "dev.permission",
    format_item = label,
  }, on_choice)
end

local prompt
function prompt(p)
  p.asked = (p.asked or 0) + 1
  local asked = p.asked
  shown = true
  local items = ordered(p.options)
  -- Allowing a link does not open it: the editor does, first, and asks again.
  if link(p) then
    table.insert(items, 1, { id = "dev:open" })
  end
  local function finish(choice)
    -- A prompt another picker replaced may never answer, or answer after it was asked again.
    if active ~= p or p.asked ~= asked then
      return
    end
    if choice and choice.id == "dev:open" then
      vim.ui.open(link(p))
      return vim.schedule(function()
        if active == p and p.asked == asked then
          prompt(p)
        end
      end)
    end
    active, shown = nil, false
    if choice then
      local params = require("dev.sessions").params(p.key, { id = p.id, option_id = choice.id, answer = choice.answer })
      require("dev.client").request(p.root, "dev/permissionReply", params)
      require("dev.activity").permission_done(p.key, p.id, choice)
    else
      p.dismissed = true
      queue[#queue + 1] = p
    end
    vim.schedule(function()
      ask(false)
    end)
  end
  if p.form then
    return require("dev.question").ask(p, pick, function()
      return active == p and p.asked == asked
    end, finish)
  end
  pick(p, items, finish)
end

--- Milliseconds without a key before a waiting request is prompted for: a picker opening while
--- the user types or moves would take the keys.
M.PAUSE = 400

local keys = vim.api.nvim_create_namespace("dev.permission.keys")
-- Runs only while a request waits to be prompted for: restarted by every key.
local timer

local function unwatch()
  if timer then
    vim.on_key(nil, keys)
    timer:close()
    timer = nil
  end
end

local function normal()
  local mode = vim.api.nvim_get_mode()
  return mode.mode == "n" and not mode.blocking
end

--- Prompts for the active request once the user paused in normal mode; one the editor found
--- waiting when it subscribed also waits for the panel of its root. With no request to ask,
--- asks the questions put off by `M.later` the same way.
local function paused()
  if active and not shown and not current(active) then
    table.insert(queue, 1, active)
    active = nil
  end
  if active then
    if shown then
      return unwatch()
    end
    if normal() and (not active.replayed or require("dev.panel").is_open(active.root)) then
      unwatch()
      prompt(active)
      sync()
    end
    return
  end
  if #later == 0 then
    return unwatch()
  end
  if asking == 0 and normal() then
    unwatch()
    -- One that finds nothing left to ask gives way to the next.
    while #later > 0 and asking == 0 and not active do
      table.remove(later, 1)()
    end
  end
end

local on_pause = vim.schedule_wrap(paused)

local function watch()
  if not timer then
    timer = assert(vim.uv.new_timer())
    vim.on_key(function()
      timer:start(M.PAUSE, 0, on_pause)
    end, keys)
  end
  timer:start(M.PAUSE, 0, on_pause)
end

--- Prompts for the active request, else for the first waiting one of a current session that was
--- not dismissed, or any waiting one of a current session when `explicit`; false when there is
--- none. Unless `explicit`, the prompt waits for the user to pause (see `paused`).
function ask(explicit)
  if not active then
    for i, p in ipairs(queue) do
      if current(p) and (explicit or not p.dismissed) then
        active = table.remove(queue, i)
        active.dismissed = nil
        break
      end
    end
  end
  if active and explicit and normal() then
    unwatch()
    prompt(active)
  elseif active and not shown or not active and #later > 0 and asking == 0 then
    watch()
  else
    unwatch()
  end
  sync()
  return active ~= nil
end

--- Prompts for the request being asked (another picker may have replaced its prompt), else for
--- the oldest waiting one of a session shown, dismissed or not; else goes to the session of the
--- current context that waits for one, whose request is then asked. False when none waits.
function M.ask()
  if ask(true) then
    return true
  end
  local sessions = require("dev.sessions")
  local root = require("dev.client").root()
  for _, p in ipairs(queue) do
    if p.root == root then
      sessions.switch(root, sessions.name_of(p.key))
      return ask(true)
    end
  end
  -- A session not subscribed to: its request comes with the replay, current by then.
  for _, e in ipairs(sessions.list(root)) do
    if sessions.state(sessions.key(root, e.name)) == "waiting" then
      sessions.switch(root, e.name)
      return true
    end
  end
  return false
end

--- Asks again once the current session changed: a request of the session left waits, those of
--- the session shown are prompted for.
function M.retry()
  if active and not shown and not current(active) then
    table.insert(queue, 1, active)
    active = nil
  end
  ask(false)
end

--- Forgets the requests of `key`, whose session was deleted.
function M.forget(key)
  queue = vim.tbl_filter(function(p)
    return p.key ~= key
  end, queue)
  if active and active.key == key and not shown then
    active = nil
  end
  sync()
end

--- For a picker of dev's own about to open over the permission prompt, if one is open: returns
--- the function to call once that picker is done, which asks the permission again (once); with
--- `idle`, once the user paused: a picker opening while another one settles may not show.
function M.displace()
  local replaced = active
  if replaced then
    -- The replaced picker may answer nil when closed: that is not the user dismissing it.
    replaced.asked = (replaced.asked or 0) + 1
  end
  return function(idle)
    if replaced and active == replaced then
      if idle then
        shown = false
        ask(false)
      else
        vim.schedule(M.ask)
      end
    end
    replaced = nil
  end
end

--- `vim.ui.select` for dev's own questions: a permission prompt it replaced comes back once
--- it is answered.
function M.select(items, opts, on_choice)
  local closed = M.displace()
  asking = asking + 1
  local done = false
  vim.ui.select(items, opts, function(...)
    if not done then
      done = true
      asking = asking - 1
    end
    on_choice(...)
    closed()
    if #later > 0 and asking == 0 and not active then
      watch()
    end
  end)
end

--- Asks a question of dev's own with `ask()` once no permission request waits to be asked, none
--- of dev's questions is open and the user paused in normal mode: a picker opening while the
--- user types would take the keys. `ask` may find nothing left to ask.
function M.later(ask_fn)
  later[#later + 1] = ask_fn
  if not active and asking == 0 then
    watch()
  end
end

--- Queues a `dev/permission` request; one already waiting is ignored (resubscribe replays them).
function M.push(p)
  p.key = p.key or require("dev.sessions").key(p.root, p.session)
  local fresh = require("dev.activity").permission(p.key, p)
  for _, q in ipairs(waiting()) do
    if same(q, p) then
      if fresh then
        -- A rebuilt view lost the hint.
        q.hinted = nil
        sync()
      end
      return
    end
  end
  queue[#queue + 1] = p
  if active then
    sync()
  else
    ask(false)
  end
end

--- Drops the requests of conversation `key` not being asked (its turn is over); their lines say so.
function M.drop(key)
  queue = vim.tbl_filter(function(p)
    if p.key == key then
      require("dev.activity").permission_done(key, p.id, { name = "not answered", kind = "reject" })
    end
    return p.key ~= key
  end, queue)
end

local function discard(matches, outcome)
  local function lost(p)
    if not matches(p) then
      return false
    end
    require("dev.activity").permission_done(p.key, p.id, outcome)
    return true
  end
  queue = vim.tbl_filter(function(p)
    return not lost(p)
  end, queue)
  if active and lost(active) then
    local open = shown
    -- Its picker answers nil once closed: that is not the user dismissing it.
    active.asked = (active.asked or 0) + 1
    active, shown = nil, false
    local ok, utils = pcall(require, "fzf-lua.utils")
    local win = open and ok and utils.fzf_winobj and utils.fzf_winobj()
    if win then
      pcall(win.close, win)
    end
  end
  sync()
end

function M.gone(root)
  discard(function(p)
    return require("dev.sessions").root_of(p.key) == root
  end, { name = "not answered", kind = "reject" })
end

function M.resolved(key, id)
  discard(function(p)
    return p.key == key and p.id == id
  end, { name = "Resolved elsewhere", answer = true })
  vim.schedule(function()
    ask(false)
  end)
end

--- Number of requests of conversation `key` waiting for an answer.
function M.pending(key)
  local n = (active and active.key == key) and 1 or 0
  for _, p in ipairs(queue) do
    if p.key == key then
      n = n + 1
    end
  end
  return n
end

--- Whether a request of conversation `key` waits for the user to ask for it (see `M.key`).
function M.unprompted(key)
  for _, p in ipairs(waiting()) do
    if p.key == key and unprompted(p) then
      return true
    end
  end
  return false
end

return M
