local conn = require("dev.client")
local util = require("dev.pr.util")
local context = require("dev.pr.context")

local val = conn.val

--- One picker for every context, wherever the editor runs: the open contexts, the user's PRs
--- across GitHub, then the folders with a conversation; and entries to open a PR by reference
--- and to start a branch.
local M = {}

M.REF = "+ open a PR by reference (owner/name#123 or its URL)…"
M.NEW = "+ new branch context…"
M.LOADING = "  … fetching your PRs from GitHub"

local ROLES = { authored = "yours", review_requested = "review requested", assigned = "assigned" }

local function marks_of(c)
  local marks = {}
  if c.error then
    marks[#marks + 1] = "[" .. util.first_line(c.error, 40) .. "]"
  end
  if c.dirty then
    marks[#marks + 1] = "[dirty]"
  end
  if (tonumber(c.ahead) or 0) > 0 then
    marks[#marks + 1] = ("[↑%d]"):format(c.ahead)
  end
  if (tonumber(c.behind) or 0) > 0 then
    marks[#marks + 1] = ("[↓%d]"):format(c.behind)
  end
  return marks
end

local function roles_of(pr)
  local out = {}
  for _, r in ipairs(val(pr.roles) or {}) do
    out[#out + 1] = "[" .. (ROLES[r] or r) .. "]"
  end
  if val(pr.draft) then
    out[#out + 1] = "[draft]"
  end
  return out
end

--- The entries of the picker, from the contexts (`listed`), the PR list (`prs`, nil while
--- unknown), its error, and the directory the editor is in.
function M.entries(listed, prs, prs_error, at)
  local out = {}
  local opened = {}
  local function add(e, parts)
    e.text = table.concat(parts, "  ")
    out[#out + 1] = e
  end
  for _, c in ipairs(listed or {}) do
    if c.kind ~= "local" then
      local dot = c.path == at and "●" or " "
      local pr = c.number and context.pr_of(c)
      local parts
      if c.number then
        opened[c.repo:lower() .. "#" .. c.number] = true
        parts = { dot .. " " .. context.label(c.path), c.branch or "(detached)" }
        if pr then
          parts[#parts + 1] = pr.title
        end
      else
        parts = { ("%s %s:%s → %s"):format(dot, c.repo, c.branch or "?", c.base or "default branch"), "no PR yet" }
      end
      vim.list_extend(parts, marks_of(c))
      add({ kind = "context", path = c.path, context = c, pr = pr }, parts)
    end
  end
  if prs then
    for _, pr in ipairs(val(prs.prs) or {}) do
      if not opened[pr.repo:lower() .. "#" .. pr.number] then
        local parts = { ("  %s#%d"):format(pr.repo, pr.number), pr.title, pr.author }
        vim.list_extend(parts, roles_of(pr))
        add({ kind = "pr", pr = pr, path = val(pr.context) and vim.fs.normalize(pr.context) or nil }, parts)
      end
    end
  elseif prs_error then
    add({ kind = "error" }, { "  PRs: " .. util.first_line(prs_error, 80) })
  else
    add({ kind = "loading" }, { M.LOADING })
  end
  for _, c in ipairs(listed or {}) do
    if c.kind == "local" then
      local parts = {
        ("%s %s"):format(c.path == at and "●" or " ", util.tilde(c.path)),
        ("local · %d turn%s"):format(c.turns or 0, c.turns == 1 and "" or "s"),
      }
      if c.agent then
        parts[#parts + 1] = c.agent
      end
      if c.legacy then
        parts[#parts + 1] = "[legacy]"
      end
      if c.missing then
        parts[#parts + 1] = "[missing]"
      end
      add({ kind = "local", path = c.path, context = c }, parts)
    end
  end
  add({ kind = "ref" }, { M.REF })
  add({ kind = "new" }, { M.NEW })
  return out
end

--- The preview of entry `e`: the PR's metadata, and the state of a work tree.
function M.preview(e)
  local lines = {}
  local pr = e.pr
  if pr then
    lines[#lines + 1] = ("%s#%d %s"):format(pr.repo, pr.number, pr.title)
    lines[#lines + 1] = ("by %s · %s → %s"):format(pr.author, pr.branch, pr.base)
    local flags = roles_of(pr)
    if #flags > 0 then
      lines[#lines + 1] = table.concat(flags, " ")
    end
    lines[#lines + 1] = pr.url
    lines[#lines + 1] = ""
  end
  if not e.path then
    if e.kind == "pr" then
      lines[#lines + 1] = "no worktree yet: choosing it makes one (cloning the repository if needed)"
    end
    return lines
  end
  lines[#lines + 1] = (e.kind == "local" and "folder " or "context ") .. util.tilde(e.path)
  local r = vim.system({ "git", "-C", e.path, "status", "--short", "--branch" }, { text = true }):wait(2000)
  if r.code == 0 then
    vim.list_extend(lines, util.lines(r.stdout))
  else
    lines[#lines + 1] = vim.trim(r.stderr or "git status failed")
  end
  return lines
end

local function input(prompt, default, cb)
  vim.ui.input({ prompt = prompt, default = default }, function(text)
    text = text and vim.trim(text)
    cb(text ~= "" and text or nil)
  end)
end

--- Asks the repository (the current context's by default), the branch and its base, then opens
--- that branch's context.
function M.new_branch()
  local c = context.current()
  input("dev new branch: repository (owner/name)> ", c and c.repo, function(repo)
    if not repo then
      return
    end
    input("dev new branch: branch name> ", nil, function(branch)
      if not branch then
        return
      end
      input("dev new branch: base (empty: the default branch)> ", nil, function(base)
        context.open({ repo = repo, branch = branch, base = base })
      end)
    end)
  end)
end

function M.by_reference()
  input("dev PR (owner/name#123 or URL)> ", nil, function(text)
    if text then
      context.open({ ref = text })
    end
  end)
end

local function choose(e)
  if not e then
    return
  end
  if e.kind == "ref" then
    return M.by_reference()
  elseif e.kind == "new" then
    return M.new_branch()
  elseif e.kind == "loading" then
    return M.pick()
  elseif e.kind == "pr" then
    if e.path then
      return context.switch(e.path)
    end
    return context.open({ repo = e.pr.repo, number = e.pr.number })
  elseif e.path then
    if e.context and e.context.missing then
      return util.notify(util.tilde(e.path) .. " is gone", vim.log.levels.WARN)
    end
    context.switch(e.path)
  end
end

--- Asks the fzf behind `sock` to read `file` again.
local function reload(sock, file)
  local pipe = vim.uv.new_pipe(false)
  if not pipe then
    return
  end
  local body = "reload(cat " .. vim.fn.shellescape(file) .. ")"
  pipe:connect(sock, function(err)
    if err then
      return pipe:close()
    end
    local request = ("POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: %d\r\n\r\n%s"):format(#body, body)
    pipe:write(request, function()
      pipe:shutdown(function()
        pipe:close()
      end)
    end)
  end)
end

local function texts(entries, picked)
  local lines = {}
  for i, e in ipairs(entries) do
    lines[i] = e.text
    picked[e.text] = e
  end
  return lines
end

--- Picks with fzf-lua: what is typed opens as a PR reference when it is one; the list reloads in
--- place when the contexts or the PR list change while it is open.
local function fzf_pick(fzf, entries, prompt, make)
  local picked = {}
  local lines = texts(entries, picked)
  local base = vim.fn.tempname()
  local file, sock = base .. ".lines", base .. ".sock"
  vim.fn.writefile(lines, file)
  M.reloading = function()
    local fresh = texts(make(), picked)
    vim.fn.writefile(fresh, file)
    reload(sock, file)
  end
  local closed = require("dev.permission").displace()
  local function done()
    M.reloading = nil
    os.remove(file)
  end
  fzf.fzf_exec(lines, {
    prompt = prompt,
    preview = function(selected)
      local e = selected and picked[selected[1]]
      return e and M.preview(e) or {}
    end,
    fzf_opts = { ["--tiebreak"] = "index", ["--multi"] = false, ["--listen"] = sock },
    actions = {
      default = function(selected, o)
        local ref = context.reference(o and o.last_query)
        if ref then
          return context.open({ ref = ref })
        end
        choose(selected and picked[selected[1]])
      end,
    },
    fn_selected = vim.schedule_wrap(function(selected, o)
      done()
      fzf.actions.act(selected, o)
      closed()
    end),
  })
end

--- Opens the picker; with `arg` (`owner/name#123` or a PR's URL), opens that PR at once. Shows at
--- once what is known; the PR list comes from the daemon's cache, which a first call fills.
function M.pick(arg)
  if arg and vim.trim(arg) ~= "" then
    return context.open({ ref = vim.trim(arg) })
  end
  local function make()
    local listed, prs, err = context.lists()
    return M.entries(listed, prs, err, context.here())
  end
  local listed, prs = context.lists()
  local prompt = "dev PR> "
  local ok, fzf = pcall(require, "fzf-lua")
  local show
  function show()
    if ok and type(fzf) == "table" and fzf.fzf_exec then
      context.on_list = function()
        if M.reloading then
          M.reloading()
        end
      end
      return fzf_pick(fzf, make(), prompt, make)
    end
    if not select(2, context.lists()) and not select(3, context.lists()) then
      -- `vim.ui.select` cannot take entries once shown: the first list is waited for.
      return context.fetch_prs(false, show)
    end
    require("dev.permission").select(make(), {
      prompt = prompt,
      kind = "dev.pr",
      format_item = function(e)
        return e.text
      end,
    }, choose)
  end
  if not prs and not context.prs_asking() then
    context.fetch_prs(false, function() end)
  end
  if listed then
    -- Its state may have changed since: the open list follows.
    context.load()
    return show()
  end
  context.load(function()
    show()
  end)
end

return M
