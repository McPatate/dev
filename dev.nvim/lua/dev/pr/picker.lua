local conn = require("dev.client")
local util = require("dev.pr.util")
local context = require("dev.pr.context")

local val = conn.val

--- One picker for every workspace, wherever the editor runs: the workspaces (named first) with
--- their trees and the PRs of their stacks, then the user's PRs across GitHub attached nowhere;
--- and entries to make a workspace, add to the current one, open a PR by reference, and manage
--- the workspaces. Against a daemon without workspaces: the contexts, the PRs, the folders.
local M = {}

M.NEW_WORKSPACE = "+ new workspace…"
M.MANAGE = "  rename or delete a workspace, remove a tree…"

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

local function tree_line(t)
  local w = require("dev.workspace")
  local parts = { "    " .. (t.repo or vim.fs.basename(t.path)), t.branch or "", util.tilde(t.path) }
  vim.list_extend(parts, w.marks(t))
  local left = tonumber(t.review_files) or 0
  if left > 0 then
    parts[#parts + 1] = ("%d file%s to review"):format(left, left == 1 and "" or "s")
  end
  return parts
end

--- Whether `pr` is in a stack of `list`'s trees (or is a context's).
local function attached(list, pr)
  for _, w in ipairs(list) do
    for _, t in ipairs(w.trees) do
      for _, l in ipairs(t.stack or {}) do
        if l.pr == pr.number and t.repo and t.repo:lower() == pr.repo:lower() then
          return w
        end
      end
    end
  end
end

--- The entries of the picker from the workspaces (`list`), the PR list (`prs`, nil while
--- unknown) and its error; `current` the home of the editor's workspace.
function M.workspace_entries(list, prs, prs_error, current)
  local ws = require("dev.workspace")
  local out = {}
  local function add(e, parts)
    e.text = table.concat(
      vim.tbl_filter(function(p)
        return p ~= ""
      end, parts),
      "  "
    )
    out[#out + 1] = e
  end
  local titles = {}
  for _, pr in ipairs(prs and val(prs.prs) or {}) do
    titles[pr.repo:lower() .. "#" .. pr.number] = pr
  end
  local cur = ws.get(current)
  for _, w in ipairs(list or {}) do
    local dot = w.home == current and "●" or " "
    local files = 0
    for _, t in ipairs(w.trees) do
      files = files + (tonumber(t.review_files) or 0)
    end
    local parts = { ("%s %s"):format(dot, w.name) }
    if ws.named(w) then
      parts[#parts + 1] = ("%d tree%s"):format(#w.trees, #w.trees == 1 and "" or "s")
    else
      parts[#parts + 1] = w.kind == "folder" and util.tilde(w.home) or ""
    end
    local count = tonumber(w.sessions.count) or 0
    if count > 1 then
      parts[#parts + 1] = ("%d sessions"):format(count)
    end
    if files > 0 then
      parts[#parts + 1] = ("%d file%s to review"):format(files, files == 1 and "" or "s")
    end
    if w.missing then
      parts[#parts + 1] = "[missing]"
    end
    add({ kind = "workspace", workspace = w, path = w.home }, parts)
    if ws.named(w) or #w.trees > 1 or #(w.trees[1] and w.trees[1].stack or {}) > 1 then
      for _, t in ipairs(w.trees) do
        add({ kind = "tree", workspace = w, tree = t, path = t.path }, tree_line(t))
        for _, l in ipairs(t.stack or {}) do
          local pr = l.pr and t.repo and titles[t.repo:lower() .. "#" .. l.pr]
          add({ kind = "link", workspace = w, tree = t, link = l, pr = pr, path = t.path }, {
            "      " .. ws.link_label(l),
            l.pr and l.branch or "",
            pr and pr.title or not l.pr and "no PR yet" or "",
          })
        end
      end
    end
  end
  if prs then
    for _, pr in ipairs(val(prs.prs) or {}) do
      if not attached(list or {}, pr) then
        local parts = { ("  %s#%d"):format(pr.repo, pr.number), pr.title, pr.author }
        vim.list_extend(parts, roles_of(pr))
        add({ kind = "pr", pr = pr }, parts)
      end
    end
  elseif prs_error then
    add({ kind = "error" }, { "  PRs: " .. util.first_line(prs_error, 80) })
  else
    add({ kind = "loading" }, { M.LOADING })
  end
  add({ kind = "new_workspace" }, { M.NEW_WORKSPACE })
  if cur and ws.named(cur) then
    add({ kind = "add_branch", workspace = cur }, { ("+ add a repository or branch to %s…"):format(cur.name) })
    add({ kind = "add_pr", workspace = cur }, { ("+ add a PR to %s…"):format(cur.name) })
    add({ kind = "add_clone", workspace = cur }, { ("+ add a local clone to %s…"):format(cur.name) })
  end
  add({ kind = "ref" }, { M.REF })
  add({ kind = "manage" }, { M.MANAGE })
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
  local what = ({ ["local"] = "folder ", workspace = "workspace ", tree = "tree ", link = "tree " })[e.kind]
  lines[#lines + 1] = (what or "context ") .. util.tilde(e.path)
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

local function ws()
  return require("dev.workspace")
end

--- The home of the editor's workspace.
local function current_home()
  return conn.home(context.here())
end

--- The named workspace the editor is in, if any.
local function current_named()
  local w = ws().get(current_home())
  return w and ws().named(w) and w or nil
end

--- Where the editor goes for workspace `w`: the tree it looked at last, else its agents' tree,
--- else its first tree, else its home.
function M.landing_of(w)
  local focus = ws().focus(w.home)
  local t = ws().tree_at(w, focus)
  if (t and t.path == focus) or #w.trees == 0 then
    return t and focus or w.home
  end
  local first = vim.iter(w.trees):find(function(t)
    return t.cwd and not t.missing
  end) or w.trees[1]
  return first.path
end

--- Goes to the tree at `path`; with `link`, a PR or branch of its stack, makes its review the
--- one in use.
local function go_tree(w, path, link)
  if path ~= context.here() and not context.switch(path) then
    return
  end
  if link then
    for _, node in ipairs(require("dev.review").nodes(w.home)) do
      if node.link and node.tree.path == path and node.link.branch == link.branch then
        return require("dev.review").select_node(node)
      end
    end
  end
end

local create_workspace, host_of

--- Opens `spec` (a PR or branch). In a named workspace, asks once where: a tree of that
--- workspace, or a new workspace made for it, named after its repository unless told another.
local function open_asking(spec, what)
  local cur = current_named()
  if not cur then
    return context.open(spec)
  end
  local add, new = ("add to %s"):format(cur.name), "new workspace…"
  require("dev.permission").select({ add, new, "cancel" }, {
    prompt = ("dev: open %s where?"):format(what),
    kind = "dev.pr.add",
  }, function(choice)
    if choice == add then
      spec.workspace = cur.name
      context.open(spec)
    elseif choice == new then
      local repo = spec.repo or (spec.ref or ""):match("^([^#]+)#") or ""
      input("dev new workspace: name> ", repo:match("[^/]+$"), function(name)
        if not name then
          return
        end
        host_of(name, function(host)
          create_workspace(name, host, vim.deepcopy(spec))
        end)
      end)
    end
  end)
end

local function switch_to(path)
  context.switch(path)
end

--- Asks which host a new workspace named `name` is made on when a peer is reachable, then
--- `cb(host)`: nil for this one.
function host_of(name, cb)
  context.request("dev/peers", {}, function(err, res)
    local hosts = { {} }
    for _, p in ipairs(not err and res and val(res.peers) or {}) do
      if p.state == "connected" then
        hosts[#hosts + 1] = { name = p.name }
      end
    end
    if #hosts == 1 then
      return cb(nil)
    end
    require("dev.sessions").choose(hosts, {
      prompt = ("dev new workspace %s: on> "):format(name),
      kind = "dev.workspace.host",
      format_item = function(h)
        return h.name or "this host"
      end,
    }, function(h)
      if h then
        cb(h.name)
      end
    end)
  end, true)
end

--- Makes the workspace `name` with what `params` gives it (see `dev/workspace/create`), on peer
--- `host` if given: the editor then goes to it there.
function create_workspace(name, host, params)
  params.name, params.host = name, host
  util.notify(("making the workspace %s%s…"):format(name, host and " on " .. host or ""))
  context.request("dev/workspace/create", params, function(err, r)
    if err or not r then
      return util.notify(
        ("cannot make the workspace %s: %s"):format(name, err and err.message or "no answer"),
        vim.log.levels.ERROR
      )
    end
    if host then
      require("dev.peers").open(("dev://%s%s"):format(host, r.home))
      return util.notify(
        ("%s is on %s: `dev peer open %s %s` in a terminal is its editor there"):format(name, host, host, name)
      )
    end
    for _, skip in ipairs(val(r.skipped) or {}) do
      util.notify(("skipped %s: %s"):format(util.tilde(skip.path), skip.reason), vim.log.levels.WARN)
    end
    ws().load(function()
      local w = ws().get(vim.fs.normalize(r.home))
      if w then
        switch_to(M.landing_of(w))
      end
    end)
  end, true)
end

function M.new_workspace()
  if not ws().can() then
    return
  end
  input("dev new workspace: name> ", nil, function(name)
    if not name then
      return
    end
    host_of(name, function(host)
      M.make_workspace(name, host)
    end)
  end)
end

--- Asks what workspace `name` starts with and makes it, on peer `host` if given: the editor
--- then goes to it there.
function M.make_workspace(name, host)
  local kinds = {
    { "empty", "empty, trees added later" },
    { "branch", "with a repository's branch…" },
    { "pr", "with a PR…" },
    { "adopt", "adopting a folder…" },
    { "adopt_children", "adopting a folder of clones, each a tree…" },
  }
  require("dev.sessions").choose(kinds, {
    prompt = ("dev new workspace %s> "):format(name),
    kind = "dev.workspace.new",
    format_item = function(k)
      return k[2]
    end,
  }, function(k)
    if not k then
      return
    end
    local function create(params)
      create_workspace(name, host, params)
    end
    if k[1] == "empty" then
      return create({})
    elseif k[1] == "adopt" or k[1] == "adopt_children" then
      local prompt = host and ("dev adopt folder on %s> "):format(host) or "dev adopt folder> "
      return input(prompt, not host and context.here() or nil, function(dir)
        if not dir then
          return
        end
        -- A folder of a peer is named as it is there.
        local path = host and dir or vim.fs.normalize(vim.fn.fnamemodify(dir, ":p")):gsub("/$", "")
        create({ adopt = path, adopt_children = k[1] == "adopt_children" or nil })
      end)
    elseif k[1] == "pr" then
      return input("dev first PR (owner/name#123 or URL)> ", nil, function(ref)
        if ref then
          create({ ref = ref })
        end
      end)
    end
    input("dev first tree: repository (owner/name)> ", nil, function(repo)
      if not repo then
        return
      end
      input("dev first tree: branch> ", nil, function(branch)
        if not branch then
          return
        end
        input("dev first tree: base (empty: the default branch)> ", nil, function(base)
          create({ repo = repo, branch = branch, base = base })
        end)
      end)
    end)
  end)
end

--- Asks a repository, a branch and its base, and adds that branch to workspace `w`.
local function add_branch(w)
  local c = context.current()
  input(("dev add to %s: repository (owner/name)> "):format(w.name), c and c.repo, function(repo)
    if not repo then
      return
    end
    input(("dev add to %s: branch> "):format(w.name), nil, function(branch)
      if not branch then
        return
      end
      input(("dev add to %s: base (empty: the default branch)> "):format(w.name), nil, function(base)
        context.open({ repo = repo, branch = branch, base = base, workspace = w.name })
      end)
    end)
  end)
end

--- Asks for a local git working tree and links it to workspace `w` where it is.
local function add_clone(w)
  input(("dev add to %s: local clone (path)> "):format(w.name), context.here(), function(dir)
    if not dir then
      return
    end
    local path = vim.fs.normalize(vim.fn.fnamemodify(dir, ":p")):gsub("/$", "")
    context.request("dev/workspace/addTree", { workspace = w.name, path = path }, function(err, r)
      if err or not r then
        local message = err and err.message or "no answer"
        if message:find("unknown method", 1, true) or message:find("unknown field", 1, true) then
          message = "this daemon cannot link a local clone: update it and :DevRestart"
        end
        return util.notify(("cannot add %s: %s"):format(util.tilde(path), message), vim.log.levels.ERROR)
      end
      util.notify(("%s is a tree of %s now"):format(util.tilde(val(r.tree) or path), w.name))
      ws().load()
    end, true)
  end)
end

local function add_pr(w)
  input(("dev add to %s: PR (owner/name#123 or URL)> "):format(w.name), nil, function(ref)
    if ref then
      context.open({ ref = ref, workspace = w.name })
    end
  end)
end

--- Sends `method` with `params`; a refusal that says `force` is shown and can be overridden
--- with two more answers, the second naming `name` and what goes. `done()` once it went.
local function forcing(method, params, name, what, done)
  context.request(method, params, function(err)
    if not err then
      return done()
    end
    local message = err.message or vim.inspect(err)
    if params.force or not message:find("force", 1, true) then
      return util.notify(message, vim.log.levels.ERROR)
    end
    util.notify(message, vim.log.levels.WARN)
    local why = message:gsub("; [%w ]*with force.*$", "")
    util.confirm(("dev: %s. Go on anyway?"):format(why), "go on anyway", function()
      util.confirm(("dev: really lose %s of %s? It cannot be undone"):format(what, name), "yes, lose it", function()
        params.force = true
        forcing(method, params, name, what, done)
      end)
    end)
  end, true)
end

--- Leaves the directories under `gone` if the editor is in one: to the home directory.
local function leave(gone)
  for _, dir in ipairs(gone) do
    local here = context.here()
    if here == dir or conn.under(dir, here) then
      return context.switch(vim.fs.normalize(vim.uv.os_homedir()), here)
    end
  end
end

local function rename(w)
  input(("dev rename %s to> "):format(w.name), w.name, function(name)
    if not name or name == w.name then
      return
    end
    context.request(
      "dev/workspace/rename",
      { workspace = ws().named(w) and w.name or w.home, name = name },
      function(err)
        if err then
          return util.notify(err.message or vim.inspect(err), vim.log.levels.ERROR)
        end
        util.notify(("%s is named %s now"):format(w.name, name))
        ws().load()
      end,
      true
    )
  end)
end

local function delete(w)
  local made = vim.tbl_filter(function(t)
    return t.path ~= w.home
  end, w.trees)
  local goes = { "its sessions" }
  if #made > 0 then
    goes[#goes + 1] = ("its trees %s"):format(table.concat(
      vim.tbl_map(function(t)
        return util.tilde(t.path)
      end, made),
      ", "
    ))
  end
  local stays = w.kind == "adopted" and (" (%s stays)"):format(util.tilde(w.home)) or ""
  local question = ("dev: delete the workspace %s? %s go%s"):format(w.name, table.concat(goes, " and "), stays)
  util.confirm(question, "delete", function()
    local params = { workspace = ws().named(w) and w.name or w.home, confirm = true }
    forcing("dev/workspace/delete", params, w.name, table.concat(goes, " and "), function()
      local gone = vim.tbl_map(function(t)
        return t.path
      end, made)
      if w.kind ~= "adopted" then
        gone[#gone + 1] = w.home
      end
      leave(gone)
      util.notify("deleted the workspace " .. w.name)
      ws().load()
      context.load()
    end)
  end)
end

--- Removes the tree `t` from the workspace `w` once confirmed: from disk too when dev made it.
local function remove_tree(w, t)
  -- A clone linked where it was stays on disk: only the link goes.
  local question = t.linked
      and ("dev: unlink the tree %s from %s? It stays on disk as it is"):format(util.tilde(t.path), w.name)
    or ("dev: remove the tree %s from %s? It goes from disk if dev made it"):format(util.tilde(t.path), w.name)
  local open = require("dev.pr.checks").open_in(t)
  if #open > 0 then
    question = ("%s. %s still open there and leave%s the workspace with it"):format(
      question,
      #open == 1 and ("PR #%d is"):format(open[1]) or ("PRs #%s are"):format(table.concat(open, ", #")),
      #open == 1 and "s" or ""
    )
  end
  util.confirm(question, "remove", function()
    forcing("dev/workspace/removeTree", { path = t.path }, util.tilde(t.path), "its work", function()
      -- The editor stays in the workspace when it was in the tree.
      local here = context.here()
      if (here == t.path or conn.under(t.path, here)) and w.home ~= t.path and vim.uv.fs_stat(w.home) then
        context.switch(w.home, here)
      else
        leave({ t.path })
      end
      context.settle({ t.path })
      util.notify(("%s the tree %s from %s"):format(t.linked and "unlinked" or "removed", util.tilde(t.path), w.name))
      ws().load()
    end)
  end)
end

M.remove_tree = remove_tree

--- Asks which workspace to change, then what to do with it: rename, delete, remove a tree.
function M.manage()
  if not ws().can() then
    return
  end
  local sessions = require("dev.sessions")
  sessions.choose(ws().list() or {}, {
    prompt = "dev workspace to change> ",
    kind = "dev.workspace.manage",
    format_item = function(w)
      return ("%s  %s"):format(w.name, util.tilde(w.home))
    end,
  }, function(w)
    if not w then
      return
    end
    local actions = { { ("rename %s"):format(w.name), rename }, { ("delete %s"):format(w.name), delete } }
    for _, t in ipairs(ws().named(w) and w.trees or {}) do
      if t.path ~= w.home then
        actions[#actions + 1] = {
          ("%s the tree %s"):format(t.linked and "unlink" or "remove", util.tilde(t.path)),
          function()
            remove_tree(w, t)
          end,
        }
      end
    end
    sessions.choose(actions, {
      prompt = ("dev workspace %s> "):format(w.name),
      kind = "dev.workspace.action",
      format_item = function(a)
        return a[1]
      end,
    }, function(a)
      if a then
        a[2](w)
      end
    end)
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
  elseif e.kind == "new_workspace" then
    return M.new_workspace()
  elseif e.kind == "add_branch" then
    return add_branch(e.workspace)
  elseif e.kind == "add_pr" then
    return add_pr(e.workspace)
  elseif e.kind == "add_clone" then
    return add_clone(e.workspace)
  elseif e.kind == "manage" then
    return M.manage()
  elseif e.kind == "loading" then
    return M.pick()
  elseif e.kind == "workspace" then
    local w = e.workspace
    if w.missing then
      return util.notify(util.tilde(w.home) .. " is gone", vim.log.levels.WARN)
    end
    local cur = current_named()
    local l = w.kind == "context" and w.trees[1] and w.trees[1].stack[1]
    if l and cur and cur.home ~= w.home then
      return open_asking({ repo = w.trees[1].repo, number = l.pr, branch = not l.pr and l.branch or nil }, w.name)
    end
    return switch_to(M.landing_of(w))
  elseif e.kind == "tree" then
    return go_tree(e.workspace, e.path)
  elseif e.kind == "link" then
    return go_tree(e.workspace, e.path, e.link)
  elseif e.kind == "pr" then
    if ws().supported() then
      return open_asking({ repo = e.pr.repo, number = e.pr.number }, ("%s#%d"):format(e.pr.repo, e.pr.number))
    end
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

--- Whether the fzf here listens on a Unix socket (0.66 and later): an older one refuses the
--- option, and its list then stays as it was opened.
local listens
local function can_listen()
  if listens == nil then
    -- fzf-lua can run another binary than `fzf` (skim): no `fzf` is no socket.
    local ran, out = pcall(function()
      return vim.system({ "fzf", "--version" }, { text = true }):wait()
    end)
    local major, minor = (ran and out.stdout or ""):match("^(%d+)%.(%d+)")
    major, minor = tonumber(major) or 0, tonumber(minor) or 0
    listens = major > 0 or minor >= 66
  end
  return listens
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
  local live = can_listen()
  M.reloading = live
      and function()
        local fresh = texts(make(), picked)
        vim.fn.writefile(fresh, file)
        reload(sock, file)
      end
    or nil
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
    fzf_opts = { ["--tiebreak"] = "index", ["--multi"] = false, ["--listen"] = live and sock or nil },
    actions = {
      default = function(selected, o)
        local ref = context.reference(o and o.last_query)
        if ref then
          return open_asking({ ref = ref }, ref)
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
    return open_asking({ ref = vim.trim(arg) }, vim.trim(arg))
  end
  local function make()
    local listed, prs, err = context.lists()
    if ws().supported() then
      return M.workspace_entries(ws().list(), prs, err, current_home())
    end
    return M.entries(listed, prs, err, context.here())
  end
  local ok, fzf = pcall(require, "fzf-lua")
  local show
  function show()
    local prompt = ws().supported() == false and "dev PR> " or "dev workspace> "
    if ok and type(fzf) == "table" and fzf.fzf_exec then
      local function reload()
        if M.reloading then
          M.reloading()
        end
      end
      context.on_list, ws().on_list = reload, reload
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
  local _, prs = context.lists()
  if not prs and not context.prs_asking() then
    context.fetch_prs(false, function() end)
  end
  local listed = context.lists()
  if listed and (ws().supported() == false or ws().list()) then
    -- Their state may have changed since: an open fzf-lua list follows.
    context.load()
    if ws().supported() then
      ws().load()
    end
    return show()
  end
  local waiting = 2
  local function ready()
    waiting = waiting - 1
    if waiting == 0 then
      show()
    end
  end
  context.load(ready)
  if ws().supported() == false then
    return ready()
  end
  ws().load(ready)
end

return M
