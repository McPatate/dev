local uv = vim.uv

local M = {}

---@type table<string, string[]>
local cache = {}

--- File of `kind` ("prompts" or "drafts") for `root` (a root, or a session's draft id), under
--- the state directory.
local function path(kind, root)
  local dir = vim.fs.joinpath(vim.fn.stdpath("state"), "dev", kind)
  vim.fn.mkdir(dir, "p")
  return vim.fs.joinpath(dir, (root:gsub("[/\\:]", "%%")))
end

--- Writes `data` to `file` and syncs it to disk when `sync`; returns an error message on failure.
local function write(file, flags, data, sync)
  local fd, err = uv.fs_open(file, flags, 384)
  if not fd then
    return err
  end
  local _, werr = uv.fs_write(fd, data)
  if sync and not werr then
    _, werr = uv.fs_fsync(fd)
  end
  uv.fs_close(fd)
  return werr
end

--- Every prompt sent for `root`, oldest first.
---@return string[]
function M.list(root)
  local list = cache[root]
  if list then
    return list
  end
  list = {}
  local f = io.open(path("prompts", root), "r")
  if f then
    for line in f:lines() do
      local ok, entry = pcall(vim.json.decode, line)
      if ok and type(entry) == "table" and type(entry.text) == "string" then
        list[#list + 1] = entry.text
      end
    end
    f:close()
  end
  cache[root] = list
  return list
end

--- Records `text` as sent for `root`, on disk before returning. Returns an error message when
--- the text could not be stored.
function M.add(root, text)
  local list = M.list(root)
  list[#list + 1] = text
  local line = vim.json.encode({ time = os.time(), text = text }) .. "\n"
  return write(path("prompts", root), "a", line, true)
end

--- Stores the unsent `text` of the input of `root`; an empty text removes the draft.
function M.save_draft(root, text)
  local file = path("drafts", root)
  if text == "" then
    uv.fs_unlink(file)
    return
  end
  return write(file, "w", text, false)
end

--- Moves the stored draft of `from` to `to`, replacing any; for a session renamed.
function M.move_draft(from, to)
  local file = path("drafts", from)
  if uv.fs_stat(file) then
    uv.fs_rename(file, path("drafts", to))
  end
end

--- The stored draft of `root`, nil without one.
---@return string?
function M.draft(root)
  local f = io.open(path("drafts", root), "r")
  if not f then
    return nil
  end
  local text = f:read("*a")
  f:close()
  return text ~= "" and text or nil
end

return M
