local api = vim.api
local conn = require("dev.client")
local util = require("dev.pr.util")

local val = conn.val
local WARN = vim.log.levels.WARN

local M = {}

--- The session options of a context's session: what is safe to restore in another directory.
M.SESSION_OPTIONS = "buffers,curdir,folds,tabpages,winsize"

--- PR numbers of the contexts outside `.dev/pr-<n>` (the PR's branch was checked out
--- elsewhere already), by path.
local numbers = {}

--- Whether each root seen is the main clone of a repository with contexts.
local mains = {}

--- The PR number of the context at `root`, if it is one.
function M.number(root)
  return tonumber(root:match("/%.dev/pr%-(%d+)$")) or numbers[root]
end

--- A short label of the context at `root`: `PR #12`, `main` for the main clone of a repository
--- with contexts, else nil.
function M.label(root)
  local n = M.number(root)
  if n then
    return ("PR #%d"):format(n)
  end
  if mains[root] == nil then
    mains[root] = vim.uv.fs_stat(root .. "/.dev") ~= nil
  end
  return mains[root] and "main" or nil
end

--- The root the editor works in: its working directory's repository.
function M.current()
  local cwd = vim.fs.normalize(vim.fn.getcwd(-1, -1))
  return vim.fs.normalize(vim.fs.root(cwd, ".git") or cwd)
end

local function describe(root)
  local label = M.label(root)
  return label and ("%s (%s)"):format(label, util.tilde(root)) or util.tilde(root)
end

function M.session_file(root)
  return ("%s/dev/contexts/%s.vim"):format(vim.fn.stdpath("state"), (root:gsub("[/\\:]", "%%")))
end

--- The file buffers with unsaved changes, under `dir` when given, as names to show.
local function unsaved(dir)
  local names = {}
  for _, buf in ipairs(api.nvim_list_bufs()) do
    local name = vim.fs.normalize(api.nvim_buf_get_name(buf))
    if conn.is_file_buf(buf) and vim.bo[buf].modified and (not dir or conn.under(dir, name)) then
      names[#names + 1] = vim.fn.fnamemodify(name, ":~:.")
    end
  end
  return names
end

--- Says why nothing happens when file buffers (under `dir`) have unsaved changes; true then.
local function refuse_unsaved(what, dir)
  local names = unsaved(dir)
  if #names == 0 then
    return false
  end
  util.notify(
    ("%s: unsaved changes in %s; write or undo them first"):format(what, table.concat(names, ", ")),
    vim.log.levels.WARN
  )
  return true
end

local function save_session(root)
  local file = M.session_file(root)
  vim.fn.mkdir(vim.fs.dirname(file), "p")
  local options = vim.o.sessionoptions
  vim.o.sessionoptions = M.SESSION_OPTIONS
  local ok, err = pcall(vim.cmd.mksession, { vim.fn.fnameescape(file), bang = true })
  vim.o.sessionoptions = options
  return ok, err
end

local function within(dir, root)
  return dir == root or conn.under(root, dir)
end

--- Stops the language servers rooted under `from` left without a buffer, but dev's own, which
--- carries the conversation, and those of `target` when it lies under `from`; returns how many.
local function stop_idle_servers(from, target)
  local n = 0
  for _, c in ipairs(vim.lsp.get_clients()) do
    local dir = c.root_dir and vim.fs.normalize(c.root_dir)
    if
      c.name ~= "dev"
      and dir
      and within(dir, from)
      and (within(from, target) or not within(dir, target))
      and next(c.attached_buffers) == nil
    then
      c:stop()
      n = n + 1
    end
  end
  return n
end

--- Switches the editor to the context at `target` from the one at `from` (default: the current
--- one; given when that one's directory may be gone), as reopening a project where it was left:
--- refuses while a file buffer has unsaved changes; saves the session of the context left
--- (the panel and floats closed first), makes `target` the working directory, closes the
--- file buffers of the context left, restores the session of `target` if it has one (else
--- an empty window), and opens the panel again if it was open. False when refused.
function M.switch(target, from)
  target = vim.fs.normalize(target)
  from = from or M.current()
  if target == from then
    util.notify("already in " .. describe(target))
    return true
  end
  if refuse_unsaved("not switching to " .. describe(target)) then
    return false
  end
  local panel = require("dev.panel")
  local had_panel = panel.is_open()
  panel.close()
  for _, w in ipairs(api.nvim_list_wins()) do
    if api.nvim_win_get_config(w).relative ~= "" then
      pcall(api.nvim_win_close, w, false)
    end
  end
  -- Sessions keep the argument list, whose files would come back in every context.
  vim.cmd("silent! %argdelete")
  -- A context removed under the editor has nothing left to come back to.
  local ok, err = true, nil
  if vim.uv.fs_stat(from) then
    ok, err = save_session(from)
  end
  if not ok then
    util.notify(
      ("not switching: the session of %s was not saved: %s"):format(describe(from), err),
      vim.log.levels.ERROR
    )
    if had_panel then
      panel.open(conn.root())
    end
    return false
  end
  vim.cmd("silent! tabonly")
  vim.cmd("silent! only")
  pcall(vim.cmd.enew)
  vim.cmd.cd(vim.fn.fnameescape(target))
  for _, buf in ipairs(api.nvim_list_bufs()) do
    if conn.is_file_buf(buf) and conn.under(from, vim.fs.normalize(api.nvim_buf_get_name(buf))) then
      pcall(vim.cmd.bdelete, buf)
    end
  end
  local file = M.session_file(target)
  local restored = false
  if vim.uv.fs_stat(file) then
    local sourced, source_err = pcall(vim.cmd.source, vim.fn.fnameescape(file))
    if sourced then
      restored = true
    else
      util.notify("the session of " .. describe(target) .. " did not load fully: " .. source_err, WARN)
    end
    -- The session's own `cd` may have been an older path of the context.
    vim.cmd.cd(vim.fn.fnameescape(target))
  end
  local threads = require("dev.pr.threads")
  threads.reset(target)
  if M.number(target) then
    threads.fetch(target, true)
  end
  if had_panel then
    conn.ensure(target)
    panel.open(target)
  end
  local message = ("now in %s · %s"):format(describe(target), restored and "session restored" or "new session")
  vim.schedule(function()
    local stopped = stop_idle_servers(from, target)
    if stopped > 0 then
      message = ("%s · stopped %d language server%s of %s"):format(
        message,
        stopped,
        stopped == 1 and "" or "s",
        M.label(from) or util.tilde(from)
      )
    end
    util.notify(message)
  end)
  return true
end

--- The picker entries: the main clone, the contexts, then the PRs without one.
function M.entries(contexts, prs, current)
  local by_number = {}
  for _, pr in ipairs(prs or {}) do
    by_number[pr.number] = pr
  end
  local out = {}
  local main = contexts and val(contexts.main)
  if main then
    main = vim.fs.normalize(main)
    mains[main] = true
    out[1] =
      { kind = "main", path = main, text = ("%s main  %s"):format(main == current and "●" or " ", util.tilde(main)) }
  end
  local opened = {}
  for _, c in ipairs(contexts and val(contexts.contexts) or {}) do
    local path = vim.fs.normalize(c.path)
    opened[c.number] = true
    if not path:match("/%.dev/pr%-%d+$") then
      numbers[path] = c.number
    end
    local marks = {}
    if val(c.error) then
      marks[#marks + 1] = "[" .. util.first_line(c.error, 40) .. "]"
    end
    if val(c.dirty) then
      marks[#marks + 1] = "[dirty]"
    end
    if (tonumber(val(c.ahead)) or 0) > 0 then
      marks[#marks + 1] = ("[↑%d]"):format(c.ahead)
    end
    if (tonumber(val(c.behind)) or 0) > 0 then
      marks[#marks + 1] = ("[↓%d]"):format(c.behind)
    end
    local pr = by_number[c.number]
    local parts = { ("%s #%d"):format(path == current and "●" or " ", c.number), val(c.branch) or "(detached)" }
    if pr then
      parts[#parts + 1] = pr.title
    end
    vim.list_extend(parts, marks)
    out[#out + 1] =
      { kind = "context", path = path, number = c.number, context = c, pr = pr, text = table.concat(parts, "  ") }
  end
  for _, pr in ipairs(prs or {}) do
    local context = val(pr.context)
    if not opened[pr.number] and not context then
      local parts = { ("  #%d"):format(pr.number), pr.title, pr.author }
      if val(pr.draft) then
        parts[#parts + 1] = "[draft]"
      end
      if val(pr.review_requested) then
        parts[#parts + 1] = "[review requested]"
      end
      out[#out + 1] = { kind = "pr", number = pr.number, pr = pr, text = table.concat(parts, "  ") }
    end
  end
  return out
end

--- The preview of picker entry `e`: the PR's metadata, and the state of a work tree.
function M.preview(e)
  local lines = {}
  local pr = e.pr
  if pr then
    lines[#lines + 1] = ("#%d %s"):format(pr.number, pr.title)
    lines[#lines + 1] = ("by %s · %s → %s"):format(pr.author, pr.branch, pr.base)
    local flags = {}
    if val(pr.draft) then
      flags[#flags + 1] = "draft"
    end
    if val(pr.mine) then
      flags[#flags + 1] = "yours"
    end
    if val(pr.review_requested) then
      flags[#flags + 1] = "review requested"
    end
    if #flags > 0 then
      lines[#lines + 1] = table.concat(flags, " · ")
    end
    lines[#lines + 1] = pr.url
    lines[#lines + 1] = ""
  end
  if not e.path then
    lines[#lines + 1] = "no worktree yet: choosing it creates one, which fetches the branch"
    return lines
  end
  lines[#lines + 1] = (e.kind == "main" and "main clone " or "context ") .. util.tilde(e.path)
  local r = vim.system({ "git", "-C", e.path, "status", "--short", "--branch" }, { text = true }):wait(2000)
  if r.code == 0 then
    vim.list_extend(lines, util.lines(r.stdout))
  else
    lines[#lines + 1] = vim.trim(r.stderr or "git status failed")
  end
  return lines
end

--- Opens the context of PR `number` (making its worktree if needed), then switches to it.
local function open(root, number)
  if refuse_unsaved(("not opening PR #%d"):format(number)) then
    return
  end
  util.notify(("PR #%d: creating the worktree… (it fetches the branch)"):format(number))
  conn.request(root, "dev/context/open", { root = root, number = number }, function(err, r)
    if err or not r then
      return
    end
    local path = vim.fs.normalize(r.path)
    if not path:match("/%.dev/pr%-%d+$") then
      numbers[path] = number
    end
    M.switch(path)
  end)
end

local function choose(root, e)
  if not e then
    return
  end
  if e.path then
    M.switch(e.path)
  else
    open(root, e.number)
  end
end

--- Picks one of `entries` with fzf-lua, with a preview of each.
local function fzf_pick(fzf, entries, prompt, on_choice)
  local picked, lines = {}, {}
  for i, e in ipairs(entries) do
    lines[i] = e.text
    picked[e.text] = e
  end
  local closed = require("dev.permission").displace()
  fzf.fzf_exec(lines, {
    prompt = prompt,
    preview = function(selected)
      local e = selected and picked[selected[1]]
      return e and M.preview(e) or {}
    end,
    fzf_opts = { ["--tiebreak"] = "index", ["--multi"] = false },
    actions = {
      default = function(selected)
        on_choice(selected and picked[selected[1]])
      end,
    },
    fn_selected = vim.schedule_wrap(function(selected, o)
      fzf.actions.act(selected, o)
      closed()
    end),
  })
end

--- Lists the main clone, the contexts and the open PRs (yours and those waiting for your
--- review, through `gh`) of the repository of the current root, and switches to the one chosen.
function M.pick()
  local root = conn.root()
  local current = M.current()
  local contexts, prs, waiting = nil, nil, 2
  local function show()
    waiting = waiting - 1
    if waiting > 0 then
      return
    end
    local entries = M.entries(contexts, prs, current)
    if #entries == 0 then
      return
    end
    local prompt = ("dev PR (%s)> "):format(M.label(current) or vim.fs.basename(current))
    local ok, fzf = pcall(require, "fzf-lua")
    if ok and type(fzf) == "table" and fzf.fzf_exec then
      return fzf_pick(fzf, entries, prompt, function(e)
        choose(root, e)
      end)
    end
    require("dev.permission").select(entries, {
      prompt = prompt,
      kind = "dev.pr",
      format_item = function(e)
        return e.text
      end,
    }, function(e)
      choose(root, e)
    end)
  end
  conn.request(root, "dev/contexts", { root = root }, function(err, r)
    contexts = not err and r or nil
    show()
  end)
  conn.request(root, "dev/prs", { root = root }, function(err, r)
    if err then
      util.notify("PRs: " .. (err.message or vim.inspect(err)), WARN)
    end
    prs = not err and r and val(r.prs) or {}
    show()
  end, true)
end

--- Stops the clients rooted under `dir`, which is gone.
local function stop_all_under(dir)
  for _, c in ipairs(vim.lsp.get_clients()) do
    local d = c.root_dir and vim.fs.normalize(c.root_dir)
    if d and within(d, dir) then
      c:stop()
    end
  end
end

local function removed(path)
  os.remove(M.session_file(path))
  require("dev.pr.threads").reset(path)
  stop_all_under(path)
end

--- Removes the context of PR `number` at `path` through `main`, once confirmed; a refusal
--- (uncommitted or unpushed work, a running turn, an unsent review) is shown and can be
--- overridden with two more confirmations. The editor leaves the context once it is removed.
local function remove(main, number, path)
  local function send(force)
    -- Leaving the context checks every buffer.
    local here = M.current() == path
    if refuse_unsaved(("not removing PR #%d"):format(number), not here and path or nil) then
      return
    end
    conn.request(main, "dev/context/remove", { root = main, number = number, force = force or nil }, function(err)
      if not err then
        if here then
          M.switch(main, path)
        end
        removed(path)
        return util.notify(("removed the context of PR #%d"):format(number))
      end
      local message = err.message or vim.inspect(err)
      if force or not message:find("force", 1, true) then
        return util.notify(message, vim.log.levels.ERROR)
      end
      util.notify(message, WARN)
      local why = message:gsub("; remove it with force.*$", "")
      util.confirm(("dev: %s. Remove it anyway?"):format(why), "remove anyway", function()
        util.confirm(
          ("dev: really remove PR #%d's context and lose that? It cannot be undone"):format(number),
          "yes, lose it",
          function()
            send(true)
          end
        )
      end)
    end, true)
  end
  util.confirm(("dev: remove the context of PR #%d (%s)?"):format(number, util.tilde(path)), "remove", function()
    send(false)
  end)
end

--- Removes the context of PR `number`, else of the current context, else one picked.
function M.remove(number)
  local root = conn.root()
  conn.request(root, "dev/contexts", { root = root }, function(err, r)
    if err or not r then
      return
    end
    local main = vim.fs.normalize(r.main)
    local list = val(r.contexts) or {}
    number = number or M.number(M.current())
    if number then
      local c = vim.iter(list):find(function(c)
        return c.number == number
      end)
      if not c then
        return util.notify(("there is no context for PR #%d"):format(number), WARN)
      end
      return remove(main, number, vim.fs.normalize(c.path))
    end
    if #list == 0 then
      return util.notify("there is no PR context to remove")
    end
    require("dev.permission").select(list, {
      prompt = "dev PR context to remove> ",
      kind = "dev.pr.remove",
      format_item = function(c)
        return ("#%d  %s  %s"):format(c.number, val(c.branch) or "", util.tilde(c.path))
      end,
    }, function(c)
      if c then
        remove(main, c.number, vim.fs.normalize(c.path))
      end
    end)
  end)
end

--- Removes the contexts of merged or closed PRs that hold no work, and says what was kept.
function M.sweep()
  local root = conn.root()
  conn.request(root, "dev/contexts", { root = root }, function(err, r)
    if err or not r then
      return
    end
    local main = vim.fs.normalize(r.main)
    if refuse_unsaved("not sweeping the PR contexts", main .. "/.dev") then
      return
    end
    local paths = {}
    for _, c in ipairs(val(r.contexts) or {}) do
      paths[c.number] = vim.fs.normalize(c.path)
    end
    -- The directory of the current context may be gone after the sweep.
    local here = M.current()
    conn.request(main, "dev/context/sweep", { root = main }, function(err2, s)
      if err2 or not s then
        return
      end
      local lines = {}
      local gone = val(s.removed) or {}
      if vim.tbl_contains(gone, M.number(here)) then
        M.switch(main, here)
      end
      for _, n in ipairs(gone) do
        if paths[n] then
          removed(paths[n])
        end
      end
      lines[1] = #gone == 0 and "no context removed"
        or "removed the contexts of "
          .. table.concat(
            vim.tbl_map(function(n)
              return "#" .. n
            end, gone),
            ", "
          )
      for _, k in ipairs(val(s.kept) or {}) do
        lines[#lines + 1] = ("kept #%d: %s"):format(k.number, k.reason)
      end
      util.notify(table.concat(lines, "\n"))
    end)
  end)
end

return M
