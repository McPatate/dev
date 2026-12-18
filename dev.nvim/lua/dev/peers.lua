--- Workspaces of the other hosts' daemons (the local daemon's peers, see `dev peer`): their
--- conversations are had from here, relayed by the local daemon. Such a workspace goes by
--- `dev://NAME/path`, `/path` being its directory on that host; its files are not here.
local conn = require("dev.client")

local val = conn.val

local M = {}

local function notify(msg, level)
  vim.notify("dev: " .. msg, level or vim.log.levels.INFO)
end

--- The host and the path there of the workspace `root` of a peer; nil for a local one.
function M.parse(root)
  local host, path = tostring(root):match("^dev://([^/]+)(/.*)$")
  return host, path
end

--- What a peer's workspace `root` is called: `home:/srv/proj`; nil for a local one.
function M.label(root)
  local host, path = M.parse(root)
  return host and ("%s:%s"):format(host, path) or nil
end

--- Shows the conversation of the peer's workspace `root` and makes it the one the editor's
--- commands act on, whatever file is open, until `M.leave`.
function M.open(root)
  if not M.parse(root) then
    return notify("not a workspace of a peer: " .. tostring(root), vim.log.levels.WARN)
  end
  conn.pinned = root
  conn.ensure(root)
  require("dev.panel").open(root)
  notify(("in %s · :DevPeer! to come back to the local workspace"):format(M.label(root)))
end

--- Back to the workspace of the files open here.
function M.leave()
  local was = conn.pinned
  if not was then
    return notify("in no workspace of a peer")
  end
  conn.pinned = nil
  local panel = require("dev.panel")
  if panel.is_open(was) then
    panel.open(conn.root())
  end
  notify("back in the local workspace")
end

--- The GitHub repository and the branch checked out of the git tree at `tree`, as
--- `owner/name@branch`; nil when it has none.
local function checked_out(tree)
  local function git(...)
    local out = vim.system({ "git", ... }, { cwd = tree, text = true }):wait()
    return out.code == 0 and vim.trim(out.stdout) or ""
  end
  local repo = git("remote", "get-url", "origin"):match("github%.com[:/]([^/]+/[^/]+)$")
  local branch = git("branch", "--show-current")
  if repo and branch ~= "" then
    return ("%s@%s"):format(repo:gsub("%.git$", ""), branch)
  end
end

--- `vim.ui.input`, typed into at once: a box opened as a picker closes is left in normal
--- mode by it.
local function input(opts, cb)
  vim.ui.input(opts, cb)
  local function insert()
    local floating = vim.api.nvim_win_get_config(0).relative ~= ""
    if floating and vim.bo.buftype == "prompt" and vim.fn.mode() ~= "i" then
      vim.cmd("startinsert!")
    end
  end
  vim.schedule(insert)
  vim.defer_fn(insert, 60)
end

--- Makes a workspace on peer `host`, then `cb(root)`. Its name is asked, then where the work
--- happens: a directory there (made when it does not exist), or a branch of a GitHub
--- repository as `owner/name@branch`, cloned there. `like` is the default of the latter.
local function create(host, cb, like)
  input({ prompt = ("dev: name of the new workspace on %s: "):format(host) }, function(name)
    name = name and vim.trim(name) or ""
    if name == "" then
      return
    end
    local opts = {
      prompt = ("dev: its directory on %s, or owner/name@branch to clone there: "):format(host),
      default = like or "~/Documents/work/" .. name,
    }
    input(opts, function(where)
      where = where and vim.trim(where) or ""
      if where == "" then
        return
      end
      local params = { host = host, name = name }
      local repo, branch = where:match("^([%w._-]+/[%w._-]+)@(%S+)$")
      if repo then
        params.repo, params.branch = repo, branch
        notify(("cloning %s on %s…"):format(repo, host))
      elseif where:sub(1, 1) == "/" or where:sub(1, 2) == "~/" then
        params.adopt, params.make = where, true
      else
        return notify("a path there (absolute, or under ~/) or owner/name@branch is needed", vim.log.levels.WARN)
      end
      conn.request(M.local_root(), "dev/workspace/create", params, function(err, made)
        if err then
          return notify(err.message or vim.inspect(err), vim.log.levels.ERROR)
        end
        cb(("dev://%s%s"):format(host, val(made.home)))
      end, true)
    end)
  end)
end

--- Asks each reachable peer for its workspaces, then `cb(items)`: `{ host, root?, name?, state? }`,
--- one without a root for each peer, to make a workspace there.
local function list(peers, cb)
  local items, waiting = {}, #peers
  local function done()
    waiting = waiting - 1
    if waiting == 0 then
      cb(items)
    end
  end
  for _, p in ipairs(peers) do
    local seen = {}
    local function add(root, name, state)
      if not seen[root] then
        seen[root] = true
        items[#items + 1] = { host = p.name, root = root, name = name, state = state }
      end
    end
    -- The workspaces it has, then the directories with a conversation going on.
    conn.request(M.local_root(), "dev/workspaces", { host = p.name }, function(_, listed)
      for _, w in ipairs(listed and val(listed.workspaces) or {}) do
        add(("dev://%s%s"):format(p.name, w.home), val(w.name))
      end
      conn.request(M.local_root(), "dev/roots", { host = p.name }, function(err, res)
        for _, r in ipairs(not err and res and val(res.roots) or {}) do
          add(r.root, val(r.name), val(r.state))
        end
        items[#items + 1] = { host = p.name }
        done()
      end, true)
    end, true)
  end
end

--- The local workspace of the current buffer, whatever workspace of a peer the editor is in:
--- what is asked of the local daemon about its peers goes through its client.
function M.local_root()
  return conn.home(conn.tree())
end

--- Asks for a workspace of a peer, one to make there included (`like` what `create` takes)
--- unless `existing`, then `cb(root)`.
local function choose(prompt, cb, like, existing)
  conn.request(M.local_root(), "dev/peers", {}, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon has no peers: update it and :DevRestart"
      end
      return notify(message, vim.log.levels.WARN)
    end
    local all = val(res.peers) or {}
    local up = vim.tbl_filter(function(p)
      return p.state == "connected"
    end, all)
    if #up == 0 then
      return notify(#all == 0 and "no peer declared: see `dev peer add`" or "no peer is reachable: see `dev peer list`")
    end
    list(up, function(items)
      if existing then
        items = vim.tbl_filter(function(item)
          return item.root ~= nil
        end, items)
        if #items == 0 then
          return notify("the peers have no workspace")
        end
      end
      require("dev.sessions").choose(items, {
        prompt = prompt,
        kind = "dev.peers",
        format_item = function(item)
          if not item.root then
            return ("%s  new workspace…"):format(item.host)
          end
          local _, path = M.parse(item.root)
          local name = item.name and item.name .. "  " or ""
          return ("%s  %s%s%s"):format(item.host, name, path or item.root, item.state and "  " .. item.state or "")
        end,
      }, function(item)
        if not item then
          return
        elseif item.root then
          return cb(item.root)
        end
        create(item.host, cb, like)
      end)
    end)
  end, true)
end

--- Says the peers the local daemon has, each with the state of its link.
function M.status()
  conn.request(M.local_root(), "dev/peers", {}, function(err, res)
    if err then
      return notify(err.message or vim.inspect(err), vim.log.levels.WARN)
    end
    local peers = val(res.peers) or {}
    if #peers == 0 then
      return notify("no peer declared: see `dev peer add`")
    end
    local lines = {}
    for _, p in ipairs(peers) do
      local state = val(p.error) and ("%s: %s"):format(p.state, p.error) or p.state
      lines[#lines + 1] = ("%s  %s  %s%s"):format(p.name, p.url, state, val(p.prefer) and "  preferred" or "")
    end
    notify("peers\n" .. table.concat(lines, "\n"))
  end, true)
end

--- Picks a workspace of a peer to go to, or makes one there.
function M.pick()
  choose("dev peer workspaces> ", M.open)
end

--- Deletes a workspace of a peer, picked and confirmed: its sessions and the trees dev made
--- for it there go. What holds work a deletion would lose is said, and asked about again.
function M.delete()
  local util = require("dev.pr.util")
  choose("dev: delete which workspace of a peer> ", function(root)
    local host, path = M.parse(root)
    local label = M.label(root)
    local params = { host = host, workspace = path, confirm = true }
    local function ask()
      conn.request(M.local_root(), "dev/workspace/delete", params, function(err)
        if not err then
          if conn.pinned == root then
            M.leave()
          end
          return notify("deleted the workspace " .. label)
        end
        local message = err.message or vim.inspect(err)
        if params.force or not message:find("force", 1, true) then
          return notify(message, vim.log.levels.ERROR)
        end
        local why = message:gsub("; [%w ]*with force.*$", "")
        util.confirm(("dev: %s. Lose that? It cannot be undone"):format(why), "yes, lose it", function()
          params.force = true
          ask()
        end)
      end, true)
    end
    local question = ("dev: delete the workspace %s? Its sessions and the trees dev made for it go"):format(label)
    util.confirm(question, "delete", ask)
  end, nil, true)
end

--- Takes over a session of a peer, as far as it is mirrored here: a session of the local
--- workspace goes on from its conversation. For when the peer cannot be reached; the one there
--- is closed once it is, so that the two do not go on side by side.
function M.takeover()
  if conn.pinned then
    return notify("in a workspace of a peer: :DevPeer! first, the takeover is made in a local one")
  end
  local root = M.local_root()
  conn.request(root, "dev/mirror/kept", {}, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = "this daemon lists no mirrored session: update it and :DevRestart"
      end
      return notify(message, vim.log.levels.WARN)
    end
    local kept = val(res.sessions) or {}
    if #kept == 0 then
      return notify("no session of a peer is mirrored here")
    end
    require("dev.sessions").choose(kept, {
      prompt = "dev: take over which session of a peer> ",
      kind = "dev.peers",
      format_item = function(s)
        return ("%s  %s  %s%s"):format(s.peer, s.root, s.name, val(s.reached) and "" or "  unreachable")
      end,
    }, function(s)
      if not s then
        return
      end
      local there = ("%s of %s:%s"):format(s.name, s.peer, s.root)
      local reached = val(s.reached) and ("%s is reachable: :DevPeer goes to that session. "):format(s.peer) or ""
      local question = ("dev: %stake over %s here? The one there is closed once %s is reached"):format(
        reached,
        there,
        s.peer
      )
      require("dev.pr.util").confirm(question, "take over", function()
        local params = { root = root, mode = "takeover", peer = s.peer, from = s.root, source = s.name }
        conn.request(root, "dev/session/create", params, function(refused, entry)
          if refused then
            return notify(refused.message or vim.inspect(refused), vim.log.levels.WARN)
          end
          require("dev.sessions").made(root, entry)
          notify(
            ("%s goes on here as %s: what it changed in its files there is not here unless pushed"):format(
              there,
              val(entry.name)
            )
          )
        end, true)
      end)
    end)
  end, true)
end

--- What of the git tree at `tree` is on this host alone, in words; nil when nothing is, or
--- when it is no git tree.
local function unpushed(tree)
  local function git(...)
    local out = vim.system({ "git", ... }, { cwd = tree, text = true }):wait()
    return out.code == 0 and vim.trim(out.stdout) or nil
  end
  local status = git("status", "--porcelain")
  if not status then
    return nil
  end
  local parts = {}
  local files = status == "" and 0 or #vim.split(status, "\n")
  if files > 0 then
    parts[#parts + 1] = ("%d uncommitted file%s"):format(files, files == 1 and "" or "s")
  end
  local ahead = git("rev-list", "--count", "@{upstream}..HEAD")
  if not ahead then
    parts[#parts + 1] = "a branch that was never pushed"
  elseif ahead ~= "0" then
    parts[#parts + 1] = ("%s unpushed commit%s"):format(ahead, ahead == "1" and "" or "s")
  end
  return #parts > 0 and table.concat(parts, " and ") or nil
end

--- Moves the session shown of the local workspace to a workspace of a peer: its conversation
--- goes ahead of the first prompt of a session there, and the one here says where it went.
--- The files are git's to move: what is not pushed stays here, which is said first.
function M.move()
  if conn.pinned then
    return notify("in a workspace of a peer: :DevPeer! first, a session of this host is what moves")
  end
  local root, tree = M.local_root(), conn.tree()
  local session = require("dev.sessions").current_name(root)
  local function failed(err)
    notify(err.message or vim.inspect(err), vim.log.levels.WARN)
  end
  conn.request(root, "dev/session/handover", { root = root, session = session }, function(err, handed)
    if err then
      return failed(err)
    end
    choose(("dev: move %s to> "):format(session), function(dest)
      local function go()
        local params = { root = dest, seed = handed.seed, from = handed.from, agent = val(handed.agent) }
        conn.request(dest, "dev/session/receive", params, function(refused, made)
          if refused then
            return failed(refused)
          end
          local to = ("%s of %s"):format(val(made.name), M.label(dest))
          conn.request(root, "dev/session/moved", { root = root, session = session, to = to }, function()
            M.open(dest)
            notify(("%s moved: it goes on as %s"):format(session, to))
          end, true)
        end, true)
      end
      local left = unpushed(tree)
      if not left then
        return go()
      end
      local prompt = ("dev: %s stay%s on this host. Move the conversation anyway?"):format(
        left,
        left:find(" and ", 1, true) and "" or "s"
      )
      vim.ui.select({ "move", "cancel" }, { prompt = prompt, kind = "dev.confirm" }, function(choice)
        if choice == "move" then
          go()
        end
      end)
    end, checked_out(tree))
  end, true)
end

--- What this host is called next to the peers' names.
local function here()
  return (vim.uv.os_gethostname():match("^[^.]+") or "here"):lower()
end

--- Asks the daemon of `host` (the local one for nil) for `method`; `cb(result)`, a failure is said.
local function ask(host, method, params, cb)
  params.host = host
  conn.request(M.local_root(), method, params, function(err, res)
    if err then
      local message = err.message or vim.inspect(err)
      if message:find("unknown method", 1, true) then
        message = ("the daemon of %s is too old for this: update it and :DevRestart"):format(host or "this host")
      end
      return notify(message, vim.log.levels.ERROR)
    end
    cb(res)
  end, true)
end

--- The hosts a session of the workspace `root` could run on besides its own: `cb(hosts, from)`,
--- each `{ host?, label }` (no `host` for this one), `from` the host of `root` (nil for this one).
local function others(root, cb)
  local from = M.parse(root)
  conn.request(M.local_root(), "dev/peers", {}, function(err, res)
    local hosts = {}
    if from then
      hosts[1] = { label = ("%s, this host"):format(here()) }
    end
    for _, p in ipairs(not err and res and val(res.peers) or {}) do
      if p.state == "connected" and p.name ~= from then
        hosts[#hosts + 1] = { host = p.name, label = p.name }
      end
    end
    cb(hosts, from)
  end, true)
end

--- Asks for a session of the workspace of `root` among those that run on the other hosts, in
--- their workspace of the same name, and shows it.
function M.sessions(root)
  local sessions = require("dev.sessions")
  others(root, function(hosts, from)
    if #hosts == 0 then
      return notify("no other host is reachable: see `dev peer list`", vim.log.levels.WARN)
    end
    local _, path = M.parse(root)
    path = path or root
    ask(from, "dev/workspaces", {}, function(listed)
      local name, mine
      for _, w in ipairs(val(listed.workspaces) or {}) do
        if w.home == path then
          name, mine = val(w.name), w
        end
      end
      if not name then
        return notify("the sessions of other hosts are those of a named workspace: this is none", vim.log.levels.WARN)
      end
      local of = val(mine.of)
      local items, waiting = {}, #hosts
      local function done()
        waiting = waiting - 1
        if waiting > 0 then
          return
        elseif #items == 0 then
          return notify(("no session of %s on another host"):format(name))
        end
        sessions.choose(items, {
          prompt = ("dev sessions of %s elsewhere> "):format(name),
          kind = "dev.session.elsewhere",
          format_item = function(item)
            return ("%s  %s  %s"):format(item.label, item.session.name, val(item.session.state) or "")
          end,
        }, function(item)
          if not item then
            return
          elseif item.host then
            M.open(item.root)
          else
            conn.pinned = nil
            conn.ensure(item.root)
            require("dev.panel").open(item.root)
          end
          sessions.made(item.root, item.session)
        end)
      end
      for _, dest in ipairs(hosts) do
        M.linked(from, path, of, dest.host, function(home)
          if not home then
            return done()
          end
          local there = dest.host and ("dev://%s%s"):format(dest.host, home) or home
          conn.request(M.local_root(), "dev/session/list", { root = there }, function(err, res)
            for _, e in ipairs(not err and res and val(res.sessions) or {}) do
              items[#items + 1] = { host = dest.host, label = dest.label, root = there, session = e }
            end
            done()
          end, true)
        end)
      end
    end)
  end)
end

--- The home, on the host `there` (nil for this one), of the workspace that goes with the one at
--- `path` of the host `from`, whose `of` says which workspace it holds sessions for, if any: the
--- one made there for it, the one it was made for, or another made for the same one. `cb(home?)`.
--- Workspaces go together by that link, never by their names.
function M.linked(from, path, of, there, cb)
  local function id_of(host, k)
    conn.request(M.local_root(), "dev/host", { host = host }, function(err, res)
      k(not err and res and val(res.id) or nil)
    end, true)
  end
  id_of(from, function(mine)
    id_of(there, function(theirs)
      conn.request(M.local_root(), "dev/workspaces", { host = there }, function(err, res)
        for _, w in ipairs(not err and res and val(res.workspaces) or {}) do
          local wof = val(w.of)
          local made_for_it = wof and mine and wof.host == mine and wof.home == path
          local it_was_made_for = of and theirs and of.host == theirs and of.home == w.home
          local same_origin = of and wof and of.host == wof.host and of.home == wof.home
          if made_for_it or it_was_made_for or same_origin then
            return cb(w.home)
          end
        end
        cb(nil)
      end, true)
    end)
  end)
end

--- Makes a session of the workspace of `root` on another host than its own: blank (`opts.blank`),
--- or a fork of the session shown, whose conversation goes ahead of its first prompt. It works
--- there in a tree of its own, on a new branch that starts at what a tree of `root` has checked
--- out and targets that tree's branch: the two hosts never share a branch. The commits GitHub
--- does not have go along; what is not committed stays.
function M.elsewhere(root, opts)
  opts = opts or {}
  local sessions = require("dev.sessions")
  local source = sessions.current_name(root)
  others(root, function(hosts, from)
    if #hosts == 0 then
      return notify("no other host to run it on: see `dev peer add` and `dev peer list`", vim.log.levels.WARN)
    end
    local _, path = M.parse(root)
    path = path or root
    local function on(dest)
      ask(from, "dev/workspaces", {}, function(listed)
        local workspace
        for _, w in ipairs(val(listed.workspaces) or {}) do
          if w.home == path then
            workspace = w
          end
        end
        if not workspace then
          return notify("a session elsewhere is for a named workspace: this is none", vim.log.levels.WARN)
        end
        local trees = vim.tbl_filter(function(t)
          return val(t.repo) and not val(t.session)
        end, val(workspace.trees) or {})
        if #trees == 0 then
          return notify("the workspace has no tree of a GitHub repository to start from", vim.log.levels.WARN)
        end
        -- From what `tree` has checked out, or with `upstream` from the default branch of its
        -- repository as GitHub has it: nothing of this host goes along then.
        local function from_tree(tree, upstream)
          ask(from, "dev/tree/head", { path = tree.path, bundle = not upstream }, function(head)
            local base = val(head.branch)
            if upstream then
              base = val(head.default)
              if not base then
                return notify(
                  ("%s does not know the default branch of %s"):format(tree.path, tree.repo),
                  vim.log.levels.WARN
                )
              end
            end
            if not base then
              return notify(
                ("%s is on no branch: nothing for the new branch to target"):format(tree.path),
                vim.log.levels.WARN
              )
            end
            local prompt = ("dev: new branch on %s, from %s: "):format(dest.label, base)
            local default = ("%s-%s"):format(base, dest.host or here())
            input({ prompt = prompt, default = default }, function(branch)
              branch = branch and vim.trim(branch) or ""
              if branch == "" then
                return
              end
              local function made_workspace(theirs)
                notify(("making the tree of %s on %s…"):format(branch, dest.label))
                local add = { workspace = theirs, repo = tree.repo, branch = branch, base = base }
                if not upstream then
                  add.start, add.bundle = head.head, val(head.bundle)
                end
                -- Its base, as this host names it: the other one follows it from there. The
                -- default branch is followed on GitHub.
                ask(from, "dev/host", {}, function(host)
                  if not upstream then
                    add.from = { host = host.id, tree = tree.path, branch = base }
                  end
                  ask(dest.host, "dev/workspace/addTree", add, function(added)
                    local home = val(added.workspace)
                    local there = dest.host and ("dev://%s%s"):format(dest.host, home) or home
                    local function show(entry)
                      if dest.host then
                        M.open(there)
                      else
                        conn.pinned = nil
                        conn.ensure(there)
                        require("dev.panel").open(there)
                      end
                      sessions.made(there, entry)
                      notify(
                        ("%s runs on %s, in %s on %s, which targets %s"):format(
                          val(entry.name),
                          dest.label,
                          val(added.tree),
                          branch,
                          base
                        )
                      )
                    end
                    if opts.blank then
                      return conn.request(
                        there,
                        "dev/session/create",
                        { root = there, mode = "blank" },
                        function(err, entry)
                          if err then
                            return notify(err.message or vim.inspect(err), vim.log.levels.ERROR)
                          end
                          show(entry)
                        end,
                        true
                      )
                    end
                    conn.request(root, "dev/session/handover", { root = root, session = source }, function(err, handed)
                      if err then
                        return notify(err.message or vim.inspect(err), vim.log.levels.WARN)
                      end
                      local where = ("[This session is a fork that runs on another host. It works in the tree %s, on the branch %s, which was cut from %s and targets it.]"):format(
                        val(added.tree),
                        branch,
                        base
                      )
                      local params = {
                        root = there,
                        seed = handed.seed .. "\n\n" .. where,
                        from = handed.from,
                        agent = val(handed.agent),
                        fork = true,
                      }
                      conn.request(there, "dev/session/receive", params, function(refused, entry)
                        if refused then
                          return notify(refused.message or vim.inspect(refused), vim.log.levels.ERROR)
                        end
                        show(entry)
                      end, true)
                    end, true)
                  end)
                end)
              end
              -- Its workspace there is this one's own: found by where this one is, never by
              -- its name, which a workspace of that host may have for something else.
              ask(from, "dev/host", {}, function(mine)
                local of = { host = mine.id, home = path, name = workspace.name }
                ask(dest.host, "dev/workspace/create", { name = workspace.name, of = of }, function(made)
                  ask(dest.host, "dev/host", {}, function(their)
                    local satellite = { host = their.id, home = val(made.home) }
                    ask(
                      from,
                      "dev/workspace/satellite",
                      { workspace = workspace.name, satellite = satellite },
                      function()
                        made_workspace(val(made.name))
                      end
                    )
                  end)
                end)
              end)
            end)
          end)
        end
        -- The default branch of each repository first, then what each tree has checked out.
        local starts, listed_repo = {}, {}
        for _, t in ipairs(trees) do
          if not listed_repo[t.repo] then
            listed_repo[t.repo] = true
            starts[#starts + 1] = { tree = t, default = true }
          end
        end
        for _, t in ipairs(trees) do
          starts[#starts + 1] = { tree = t }
        end
        sessions.choose(starts, {
          prompt = "dev: start its branch from> ",
          kind = "dev.session.tree",
          format_item = function(s)
            if s.default then
              return ("%s  its default branch, as GitHub has it"):format(s.tree.repo)
            end
            local branch = val(s.tree.branch)
            local name = vim.fs.basename(s.tree.path)
            return branch and ("%s  %s"):format(name, branch) or name
          end,
        }, function(s)
          if s then
            from_tree(s.tree, s.default)
          end
        end)
      end)
    end
    if #hosts == 1 then
      return on(hosts[1])
    end
    sessions.choose(hosts, {
      prompt = "dev: run the new session on> ",
      kind = "dev.workspace.host",
      format_item = function(h)
        return h.label
      end,
    }, function(h)
      if h then
        on(h)
      end
    end)
  end)
end

return M
