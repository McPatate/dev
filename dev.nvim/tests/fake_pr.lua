-- PR handlers of the fake dev-ls, for tests/pr_test.lua. GitHub and the daemon's contexts are a
-- JSON file at $DEV_FAKE_PR that the test writes and the fake of every root reads and updates:
-- `{ main, contexts, prs, prs_error?, number, url, viewer, threads, pending, body?, next,
-- diff = { [path] = { first, last } }, remove_refusal?, sweep?, submit_error? }`.

local function load()
  local f = assert(io.open(assert(vim.env.DEV_FAKE_PR), "r"))
  local s = vim.json.decode(f:read("*a"))
  f:close()
  return s
end

local function save(s)
  local f = assert(io.open(vim.env.DEV_FAKE_PR, "w"))
  f:write(vim.json.encode(s))
  f:close()
end

local function find(list, field, value)
  for i, x in ipairs(list) do
    if x[field] == value then
      return x, i
    end
  end
end

local handlers = {}

handlers["dev/prs"] = function(s)
  if s.prs_error then
    return nil, s.prs_error
  end
  for _, pr in ipairs(s.prs) do
    local c = find(s.contexts, "number", pr.number)
    pr.context = c and c.path or nil
  end
  return { prs = s.prs }
end

handlers["dev/contexts"] = function(s)
  return { main = s.main, contexts = s.contexts }
end

handlers["dev/context/open"] = function(s, p)
  local c = find(s.contexts, "number", p.number)
  if c then
    return { path = c.path }
  end
  local pr = find(s.prs, "number", p.number)
  local path = ("%s/.dev/pr-%d"):format(s.main, p.number)
  local r = vim.system({ "git", "-C", s.main, "worktree", "add", "-q", path, pr.branch }):wait()
  if r.code ~= 0 then
    return nil, r.stderr
  end
  table.insert(s.contexts, { number = p.number, path = path, branch = pr.branch, dirty = false, ahead = 0, behind = 0 })
  return { path = path }
end

handlers["dev/context/remove"] = function(s, p)
  local c, i = find(s.contexts, "number", p.number)
  if not c then
    return nil, ("there is no context for PR #%d"):format(p.number)
  end
  if s.remove_refusal and not p.force then
    return nil, s.remove_refusal
  end
  vim.system({ "git", "-C", s.main, "worktree", "remove", "--force", c.path }):wait()
  table.remove(s.contexts, i)
  return vim.empty_dict()
end

handlers["dev/context/sweep"] = function(s)
  for _, n in ipairs(s.sweep.removed) do
    local c, i = find(s.contexts, "number", n)
    if i then
      vim.system({ "git", "-C", s.main, "worktree", "remove", "--force", c.path }):wait()
      table.remove(s.contexts, i)
    end
  end
  return s.sweep
end

handlers["dev/pr/threads"] = function(s)
  return { number = s.number, url = s.url, viewer = s.viewer, threads = s.threads, reviews = {} }
end

handlers["dev/pr/pending"] = function(s)
  return { comments = s.pending, body = s.body, number = s.number }
end

local function add(s, c)
  s.next = s.next + 1
  c.id = "p" .. s.next
  table.insert(s.pending, c)
  return { id = c.id }
end

handlers["dev/pr/comment"] = function(s, p)
  local range = s.diff[p.path]
  local first = p.start_line ~= vim.NIL and p.start_line or p.line
  if not (range and first >= range[1] and p.line <= range[2]) then
    return nil,
      ("%s:%d (head side) is not in the PR's diff: GitHub takes comments on the lines its diff shows"):format(
        p.path,
        p.line
      )
  end
  return add(s, { path = p.path, line = p.line, start_line = p.start_line, side = p.side, body = p.body })
end

handlers["dev/pr/reply"] = function(s, p)
  local t = find(s.threads, "id", p.thread)
  return add(s, { path = t.path, line = t.line, side = t.side, body = p.body, in_reply_to = t.id })
end

handlers["dev/pr/edit"] = function(s, p)
  find(s.pending, "id", p.id).body = p.body
  return vim.empty_dict()
end

handlers["dev/pr/discard"] = function(s, p)
  local _, i = find(s.pending, "id", p.id)
  table.remove(s.pending, i)
  return vim.empty_dict()
end

handlers["dev/pr/body"] = function(s, p)
  s.body = p.body ~= "" and p.body or nil
  return vim.empty_dict()
end

handlers["dev/pr/submit"] = function(s, p)
  if p.confirm ~= true then
    return nil, "submitting posts the review on GitHub: ask the user, then send confirm: true"
  end
  if s.submit_error then
    return nil, s.submit_error
  end
  s.pending, s.body = {}, nil
  return { url = s.url .. "#pullrequestreview-1" }
end

handlers["dev/pr/resolve"] = function(s, p)
  if p.confirm ~= true then
    return nil, "resolving a thread changes it on GitHub: ask the user, then send confirm: true"
  end
  find(s.threads, "id", p.thread).resolved = p.resolved
  return vim.empty_dict()
end

return function(requests)
  for method, fn in pairs(handlers) do
    requests[method] = function(params)
      local s = load()
      local result, err = fn(s, params)
      save(s)
      return result, err
    end
  end
end
