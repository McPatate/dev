local api = vim.api
local conn = require("dev.client")

local M = {}

M.MAX_ITEMS = 50
--- Milliseconds language servers get to answer `workspace/symbol` before the menu shows.
M.SYMBOL_TIMEOUT = 300
--- Milliseconds the file list of a root is reused.
M.FILES_TTL = 5000
--- The second part of the input buffers' filetype (`markdown.dev-input`).
M.FILETYPE = "dev-input"

local NAME = "dev-mention"
local FILE_KIND = vim.lsp.protocol.CompletionItemKind.File
local REFERENCE_KIND = vim.lsp.protocol.CompletionItemKind.Reference
-- Not a function: blink.cmp would add brackets after one.
local COMMAND_KIND = vim.lsp.protocol.CompletionItemKind.Keyword
-- Display cells of a command's hint and description in the menu; the documentation has them whole.
local HINT_WIDTH = 24
local DESCRIPTION_WIDTH = 50

---@type table<string, { list: string[], at: integer }>
local files = {}

--- Calls `cb` with the files of `root` that git tracks or does not ignore, relative to it.
local function list_files(root, cb)
  local cached = files[root]
  if cached and vim.uv.now() - cached.at < M.FILES_TTL then
    return cb(cached.list)
  end
  local cmd = { "git", "-C", root, "ls-files", "--cached", "--others", "--exclude-standard" }
  vim.system(
    cmd,
    { text = true },
    vim.schedule_wrap(function(res)
      local list = res.code == 0 and vim.split(res.stdout, "\n", { plain = true, trimempty = true }) or {}
      files[root] = { list = list, at = vim.uv.now() }
      cb(list)
    end)
  )
end

--- Calls `cb` once with the `workspace/symbol` results for `query` of the language servers
--- working on files of `root`, as `{ name, path, line }[]` with paths relative to `root`.
local function list_symbols(root, query, cb)
  local clients = vim.tbl_filter(function(c)
    return c.name ~= NAME
      and c.name ~= "dev"
      and c.root_dir ~= nil
      and (c.root_dir == root or conn.under(root, c.root_dir))
      and c:supports_method("workspace/symbol")
  end, vim.lsp.get_clients())
  if query == "" or #clients == 0 then
    return cb({})
  end
  local found, pending, done = {}, #clients, false
  local function finish()
    if not done then
      done = true
      cb(found)
    end
  end
  for _, client in ipairs(clients) do
    client:request("workspace/symbol", { query = query }, function(_, result)
      for _, s in ipairs(result or {}) do
        local path = s.location and s.location.uri and vim.uri_to_fname(s.location.uri)
        if path and conn.under(root, path) then
          found[#found + 1] = {
            name = s.containerName and s.containerName ~= "" and (s.containerName .. "::" .. s.name) or s.name,
            path = path:sub(#root + 2),
            line = s.location.range and s.location.range.start.line + 1,
          }
        end
      end
      pending = pending - 1
      if pending == 0 then
        finish()
      end
    end)
  end
  vim.defer_fn(finish, M.SYMBOL_TIMEOUT)
end

local function cut(text, width)
  text = vim.trim((tostring(text):gsub("%s+", " ")))
  return api.nvim_strwidth(text) > width and vim.fn.strcharpart(text, 0, width - 1) .. "…" or text
end

--- The slash commands of the agent of conversation `key` matching `query`, typed after the `/` that starts
--- the prompt, as completion items replacing `range`.
local function commands(key, query, range)
  local list = conn.states[key] and conn.states[key].commands or {}
  local names = vim.tbl_map(function(c)
    return c.name
  end, list)
  local by_name = {}
  for _, c in ipairs(list) do
    by_name[c.name] = c
  end
  local items = {}
  for _, name in ipairs(query == "" and names or vim.fn.matchfuzzy(names, query)) do
    local c = by_name[name]
    local hint, description = conn.val(c.hint), conn.val(c.description)
    local doc = { ("`/%s%s`"):format(name, hint and " " .. hint or "") }
    if description then
      doc[2] = description
    end
    items[#items + 1] = {
      label = "/" .. name,
      labelDetails = {
        detail = hint and " " .. cut(hint, HINT_WIDTH) or nil,
        description = description and cut(description, DESCRIPTION_WIDTH) or nil,
      },
      kind = COMMAND_KIND,
      documentation = { kind = "markdown", value = table.concat(doc, "\n\n") },
      filterText = "/" .. query,
      sortText = ("%04d"):format(#items),
      textEdit = { range = range, newText = "/" .. name .. (hint and " " or "") },
    }
    if #items >= M.MAX_ITEMS then
      break
    end
  end
  return { isIncomplete = true, items = items }
end

--- Answers `textDocument/completion` in an input buffer: after an `@` that starts a word, the
--- files of the root matching what follows it, then the symbols language servers find for it;
--- after a `/` that starts the prompt, the agent's slash commands.
local function complete(root, params, callback)
  local empty = { isIncomplete = false, items = {} }
  local buf = vim.uri_to_bufnr(params.textDocument.uri)
  local row, col = params.position.line, params.position.character
  local line = api.nvim_buf_get_lines(buf, row, row + 1, false)[1] or ""
  local at, query = line:sub(1, col):match("()@([^%s@]*)$")
  if not at or (at > 1 and not line:sub(at - 1, at - 1):match("[%s%p]")) then
    local command = row == 0 and line:sub(1, col):match("^/([^%s@/]*)$")
    if command then
      local range = { start = { line = 0, character = 0 }, ["end"] = { line = 0, character = col } }
      -- The commands of the session of the input buffer: its agent's.
      return callback(nil, commands(vim.b[buf].dev_conv or root, command, range))
    end
    return callback(nil, empty)
  end
  local range = { start = { line = row, character = at - 1 }, ["end"] = { line = row, character = col } }
  -- The word typed next must not stick to the mention.
  local space = line:sub(col + 1, col + 1):match("^%s$") and "" or " "
  -- Matching is done here, on every keystroke: the same filter text on every item keeps the
  -- client from filtering them again by prefix.
  local filter = "@" .. query
  -- An isolated session's agent works in its worktree: its files, relative to it.
  local sessions = require("dev.sessions")
  local key = vim.b[buf].dev_conv
  root = key and sessions.worktree(sessions.entry(key)) or root
  list_files(root, function(list)
    local paths = query == "" and list or vim.fn.matchfuzzy(list, query)
    list_symbols(root, query, function(symbols)
      local items = {}
      for i = 1, math.min(#paths, M.MAX_ITEMS) do
        items[#items + 1] = {
          label = paths[i],
          kind = FILE_KIND,
          filterText = filter,
          sortText = ("%04d"):format(#items),
          textEdit = { range = range, newText = "@" .. paths[i] .. space },
        }
      end
      for i = 1, math.min(#symbols, M.MAX_ITEMS) do
        local s = symbols[i]
        local where = s.line and ("%s:%d"):format(s.path, s.line) or s.path
        items[#items + 1] = {
          label = s.name,
          labelDetails = { description = where },
          kind = REFERENCE_KIND,
          filterText = filter,
          sortText = ("%04d"):format(#items),
          textEdit = { range = range, newText = ("@%s (%s)%s"):format(s.name, where, space) },
        }
      end
      callback(nil, { isIncomplete = true, items = items })
    end)
  end)
end

--- An in-process language server for the input buffer of `root`, offering completion on `@`
--- and on a `/` that starts the prompt.
local function server(root)
  return function()
    local closing, last_id = false, 0
    return {
      request = function(method, params, callback)
        if method == "initialize" then
          callback(nil, {
            capabilities = {
              positionEncoding = "utf-8",
              -- The others keep the menu open on the punctuation of a path or a command name,
              -- which both menus take for the end of the word.
              completionProvider = { triggerCharacters = { "@", "/", ".", "-", ":" } },
            },
            serverInfo = { name = NAME },
          })
        elseif method == "textDocument/completion" then
          complete(root, params, callback)
        else
          callback(nil, nil)
        end
        -- The client tracks requests by id: one already in use is dropped.
        last_id = last_id + 1
        return true, last_id
      end,
      notify = function(method)
        if method == "exit" then
          closing = true
        end
        return true
      end,
      is_closing = function()
        return closing
      end,
      terminate = function()
        closing = true
      end,
    }
  end
end

--- Shows the items of client `id` in `buf` through blink.cmp when it is installed, else
--- through Neovim's own menu; no other completion either way, the prompt is prose.
local function use_menu(buf, id)
  local ok, blink = pcall(require, "blink.cmp.config")
  if ok then
    -- An entry for one part of a compound filetype replaces blink's default sources, and this
    -- server is the only language server of the buffer.
    blink.sources.per_filetype[M.FILETYPE] = { "lsp" }
    return
  end
  vim.b[buf].completion = false
  -- Nothing is inserted until an item is picked, whatever the user's global setting.
  vim.bo[buf].completeopt = "menu,menuone,noselect"
  vim.lsp.completion.enable(true, id, buf, { autotrigger = true })
end

--- Turns on `@` mentions in input buffer `buf` of `root`: a completion menu opened by typing
--- `@`. The menu is chosen on the first insert, when a lazy-loaded blink.cmp is there.
function M.attach(buf, root)
  local id = vim.lsp.start({ name = NAME, cmd = server(root), root_dir = root }, { bufnr = buf, silent = true })
  if id then
    api.nvim_create_autocmd("InsertEnter", {
      buf = buf,
      once = true,
      callback = function()
        use_menu(buf, id)
      end,
    })
  end
end

return M
