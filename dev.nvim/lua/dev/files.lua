--- Files of a peer's workspace, opened here: a buffer named `dev://NAME/path/of/file` is read
--- from that host and written back to it, through the local daemon (see `dev.peers`). Such a
--- buffer is a file buffer for the rest of the plugin: the review walks it as a local one.
local api = vim.api
local conn = require("dev.client")

local val = conn.val

local M = {}

--- How long a read or a write waits for the peer, in milliseconds.
M.TIMEOUT = 5000

--- Hosts dev's own buffers are named after (`dev://activity/…`): never a peer's files.
local OWN =
  { activity = true, input = true, agents = true, top = true, pr = true, checks = true, ["review-tree"] = true }

local function notify(msg, level)
  vim.notify("dev: " .. msg, level or vim.log.levels.INFO)
end

--- Whether `name` is a file of a peer.
function M.is(name)
  -- A peer's name, as the daemon takes them.
  local host = name:match("^dev://([%w_-]+)/")
  return host ~= nil and not OWN[host]
end

--- The root of a peer the file `name` is in: the innermost of those the editor has a client
--- for, else its directory.
function M.root_of(name)
  local best
  for _, c in ipairs(vim.lsp.get_clients({ name = "dev" })) do
    local dir = c.root_dir
    if dir and conn.under(dir, name) and (not best or #dir > #best) then
      best = dir
    end
  end
  if conn.pinned and conn.under(conn.pinned, name) and (not best or #conn.pinned > #best) then
    best = conn.pinned
  end
  return best or vim.fs.dirname(name)
end

--- The root of `name` and its path under it.
local function place(name)
  local root = M.root_of(name)
  return root, name:sub(#root + 2)
end

--- Asks the daemon and waits for its answer: `result, error message`.
local function call(root, method, params)
  local client = conn.ensure(root)
  if not client then
    return nil, "no dev client"
  end
  vim.wait(M.TIMEOUT, function()
    return client.initialized or client:is_stopped()
  end, 10)
  local res, err = client:request_sync(method, params, M.TIMEOUT)
  if not res then
    return nil, err == "timeout" and "the peer did not answer" or tostring(err)
  elseif res.err then
    return nil, res.err.message or vim.inspect(res.err)
  end
  return res.result
end

--- The lines of `text`, and whether its last one ends.
local function lines_of(text)
  local lines = vim.split(text, "\n", { plain = true })
  local ended = lines[#lines] == ""
  if ended then
    lines[#lines] = nil
  end
  return lines, ended
end

--- Sets `buf` to `text` as a file just read: unmodified, with nothing to undo.
local function fill(buf, text)
  local lines, ended = lines_of(text)
  local levels = vim.bo[buf].undolevels
  vim.bo[buf].undolevels = -1
  api.nvim_buf_set_lines(buf, 0, -1, false, lines)
  vim.bo[buf].undolevels = levels
  vim.bo[buf].endofline = ended or #lines == 0
  vim.bo[buf].modified = false
end

local function read(ev)
  local buf, name = ev.buf, ev.match
  if not M.is(name) then
    return
  end
  -- Written by dev, and no file of this host: what looks for one leaves it alone.
  vim.bo[buf].buftype, vim.bo[buf].swapfile = "acwrite", false
  local root, path = place(name)
  local res, err = call(root, "dev/file/read", { root = root, path = path })
  -- Not written back over the file as long as it was not read.
  vim.b[buf].dev_unread = res == nil or nil
  if not res then
    return notify(("%s was not read: %s"):format(name, err), vim.log.levels.ERROR)
  end
  local text = val(res.text)
  fill(buf, text or "")
  if not text then
    notify(("%s is a new file"):format(name))
  end
  api.nvim_exec_autocmds("BufReadPost", { buf = buf, modeline = false })
end

local function write(ev)
  local buf, name = ev.buf, ev.match
  if not M.is(name) then
    return
  elseif name ~= api.nvim_buf_get_name(buf) then
    return notify("a file of a peer is written under its own name", vim.log.levels.WARN)
  elseif vim.b[buf].dev_unread then
    return notify(("%s was not read: :edit it again before writing"):format(name), vim.log.levels.ERROR)
  end
  local lines = api.nvim_buf_get_lines(buf, 0, -1, false)
  local text = table.concat(lines, "\n")
  if #text > 0 and (vim.bo[buf].endofline or vim.bo[buf].fixendofline) then
    text = text .. "\n"
  end
  local root, path = place(name)
  local res, err = call(root, "dev/file/write", { root = root, path = path, text = text })
  if not res then
    return notify(("%s was not written: %s"):format(name, err), vim.log.levels.ERROR)
  end
  vim.bo[buf].modified = false
  api.nvim_exec_autocmds("BufWritePost", { buf = buf, modeline = false })
end

--- Reads `buf` again from its host when it has no change of its own, as `:checktime` does a
--- local file; without waiting.
function M.reload(buf)
  local name = api.nvim_buf_get_name(buf)
  if not (M.is(name) and api.nvim_buf_is_loaded(buf)) or vim.bo[buf].modified or vim.b[buf].dev_unread then
    return
  end
  local root, path = place(name)
  local tick = api.nvim_buf_get_changedtick(buf)
  conn.request(root, "dev/file/read", { root = root, path = path }, function(err, res)
    local text = not err and res and val(res.text)
    if not text or not api.nvim_buf_is_loaded(buf) or api.nvim_buf_get_changedtick(buf) ~= tick then
      return
    end
    local now = api.nvim_buf_get_lines(buf, 0, -1, false)
    if not vim.deep_equal(now, (lines_of(text))) then
      local views = {}
      for _, win in ipairs(vim.fn.win_findbuf(buf)) do
        views[win] = api.nvim_win_call(win, vim.fn.winsaveview)
      end
      fill(buf, text)
      for win, view in pairs(views) do
        api.nvim_win_call(win, function()
          vim.fn.winrestview(view)
        end)
      end
      api.nvim_exec_autocmds("FileChangedShellPost", { buf = buf, modeline = false })
    end
  end, true)
end

--- [`M.reload`] for the files of peers shown in a window.
function M.refresh()
  local seen = {}
  for _, win in ipairs(api.nvim_list_wins()) do
    local buf = api.nvim_win_get_buf(win)
    if not seen[buf] then
      seen[buf] = true
      M.reload(buf)
    end
  end
end

--- Picks a file of the peer's workspace the editor is in and opens it.
function M.pick()
  local root = conn.pinned
  if not root then
    return notify("in no workspace of a peer: :DevPeer goes to one")
  end
  conn.request(root, "dev/file/list", { root = root }, function(err, res)
    if err then
      return
    end
    local files = val(res.files) or {}
    if #files == 0 then
      return notify("no file there yet")
    end
    local prompt = ("dev: file of %s"):format(require("dev.peers").label(root))
    vim.ui.select(files, { prompt = prompt, kind = "dev.files" }, function(path)
      if path then
        vim.cmd.edit(vim.fn.fnameescape(root .. "/" .. path))
      end
    end)
  end)
end

function M.setup()
  local group = api.nvim_create_augroup("dev.files", { clear = true })
  -- Nested: the filetype and what hangs on it are set by autocommands of their own.
  api.nvim_create_autocmd("BufReadCmd", { group = group, pattern = "dev://*", nested = true, callback = read })
  api.nvim_create_autocmd("BufWriteCmd", { group = group, pattern = "dev://*", nested = true, callback = write })
end

return M
