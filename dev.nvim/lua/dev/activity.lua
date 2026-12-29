local api = vim.api

local M = {}

-- `ns` holds the marks that track tool-call, plan and permission lines; `hl_ns` holds highlights.
local ns = api.nvim_create_namespace("dev.activity")
local hl_ns = api.nvim_create_namespace("dev.activity.hl")
-- `pending_ns` holds the prompts sent but not taken yet, as virtual lines under the last line.
local pending_ns = api.nvim_create_namespace("dev.activity.pending")

local function val(x)
  if x == vim.NIL then
    return nil
  end
  return x
end

--- The views by conversation key (see `dev.sessions`); every function below takes one.
---@type table<string, table>
local views = {}

--- The conversations whose view went with its buffer.
local gone = {}

--- Wipes the buffer named `name` but `keep`, if any: one unloaded by `:bdelete` keeps its name.
local function free_name(name, keep)
  for _, b in ipairs(api.nvim_list_bufs()) do
    if b ~= keep and api.nvim_buf_get_name(b) == name then
      pcall(api.nvim_buf_delete, b, { force = true })
    end
  end
end
M.free_name = free_name

-- Display cells of a tool call's description shown while the cursor is not on its line.
local TOOL_WIDTH = 60

-- Item of a work block that stands for a run of thought lines.
local THOUGHT = {}

-- Lines of a pending prompt shown before the rest is summed up.
local PENDING_LINES = 5

-- Milliseconds the streamed text waits to be written with the chunks that follow it.
M.FRAME = 40

-- Markdown injections of the conversation: Neovim's own but html's, which is combined and so
-- makes every change scan the whole conversation.
local INJECTIONS = [[
(fenced_code_block
  (info_string
    (language) @injection.language)
  (code_fence_content) @injection.content)

([
  (inline)
  (pipe_table_cell)
] @injection.content
  (#set! injection.language "markdown_inline"))
]]

local inline_highlights

--- The markdown_inline highlights of the conversation: the user's, but bracketed text that is
--- not a link (`[slow]`, `arr[i]`, a shortcut link to the parser) keeps its brackets. The query
--- text differs from the shared one by a comment, so that the patterns disabled here are those
--- of a query of its own (`query.parse` caches by text). Nil when there is no such query.
local function inline_query()
  if inline_highlights ~= nil then
    return inline_highlights or nil
  end
  inline_highlights = false
  local files = vim.treesitter.query.get_files("markdown_inline", "highlights")
  if #files == 0 then
    return nil
  end
  local text = table.concat(
    vim.tbl_map(function(f)
      return table.concat(vim.fn.readfile(f), "\n")
    end, files),
    "\n"
  ) .. "\n; dev conversation\n"
  local sample = "[x]"
  local ok, query = pcall(vim.treesitter.query.parse, "markdown_inline", text)
  local parsed, trees = pcall(function()
    return vim.treesitter.get_string_parser(sample, "markdown_inline"):parse()
  end)
  if not (ok and parsed) then
    return nil
  end
  local shortcut = {}
  for pattern, match, metadata in query:iter_matches(trees[1]:root(), sample) do
    for id, nodes in pairs(match) do
      local parent = nodes[1]:parent()
      local conceal = metadata.conceal or metadata[id] and metadata[id].conceal
      if conceal and parent and parent:type() == "shortcut_link" then
        shortcut[pattern] = true
      end
    end
  end
  for pattern in pairs(shortcut) do
    query.query:disable_pattern(pattern)
  end
  inline_highlights = text
  return text
end

local block_highlights

--- The markdown highlights of the conversation: the user's, but a code fence's line is not
--- concealed whole (`conceal_lines`), only its text. A window with lines concealed whole is
--- drawn again entirely whenever any window's status line changes (a statusline plugin does on
--- every keystroke), which flickers. Nil when there is no such query.
local function block_query()
  if block_highlights ~= nil then
    return block_highlights or nil
  end
  block_highlights = false
  local files = vim.treesitter.query.get_files("markdown", "highlights")
  if #files == 0 then
    return nil
  end
  local text = table.concat(
    vim.tbl_map(function(f)
      return table.concat(vim.fn.readfile(f), "\n")
    end, files),
    "\n"
  )
  text = text:gsub('%(#set! conceal_lines ""%)', "")
  if not pcall(vim.treesitter.query.parse, "markdown", text) then
    return nil
  end
  block_highlights = text
  return text
end

-- Lines a markdown tree of the conversation holds before the next prompt starts another one.
local REGION_LINES = 400

-- End of a treesitter range that has none.
local OPEN = 2 ^ 32 - 1

-- Tools that run a subagent, by the agent's name for them.
local AGENT_TOOLS = { Agent = true, Task = true }

local tool_icons = { pending = "○", in_progress = "●", completed = "✓", failed = "✗", stopped = "■" }
local tool_hl = {
  pending = "DevPending",
  in_progress = "DevRunning",
  completed = "DevDone",
  failed = "DevFailed",
  stopped = "DevFooter",
}

--- The answers to the permission requests of each conversation, which the daemon does not
--- replay: by key, by the tool call asked about, `{ id, text }[]`.
local answered = {}
--- The tool call each permission request shown is about, by key and request id.
local asked_about = {}

-- How far the background of the user's prompts goes from Normal's background to its
-- foreground: enough to tell them from the agent's text in any colorscheme, light or dark.
local PROMPT_TINT = 0.07

--- `Normal`'s background tinted towards its foreground; nil when the colorscheme sets neither
--- (a transparent background, for one).
local function prompt_background()
  local normal = api.nvim_get_hl(0, { name = "Normal", link = false })
  if not (normal.bg and normal.fg) then
    return nil
  end
  local out = 0
  for shift = 16, 0, -8 do
    local bg, fg = bit.band(bit.rshift(normal.bg, shift), 255), bit.band(bit.rshift(normal.fg, shift), 255)
    out = out * 256 + math.floor(bg + (fg - bg) * PROMPT_TINT + 0.5)
  end
  return out
end

function M.highlights()
  local band = prompt_background()
  if band then
    local comment = api.nvim_get_hl(0, { name = "Comment", link = false })
    api.nvim_set_hl(0, "DevPrompt", { bg = band, default = true })
    api.nvim_set_hl(0, "DevPromptStat", { bg = band, fg = comment.fg, default = true })
    local special = api.nvim_get_hl(0, { name = "Special", link = false })
    api.nvim_set_hl(0, "DevPromptAttachment", { bg = band, fg = special.fg, default = true })
  else
    api.nvim_set_hl(0, "DevPrompt", { link = "CursorLine", default = true })
    api.nvim_set_hl(0, "DevPromptStat", { link = "Comment", default = true })
    api.nvim_set_hl(0, "DevPromptAttachment", { link = "Special", default = true })
  end
  if vim.o.background == "dark" then
    for group, color in pairs({ DevPromptMark = "#ffab82", DevRunning = "#ffab82", DevDone = "#a6e6db" }) do
      api.nvim_set_hl(0, group, { fg = color, default = true })
    end
  end
  local links = {
    DevPromptMark = "Title",
    DevFooter = "Comment",
    DevThought = "Comment",
    DevPending = "Comment",
    DevRunning = "DiagnosticWarn",
    DevDone = "DiagnosticOk",
    DevFailed = "DiagnosticError",
    DevError = "DiagnosticError",
    DevPermission = "DiagnosticInfo",
    DevPermissionHint = "Comment",
    DevFold = "Comment",
    DevPendingPrompt = "Comment",
    DevCompaction = "DiagnosticHint",
    DevFollowOn = "DiagnosticOk",
    DevFollowOff = "DiagnosticWarn",
    DevMessage = "Special",
    DevMessageText = "Normal",
    DevMessageHint = "Comment",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

--- `n` tokens in a few characters: 850, 1.3k, 12k.
function M.compact(n)
  if n < 1000 then
    return tostring(n)
  elseif n < 10000 then
    return ("%.1fk"):format(math.floor(n / 100) / 10)
  end
  return ("%dk"):format(math.floor(n / 1000))
end

local function oneline(s)
  return (tostring(s):gsub("\r?\n", " "))
end

local function rel(root, path)
  if path:sub(1, #root + 1) == root .. "/" then
    return path:sub(#root + 2)
  end
  return path
end

local function reset(v)
  v.tools, v.marks, v.perms = {}, {}, {}
  -- The marks of the tool call lines of every turn by id; `v.tools` holds the running turn's.
  v.tool_marks = {}
  v.plan, v.stream, v.empty, v.work_above = nil, nil, true, nil
  v.blocks, v.block, v.folds = {}, nil, nil
  v.prompts, v.pending, v.expanded = {}, {}, nil
  -- The marks of `v.prompts` by the number of the turn they started.
  v.turns = {}
  -- The ids of the tool calls that run a live subagent.
  v.live = {}
  v.regions = {}
  -- The prompts with a code fence, `{ first, last }` marks: left out of the markdown trees.
  v.fenced = {}
  v.compactions = {}
  -- The attachments of the prompts that fold: `{ mark, last, label, prefix, fold?, folded? }`.
  v.attachments = {}
  -- The lines of the messages other sessions sent here, by message id: `{ mark, delivery }`.
  v.messages = {}
end

local function done(t)
  return not t.live and (t.status == "completed" or t.status == "failed" or t.status == "stopped")
end

--- Adds `item` (a tool call or THOUGHT) at `row` to the open work block, opening one if needed.
--- A work block is a run of consecutive thought and tool-call lines; its lines above the first
--- unfinished tool call are one fold, so that only what is still running stays on screen.
local function block_add(v, row, item)
  local b = v.block
  if not b then
    b = { mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, { right_gravity = false }), items = {} }
    v.block = b
    v.blocks[#v.blocks + 1] = b
  end
  b.items[#b.items + 1] = item
  if item ~= THOUGHT then
    item.block = b
  end
end

--- Closes the open work block at the last line; call before appending anything else.
local function block_end(v)
  local b = v.block
  if b then
    b.last = api.nvim_buf_set_extmark(v.buf, ns, api.nvim_buf_line_count(v.buf) - 1, 0, {})
    v.block = nil
  end
end

local function mark_row(v, mark)
  return api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1]
end

--- The fold of block `b` as `{ first, last, block, count }`, with 1-based lines and `count`
--- the number of the block's items inside the fold; false when it has none. Kept once the
--- block is closed and all its items are done.
local function block_fold(v, b)
  if b.fold ~= nil then
    return b.fold
  end
  local first = mark_row(v, b.mark) + 1
  local last = b.last and mark_row(v, b.last) + 1 or api.nvim_buf_line_count(v.buf)
  local count = 0
  for _, item in ipairs(b.items) do
    if item ~= THOUGHT and not done(item) then
      last = mark_row(v, item.mark)
      break
    end
    count = count + 1
  end
  -- The prompts that wait are drawn under the last line, which a closed fold would hide with
  -- them: that line stays out of the fold while some wait.
  local held = #v.pending > 0 and last == api.nvim_buf_line_count(v.buf)
  if held then
    last = last - 1
    local item = b.items[count]
    if item and item ~= THOUGHT and mark_row(v, item.mark) >= last then
      count = count - 1
    end
  end
  local f = last >= first and { first, last, b, count }
  if b.last and count == #b.items and not held then
    b.fold = f
  end
  return f
end

--- The fold of attachment `a` of a prompt, as `{ first, last, attach = a }`.
local function attachment_fold(v, a)
  if not a.fold then
    a.fold = { mark_row(v, a.mark) + 1, mark_row(v, a.last) + 1, attach = a }
  end
  return a.fold
end

--- Recomputes the folds of the view (`v.folds`, in line order); returns the range of lines
--- whose folding changed, as `lo, hi` (nil when none did), and the first lines of new folds.
local function refold(v)
  local list, lo, hi, new = {}, nil, nil, {}
  -- Attachments are never inside a work block: put in line order between them.
  local ai, atts = 1, v.attachments
  local function attachments_before(row)
    while atts[ai] do
      local f = attachment_fold(v, atts[ai])
      if row and f[1] > row then
        return
      end
      list[#list + 1] = f
      if not atts[ai].folded then
        atts[ai].folded = true
        new[#new + 1] = f[1]
        lo, hi = math.min(lo or f[1], f[1]), math.max(hi or f[2], f[2])
      end
      ai = ai + 1
    end
  end
  for _, b in ipairs(v.blocks) do
    local f = block_fold(v, b)
    if f and atts[ai] then
      attachments_before(f[1])
    end
    local first, last = f and f[1] or 0, f and f[2] or -1
    local old = b.shown
    if not old or old[1] ~= first or old[2] ~= last then
      for _, r in ipairs({ old or { first, last }, { first, last } }) do
        if r[2] >= r[1] then
          lo, hi = math.min(lo or r[1], r[1]), math.max(hi or r[2], r[2])
        end
      end
      b.shown = { first, last }
    end
    if f then
      list[#list + 1] = f
      if not b.folded then
        b.folded = true
        new[#new + 1] = first
      end
    end
  end
  attachments_before(nil)
  v.folds = list
  return lo, hi, new
end

--- The fold of the view that holds line `lnum`, if any.
local function fold_at(v, lnum)
  if not v.folds then
    refold(v)
  end
  local list = v.folds
  local lo, hi = 1, #list
  while lo <= hi do
    local mid = math.floor((lo + hi) / 2)
    local f = list[mid]
    if lnum < f[1] then
      hi = mid - 1
    elseif lnum > f[2] then
      lo = mid + 1
    else
      return f
    end
  end
end

--- 'foldexpr' of a conversation window.
function M.foldexpr()
  local v = views[vim.b.dev_conv]
  local f = v and fold_at(v, vim.v.lnum)
  if not f then
    return "0"
  end
  return f[1] == vim.v.lnum and ">1" or "1"
end

--- 'foldtext' of a conversation window: what the folded part of a work block did.
function M.foldtext()
  local v = views[vim.b.dev_conv]
  local fold = v and fold_at(v, vim.v.foldstart)
  if not (fold and fold[1] == vim.v.foldstart) then
    return vim.fn.foldtext()
  end
  local a = fold.attach
  if a and a.plain then
    return { { a.prefix .. a.label, "DevFooter" } }
  end
  if a then
    -- In the band of the prompt, across the window.
    local pad = api.nvim_win_get_width(0) - api.nvim_strwidth(a.prefix .. a.label)
    return {
      { a.prefix, a.prefix == "❯ " and "DevPromptMark" or "DevPrompt" },
      { a.label, "DevPromptAttachment" },
      { (" "):rep(math.max(0, pad)), "DevPrompt" },
    }
  end
  local b = fold[3]
  local order, counts, failed = {}, {}, 0
  for i = 1, fold[4] do
    local item = b.items[i]
    local label = item == THOUGHT and "thought" or item.agent and "agent" or item.tool_kind or "tool"
    if not counts[label] then
      order[#order + 1] = label
    end
    counts[label] = (counts[label] or 0) + 1
    if item ~= THOUGHT and item.status == "failed" then
      failed = failed + 1
    end
  end
  local parts = {}
  for i, label in ipairs(order) do
    parts[i] = ("%s %d"):format(label, counts[label])
  end
  local text = "▸ " .. table.concat(parts, " · ")
  if v.block == b and v.stream == "thought" and b.items[#b.items] == THOUGHT and fold[4] == #b.items then
    text = text .. "  thinking…"
  end
  local chunks = { { text, "DevFold" } }
  if failed > 0 then
    chunks[2] = { ("  ✗ %d failed"):format(failed), "DevFailed" }
  end
  return chunks
end

local expand, update_follow, align

--- The tool call on the cursor line of the current window, if any.
local function tool_at_cursor(v)
  local row = api.nvim_win_get_cursor(0)[1] - 1
  local tool
  for _, m in ipairs(api.nvim_buf_get_extmarks(v.buf, ns, { row, 0 }, { row, -1 }, {})) do
    tool = tool or v.marks[m[1]]
  end
  return tool
end

local function open_location(v)
  local root = v.root
  local tool = tool_at_cursor(v)
  local loc = tool and tool.locations and tool.locations[1]
  if not loc then
    return
  end
  local path = loc.path
  if path:sub(1, 1) ~= "/" then
    path = root .. "/" .. path
  end
  local panel = require("dev.panel")
  local target = panel.editor_win(vim.fn.win_getid(vim.fn.winnr("#")))
  if target then
    api.nvim_set_current_win(target)
  else
    panel.new_editor_win()
  end
  vim.cmd.edit(vim.fn.fnameescape(path))
  local line = val(loc.line)
  if line then
    pcall(api.nvim_win_set_cursor, 0, { line, 0 })
  end
end

--- The view of `v.key` is gone with its buffer: the next one is rebuilt from the daemon's replay.
local function lost(v)
  if views[v.key] ~= v then
    return
  end
  views[v.key], gone[v.key] = nil, true
  v.chunks = nil
  if v.timer and not v.timer:is_closing() then
    v.timer:close()
  end
end

-- Set where the regions are made, below.
local check_regions

-- Neovim's highlighter stops drawing a buffer for good once a parse it started took longer
-- than 'redrawtime': it waits for that parse, which is over. A window of a conversation that is
-- drawn finds it so and has it start again; what was parsed is kept, so it gets there.
api.nvim_set_decoration_provider(api.nvim_create_namespace("dev.activity.revive"), {
  on_win = function(_, _, buf)
    if not vim.b[buf].dev_conv then
      return false
    end
    local highlighter = vim.treesitter.highlighter.active[buf]
    if not (highlighter and highlighter.parsing) then
      return false
    end
    local parser = highlighter.tree
    if parser and parser._ranges_being_parsed and next(parser._ranges_being_parsed) == nil then
      highlighter.parsing = false
      vim.schedule(function()
        if api.nvim_buf_is_valid(buf) then
          api.nvim__redraw({ buf = buf, valid = false, flush = false })
        end
      end)
    end
    return false
  end,
})

local function view(key)
  local v = views[key]
  if v and api.nvim_buf_is_loaded(v.buf) then
    return v
  end
  if v then
    lost(v)
  end
  local replay = v ~= nil or gone[key]
  gone[key] = nil
  local root = require("dev.sessions").root_of(key)
  v = { key = key, root = root, buf = api.nvim_create_buf(false, true) }
  reset(v)
  views[key] = v
  local buf = v.buf
  local name = require("dev.sessions").bufname("dev://activity", key)
  free_name(name, buf)
  api.nvim_buf_set_name(buf, name)
  vim.bo[buf].bufhidden = "hide"
  vim.b[buf].dev_panel = true
  api.nvim_create_autocmd("BufUnload", {
    buf = buf,
    callback = function()
      lost(v)
      -- `:bdelete` leaves it unloaded: wipe it, after the windows it was in have closed.
      vim.schedule(function()
        if api.nvim_buf_is_valid(buf) and vim.v.exiting == vim.NIL then
          pcall(api.nvim_buf_delete, buf, { force = true })
        end
      end)
    end,
  })
  if replay then
    vim.schedule(function()
      require("dev.client").subscribe(key)
    end)
  end
  -- Before the filetype: a `vim.treesitter.start` of the user's on FileType then keeps these.
  local ok, parser = pcall(vim.treesitter.get_parser, buf, "markdown", { injections = { markdown = INJECTIONS } })
  if ok and parser then
    pcall(
      vim.treesitter.highlighter.new,
      parser,
      { queries = { markdown = block_query(), markdown_inline = inline_query() } }
    )
    -- A parse the highlighter started can leave a region with another one's lines (see
    -- `same_rows`), with no edit to follow: looked at once the parses of this tick are done.
    parser:register_cbs({
      on_changedtree = function()
        if v.checking then
          return
        end
        v.checking = true
        vim.schedule(function()
          v.checking = nil
          if api.nvim_buf_is_valid(buf) then
            check_regions(v)
          end
        end)
      end,
    })
  end
  vim.bo[buf].filetype = "markdown"
  vim.bo[buf].modifiable = false
  vim.b[buf].dev_root = root
  vim.b[buf].dev_conv = key
  vim.keymap.set("n", "<CR>", function()
    local held = M.held_at(key, api.nvim_win_get_cursor(0)[1] - 1)
    if held then
      require("dev.sessions").held_action(key, held)
    elseif vim.fn.foldclosed(".") ~= -1 then
      vim.cmd("normal! zo")
    else
      open_location(v)
    end
  end, { buf = buf, desc = "dev: open the fold or the tool call location" })
  vim.keymap.set("n", "<Tab>", function()
    pcall(vim.cmd, "normal! za")
  end, { buf = buf, desc = "dev: toggle the fold" })
  vim.keymap.set("n", "q", function()
    require("dev.panel").close()
  end, { buf = buf, desc = "dev: close the panel" })
  -- Its window has a jump list of its own, that leads nowhere else.
  vim.keymap.set("n", "<C-o>", function()
    require("dev.panel").back()
  end, { buf = buf, desc = "dev: back to the editor window" })
  api.nvim_create_autocmd("CursorMoved", {
    buf = buf,
    callback = function()
      local view = api.nvim_win_call(0, vim.fn.winsaveview)
      local shown = v.expanded
      expand(v, tool_at_cursor(v))
      vim.fn.winrestview(view)
      -- The last line shown whole wraps: what is under it (the prompts that wait) stays in view.
      if v.expanded ~= shown and api.nvim_win_get_cursor(0)[1] >= api.nvim_buf_line_count(buf) then
        align(api.nvim_get_current_win(), true)
      end
      update_follow(v)
    end,
  })
  -- Following depends on the window the user is in.
  api.nvim_create_autocmd({ "WinEnter", "WinLeave" }, {
    buf = buf,
    callback = function()
      vim.schedule(function()
        update_follow(v)
      end)
    end,
  })
  -- Any window: one scrolled without being entered (mouse) has no buffer-local event.
  api.nvim_create_autocmd("WinScrolled", {
    callback = function()
      if not api.nvim_buf_is_valid(buf) then
        return true
      end
      local mine = {}
      -- Without its windows when run by `:doautocmd`: all of this buffer's then.
      local wins = next(vim.v.event) and vim.tbl_keys(vim.v.event) or vim.fn.win_findbuf(buf)
      for _, id in ipairs(wins) do
        local w = tonumber(id)
        if w and api.nvim_win_is_valid(w) and api.nvim_win_get_buf(w) == buf then
          mine[#mine + 1] = w
        end
      end
      if #mine == 0 then
        return
      end
      local function settle()
        for _, w in ipairs(mine) do
          if api.nvim_win_is_valid(w) and api.nvim_win_get_buf(w) == buf then
            -- Scrolled or resized: not past the end; at it while the cursor is on the last line.
            align(w, api.nvim_win_get_cursor(w)[1] == api.nvim_buf_line_count(buf))
          end
        end
        update_follow(v)
      end
      -- Once the keys typed ahead are done: a scroll among them would undo the clamp.
      if vim.fn.getchar(1) ~= 0 then
        vim.schedule(settle)
      else
        settle()
      end
    end,
  })
  api.nvim_create_autocmd("BufLeave", {
    buf = buf,
    callback = function()
      expand(v, nil)
    end,
  })
  vim.keymap.set("n", "[[", function()
    M.jump(key, -vim.v.count1)
  end, { buf = buf, desc = "dev: previous prompt" })
  vim.keymap.set("n", "]]", function()
    M.jump(key, vim.v.count1)
  end, { buf = buf, desc = "dev: next prompt" })
  return v
end

function M.buf(key)
  return view(key).buf
end

--- What window `win` showed of `key` as the panel goes to another session: back to it, the
--- view is where it was, or at the end when it followed the end.
function M.leave(key, win)
  local v = views[key]
  if v and api.nvim_win_is_valid(win) and api.nvim_win_get_buf(win) == v.buf then
    v.left = { view = api.nvim_win_call(win, vim.fn.winsaveview), follow = v.following ~= false }
  end
end

--- Puts window `win`, now showing `key`, where `M.leave` left it, else at the end.
function M.enter(key, win)
  local v = view(key)
  local left = v.left
  v.left = nil
  if left and not left.follow then
    api.nvim_win_call(win, function()
      vim.fn.winrestview(left.view)
    end)
  else
    api.nvim_win_set_cursor(win, { api.nvim_buf_line_count(v.buf), 0 })
    align(win, true)
  end
  v.unseen = nil
  update_follow(v)
end

--- Drops the view of `key`, whose session was deleted.
function M.drop(key)
  local v = views[key]
  views[key], gone[key], answered[key], asked_about[key] = nil, nil, nil, nil
  if v then
    lost(v)
    if api.nvim_buf_is_valid(v.buf) then
      pcall(api.nvim_buf_delete, v.buf, { force = true })
    end
  end
end

--- Whether the conversation of `key` follows its end (`on`) and output landed below while it
--- did not (`unseen`); nil while no window shows it.
function M.follow(key)
  local v = views[key]
  if not v then
    return nil
  end
  if v.following == nil then
    update_follow(v)
  end
  return v.following, v.unseen
end

--- Looks again whether the conversation of `key` follows its end; for a window opened on it.
function M.update_follow(key)
  if views[key] then
    update_follow(views[key])
  end
end

--- The line of the prompt of turn `turn` of `key`, nil when the conversation does not hold it.
function M.prompt_row(key, turn)
  local v = views[key]
  local mark = v and v.turns[turn]
  return mark and mark_row(v, mark) + 1
end

--- The line of tool call `id` of `key`, nil when the conversation does not show it.
function M.tool_row(key, id)
  local v = views[key]
  local mark = v and v.tool_marks[id]
  return mark and mark_row(v, mark) + 1
end

--- Moves the cursor of the current window `count` prompts down (up when negative) and puts
--- that prompt at the top of the window.
function M.jump(key, count)
  local v = view(key)
  local rows = {}
  for i, mark in ipairs(v.prompts) do
    rows[i] = api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1] + 1
  end
  local line = api.nvim_win_get_cursor(0)[1]
  local target
  if count > 0 then
    for _, row in ipairs(rows) do
      if row > line then
        count = count - 1
        target = row
        if count == 0 then
          break
        end
      end
    end
  else
    for i = #rows, 1, -1 do
      if rows[i] < line then
        count = count + 1
        target = rows[i]
        if count == 0 then
          break
        end
      end
    end
  end
  if target then
    vim.cmd("normal! m'")
    api.nvim_win_set_cursor(0, { target, 0 })
    vim.cmd("normal! zt")
  end
end

-- Order of the pending prompts, across roots.
local pending_seq = 0

--- The sends of `key` waiting for the running turn to end, in send order:
--- `{ id, seq, client_id?, note?, mode }[]`.
function M.queue(key)
  return vim.tbl_filter(function(p)
    return p.id ~= nil
  end, view(key).pending)
end

local draw_pending

--- Forgets the pending prompts that match `client_id` or queue `id` (either may be nil).
local function take(v, client_id, id)
  local kept = vim.tbl_filter(function(p)
    return not ((client_id and p.client_id == client_id) or (id and p.id == id))
  end, v.pending)
  if #kept ~= #v.pending then
    v.pending = kept
    draw_pending(v)
  end
end

-- Empty rows the view keeps under the end of the conversation, above the input.
M.MARGIN = 2

--- The view that puts the end of the conversation of window `w` (its last line and the virtual
--- lines under it) MARGIN rows above the bottom edge: its top line, 1 when it all fits above
--- them, and the columns of that line left out above the window. A wrapped line too high to
--- show whole above the end is shown from the row that fits, down to the last line alone: what
--- is under it (the prompts that wait) stays in view while it grows.
local function bottom_view(w)
  local want = api.nvim_win_get_height(w) - M.MARGIN
  local lo, hi = 1, api.nvim_buf_line_count(api.nvim_win_get_buf(w))
  local function height(first, last)
    return api.nvim_win_text_height(w, { start_row = first - 1, end_row = last and last - 1 })
  end
  -- The first line from which the rest fits.
  while lo < hi do
    local mid = math.floor((lo + hi) / 2)
    if height(mid).all <= want then
      hi = mid
    else
      lo = mid + 1
    end
  end
  local width = api.nvim_win_get_width(w) - vim.fn.getwininfo(w)[1].textoff
  if not vim.wo[w].wrap or width <= 0 then
    return lo, 0
  end
  local rest = height(lo).all
  if rest > want then
    -- The last line alone is too high: its first rows go.
    local own = height(lo, lo)
    local text = own.all - own.fill
    return lo, math.max(0, math.min(rest - want, text - 1)) * width
  elseif lo > 1 and rest < want then
    local above = height(lo - 1, lo - 1)
    if above.fill == 0 and above.all > want - rest then
      return lo - 1, (above.all - (want - rest)) * width
    end
  end
  return lo, 0
end

--- Keeps the view of window `w` from going past the end of its conversation (its last line
--- MARGIN rows above the bottom edge); with `follow`, puts it at that end.
function align(w, follow)
  local top, skip = bottom_view(w)
  api.nvim_win_call(w, function()
    local view = vim.fn.winsaveview()
    local now, skipped = view.topline, view.skipcol or 0
    local past = now > top or (now == top and skipped > skip)
    if past or (follow and (now ~= top or skipped ~= skip)) then
      vim.fn.winrestview({ topline = top, topfill = 0, skipcol = skip })
    end
  end)
end
M.align = align

--- Whether the regions `a` and `b` hold the same lines. A region the LanguageTree has can hold
--- another region's: it sets a region's ranges on its one parser before parsing it, and a parse
--- that ran out of time goes on later without setting them again, after another region's parse
--- may have set its own. The tree then has those, and the LanguageTree takes its regions from
--- its trees at every edit.
local function same_rows(a, b)
  if #a ~= #b then
    return false
  end
  for i, range in ipairs(a) do
    if range[1] ~= b[i][1] or range[4] ~= b[i][4] then
      return false
    end
  end
  return true
end

--- Splits the conversation into markdown trees of about REGION_LINES lines that start at a
--- prompt (`v.regions` holds the marks of those prompts), so that a change re-parses the last
--- one only: the markdown parser reads its whole tree again on every change, and the injections
--- are looked for in every tree. Checks every region against the marks when `all`, else only
--- adds back the regions that lost their tree to an edit (the LanguageTree keeps only those
--- that have one) and those whose lines are not the marks' (see `same_rows`). Returns whether
--- a region changed. Uses private fields of the LanguageTree: without them, it is one tree.
local function regions(v, all)
  local parser = vim.treesitter.get_parser(v.buf, "markdown", { error = false })
  if not (parser and parser._trees and parser._valid_regions and parser._num_valid_regions) then
    return
  end
  local have = parser._regions or {}
  local buf = v.buf
  local starts = { 0 }
  for _, mark in ipairs(v.regions) do
    starts[#starts + 1] = math.max(mark_row(v, mark), starts[#starts])
  end
  local count_lines = api.nvim_buf_line_count(buf)
  -- The last region has no end, for the lines appended after it to be in it.
  local function range(from, to)
    local to_byte = to and api.nvim_buf_get_offset(buf, to) or OPEN
    return { from, 0, api.nvim_buf_get_offset(buf, from), to or OPEN, to and 0 or OPEN, to_byte }
  end
  -- A prompt is not markdown of the agent's: a code fence in it, read behind its mark, would
  -- open or close a block with the fences of the replies around it. Its lines are left out.
  local fenced = {}
  for _, f in ipairs(v.fenced) do
    fenced[#fenced + 1] = { mark_row(v, f.first), mark_row(v, f.last) + 1 }
  end
  v.tail = nil
  local want = {}
  for i, row in ipairs(starts) do
    local stop = starts[i + 1]
    local ranges, from = {}, row
    for _, f in ipairs(fenced) do
      if f[1] >= from and f[1] < (stop or OPEN) then
        if f[1] > from then
          ranges[#ranges + 1] = range(from, f[1])
        end
        from = f[2]
      end
    end
    if from < (stop or count_lines) then
      ranges[#ranges + 1] = range(from, stop)
    elseif not stop then
      -- Nothing after the prompt yet: a range starting where the buffer ends would not take
      -- what is appended there. Asked again at the next change.
      v.tail = true
    end
    -- No range at all would be the whole buffer.
    want[i] = #ranges > 0 and ranges or { range(row, row) }
  end
  local changed = false
  for i = 1, math.max(#want, vim.tbl_count(have)) do
    local same = have[i] and want[i] and same_rows(have[i], want[i])
    if same and (not all or vim.deep_equal(have[i], want[i])) then
      want[i] = have[i]
    else
      changed = true
      parser._valid_regions[i] = nil
      -- A tree of other lines than its region's is no start for parsing them.
      if not want[i] or (have[i] and not same) then
        parser._trees[i] = nil
      end
    end
  end
  if not changed then
    return false
  end
  parser._regions = want
  parser._num_regions = #want
  parser._num_valid_regions = vim.tbl_count(parser._valid_regions)
  parser._is_entirely_valid = false
  return true
end

--- Parses the regions of the conversation that have no tree yet, a few milliseconds per event
--- loop tick: an edit drops the regions without a tree, `regions` adds them back.
local function parse_regions(v)
  local parser = vim.treesitter.get_parser(v.buf, "markdown", { error = false })
  if not (parser and parser._trees and parser._regions) then
    return
  end
  -- The LanguageTree has one parser: a parse here while one the highlighter started waits for
  -- its next slice of time takes that one's progress away, and both go on for seconds.
  if next(parser._ranges_being_parsed or {}) then
    if not v.waiting then
      v.waiting = true
      vim.defer_fn(function()
        v.waiting = nil
        if api.nvim_buf_is_valid(v.buf) then
          parse_regions(v)
        end
      end, 20)
    end
    return
  end
  local start = vim.uv.hrtime()
  for i, region in pairs(parser._regions) do
    if not parser._trees[i] then
      parser:parse({ region[1][1], 0, region[#region][4], 0 })
      if vim.uv.hrtime() - start > 4e6 then
        vim.schedule(function()
          if api.nvim_buf_is_valid(v.buf) then
            parse_regions(v)
          end
        end)
        return
      end
    end
  end
end

--- Whether window `w` follows the end of its conversation of `last` lines: its cursor is on the
--- last line, or the user is not in it and its last line is on screen.
local function following(w, last, current)
  return api.nvim_win_get_cursor(w)[1] >= last or (w ~= current and vim.fn.line("w$", w) >= last)
end

--- Updates whether the windows of `v` follow its end (`v.following`, nil without a window) and
--- the bar when that changed; reaching the end again sees what came below.
function update_follow(v)
  local wins = vim.fn.win_findbuf(v.buf)
  local on
  if #wins > 0 then
    local last, current = api.nvim_buf_line_count(v.buf), api.nvim_get_current_win()
    on = vim.iter(wins):any(function(w)
      return following(w, last, current)
    end)
  end
  local unseen = v.unseen and on == false
  if on ~= v.following or unseen ~= v.unseen then
    v.following, v.unseen = on, unseen
    require("dev.input").refresh()
  end
end

check_regions = function(v)
  if regions(v) then
    parse_regions(v)
  end
end

--- Runs `fn` with the buffer modifiable. Windows that showed the end keep showing it: those with
--- the cursor on the last line, and those the user is not in whose last line was on screen.
--- When none does, notes that output landed below.
local function edit(v, fn)
  local buf = v.buf
  local last = api.nvim_buf_line_count(buf)
  local current = api.nvim_get_current_win()
  local wins = vim.fn.win_findbuf(buf)
  local follow = {}
  for _, w in ipairs(wins) do
    if following(w, last, current) then
      follow[#follow + 1] = w
    end
  end
  local away = #wins > 0 and #follow == 0 and not v.unseen
  local tail = away and api.nvim_buf_get_lines(buf, last - 1, last, false)[1]
  vim.bo[buf].modifiable = true
  local ok, err = pcall(fn)
  vim.bo[buf].modifiable = false
  if not ok then
    error(err, 0)
  end
  regions(v, v.split or v.tail)
  v.split = nil
  local lo, hi, new = refold(v)
  if lo then
    for _, w in ipairs(wins) do
      if vim.wo[w].foldmethod == "expr" then
        -- A fold can grow over lines that did not change, which 'foldexpr' is not asked about
        -- again. `_foldupdate` (private, used by treesitter folds) asks about these lines only;
        -- setting 'foldmethod' asks about all of them.
        if vim._foldupdate then
          vim._foldupdate(w, lo - 1, hi)
        else
          vim.wo[w].foldmethod = "expr"
        end
        -- A new fold is created open when the user opened the one before it.
        api.nvim_win_call(w, function()
          for _, lnum in ipairs(new) do
            pcall(vim.cmd, lnum .. "foldclose")
          end
        end)
      end
    end
  end
  local n = api.nvim_buf_line_count(buf)
  if v.pending_mark and api.nvim_buf_get_extmark_by_id(buf, pending_ns, v.pending_mark, {})[1] ~= n - 1 then
    draw_pending(v)
  end
  -- The end of the last line, for a wrapped paragraph to scroll as it grows.
  local col = #api.nvim_buf_get_lines(buf, n - 1, n, false)[1]
  for _, w in ipairs(follow) do
    api.nvim_win_set_cursor(w, { n, col })
    align(w, true)
  end
  if away and (n > last or api.nvim_buf_get_lines(buf, n - 1, n, false)[1] ~= tail) then
    v.unseen = true
    require("dev.input").refresh()
  end
end

--- Appends `lines` and returns the 0-based row of the first one.
local function append(v, lines)
  local row = v.empty and 0 or api.nvim_buf_line_count(v.buf)
  api.nvim_buf_set_lines(v.buf, v.empty and 0 or -1, -1, false, lines)
  v.empty = false
  return row
end

local function line_hl(v, row, group)
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, { line_hl_group = group })
end

local function range_hl(v, row, end_col, group)
  api.nvim_buf_clear_namespace(v.buf, hl_ns, row, row + 1)
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, {
    end_row = row,
    end_col = end_col,
    hl_group = group,
    end_right_gravity = true,
  })
end

--- Ends the streamed text block, dropping its trailing empty line.
local function close_stream(v)
  if not v.stream then
    return
  end
  v.stream = nil
  local n = api.nvim_buf_line_count(v.buf)
  if n > 1 and api.nvim_buf_get_lines(v.buf, n - 1, n, false)[1] == "" then
    api.nvim_buf_set_lines(v.buf, n - 1, n, false, {})
  end
end

local function stream(v, kind, text)
  local first
  if v.stream == kind then
    local row = api.nvim_buf_line_count(v.buf) - 1
    local len = #api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
    api.nvim_buf_set_text(v.buf, row, len, row, len, vim.split(text, "\n", { plain = true }))
    first = row + 1
  else
    -- The empty lines around a block of text are the view's, not the agent's.
    local parts = vim.split(text:gsub("^\n+", ""), "\n", { plain = true })
    -- An empty line between the agent's text and a work block, either way round.
    local gap = kind == "thought" and v.stream == "message" or kind ~= "thought" and (v.block ~= nil or v.work_above)
    v.work_above = nil
    close_stream(v)
    if kind ~= "thought" then
      block_end(v)
    end
    if gap then
      append(v, { "" })
    end
    first = append(v, parts)
    if kind == "thought" then
      block_add(v, first, THOUGHT)
    end
  end
  v.stream = kind
  if kind == "thought" then
    for row = first, api.nvim_buf_line_count(v.buf) - 1 do
      line_hl(v, row, "DevThought")
    end
  end
end

--- Line of tool call `t`, the byte length of its icon and the icon's highlight group. The
--- description is cut at TOOL_WIDTH unless `full`; `t.long` tells whether there is more.
local function tool_text(root, t, full, room)
  -- A subagent run in the background has its call completed at once.
  local status = t.live and "in_progress" or t.status
  local icon = tool_icons[status] or "●"
  local what
  local loc = t.locations and t.locations[1]
  if t.label then
    what = t.label
  elseif t.name then
    what = t.title and t.title ~= "" and ("%s · %s"):format(t.name, t.title) or t.name
  elseif loc then
    what = rel(root, loc.path)
    if val(loc.line) then
      what = what .. ":" .. loc.line
    end
    if #t.locations > 1 then
      what = ("%s +%d"):format(what, #t.locations - 1)
    end
  else
    what = t.title or ""
  end
  what = oneline(what)
  local head = ("%s %s  "):format(icon, t.agent and "agent" or t.tool_kind or "tool")
  local tail = (status and status ~= "completed") and 2 + #status or 0
  local width = math.max(10, math.min(TOOL_WIDTH, (room or math.huge) - vim.fn.strdisplaywidth(head) - tail))
  t.long = vim.fn.strdisplaywidth(what) > width
  if t.long and not full then
    what = vim.fn.strcharpart(what, 0, width - 1) .. "…"
  end
  local line = head .. what
  if t.settings then
    line = ("%s (%s)"):format(line, t.settings)
  end
  if t.calls then
    line = ("%s · %d tool call%s"):format(line, t.calls, t.calls == 1 and "" or "s")
  end
  if status and status ~= "completed" then
    line = line .. "  " .. status
  end
  return line, #icon, tool_hl[status] or "DevRunning"
end

--- The columns of text of the narrowest window showing the conversation of `v`; nil without one.
local function text_width(v)
  local width
  for _, w in ipairs(vim.fn.win_findbuf(v.buf)) do
    local info = vim.fn.getwininfo(w)[1]
    local cols = info and info.width - info.textoff
    width = cols and math.min(width or cols, cols) or width
  end
  return width
end

local function put_tool(v, t)
  local line, icon_len, group = tool_text(v.root, t, v.expanded == t, text_width(v))
  local row
  if t.mark then
    row = api.nvim_buf_get_extmark_by_id(v.buf, ns, t.mark, {})[1]
    local old = api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
    api.nvim_buf_set_text(v.buf, row, 0, row, #old, { line })
  else
    local gap = v.stream == "message"
    close_stream(v)
    if gap then
      append(v, { "" })
    end
    row = append(v, { line })
    t.mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
    v.marks[t.mark] = t
    v.tool_marks[t.id] = t.mark
    block_add(v, row, t)
  end
  range_hl(v, row, icon_len, group)
end

--- Shows the description of tool call `t` in full and cuts the one shown in full before; nil
--- cuts them all.
function expand(v, t)
  if t and not t.long then
    t = nil
  end
  local old = v.expanded
  if old == t then
    return
  end
  v.expanded = t
  vim.bo[v.buf].modifiable = true
  if old then
    put_tool(v, old)
  end
  if t then
    put_tool(v, t)
  end
  vim.bo[v.buf].modifiable = false
end

local function tool_call(v, u)
  local t = v.tools[u.id]
  if not t then
    t = { id = u.id }
    v.tools[u.id] = t
  end
  for _, k in ipairs({ "title", "tool_kind", "status", "locations", "tool_name", "name" }) do
    if val(u[k]) ~= nil then
      t[k] = u[k]
    end
  end
  t.agent = t.agent or AGENT_TOOLS[t.tool_name]
  t.live = v.live[t.id]
  if t.block then
    t.block.fold = nil
  end
  put_tool(v, t)
end

--- The tool call `id` of the conversation, if it has a line.
local function tool_of(v, id)
  local mark = v.tool_marks[id]
  return v.tools[id] or mark and v.marks[mark]
end

--- Marks the unfinished tool calls of the turn that ended as stopped; its subagents end with it.
local function stop_tools(v)
  v.live = {}
  for _, t in pairs(v.tools) do
    local live = t.live
    t.live = nil
    if t.mark and (live or not done(t)) then
      if not done(t) then
        t.status = "stopped"
      end
      if t.block then
        t.block.fold = nil
      end
      put_tool(v, t)
    end
  end
end

--- Appends a permission line for request `id`; the work block above ends there.
local function permission_line(v, id, text)
  close_stream(v)
  -- Text after it is set apart as it is after a work block.
  v.work_above = v.work_above or v.block ~= nil
  block_end(v)
  local row = append(v, { text })
  v.perms[id] = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
  return row
end

local function answer_hl(v, row, text)
  range_hl(v, row, #text:match("^%S+"), text:match("^✓") and "DevDone" or "DevFailed")
end

--- Puts back the answered permissions about tool call `id` under its line, in a replay.
local function replay_answers(v, id)
  for _, a in ipairs(answered[v.key] and answered[v.key][id] or {}) do
    if not v.perms[a.id] then
      answer_hl(v, permission_line(v, a.id, a.text), a.text)
    end
  end
end

--- Counts tool call `id` of the subagent run by tool call `parent` on the line of that one.
local function subagent_call(v, parent, id)
  local t = v.tools[parent]
  if not t then
    t = { id = parent }
    v.tools[parent] = t
  end
  t.agent = true
  t.seen = t.seen or {}
  if t.seen[id] then
    return
  end
  t.seen[id] = true
  t.calls = (t.calls or 0) + 1
  if t.mark then
    put_tool(v, t)
  end
end

--- The line of compaction `c` and its highlight group.
local function compaction_text(c)
  local status = c.status
  if status == "completed" then
    local before, after = tonumber(val(c.before)), tonumber(val(c.after))
    local sizes = before and after and (" · %s → %s"):format(M.compact(before), M.compact(after)) or ""
    return "◆ context compacted" .. sizes, "DevCompaction"
  elseif status == "failed" then
    local err = val(c.error)
    return "✗ compaction failed" .. (err and ": " .. oneline(err) or ""), "DevFailed"
  elseif status == "cancelled" then
    return "■ compaction cancelled", "DevFooter"
  end
  return "◇ compacting…", "DevCompaction"
end

--- The compaction `id`, its line written at the end when new. Its summary is not shown: the
--- line says what happened, the conversation above it is what the user reads.
local function compaction(v, id)
  local c = v.compactions[id]
  if c then
    return c
  end
  c = { id = id, status = "started" }
  v.compactions[id] = c
  local gap = v.stream == "message"
  close_stream(v)
  block_end(v)
  if gap then
    append(v, { "" })
  end
  local line, group = compaction_text(c)
  local row = append(v, { line })
  c.mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
  range_hl(v, row, #line, group)
  return c
end

local function compaction_update(v, u)
  local c = compaction(v, u.id)
  for _, k in ipairs({ "status", "before", "after", "error" }) do
    if val(u[k]) ~= nil then
      c[k] = u[k]
    end
  end
  local row = mark_row(v, c.mark)
  local line, group = compaction_text(c)
  local old = api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
  if old ~= line then
    api.nvim_buf_set_text(v.buf, row, 0, row, #old, { line })
  end
  range_hl(v, row, #line, group)
end

local function plan(v, entries)
  local lines, hls = {}, {}
  for i, e in ipairs(entries) do
    local status = e.status
    local icon = status == "completed" and "✓" or status == "in_progress" and "●" or "○"
    lines[i] = ("  %s %s"):format(icon, oneline(e.content or ""))
    hls[i] = { 2 + #icon, tool_hl[status] or "DevPending" }
  end
  local row
  if v.plan then
    row = api.nvim_buf_get_extmark_by_id(v.buf, ns, v.plan.mark, {})[1]
    api.nvim_buf_clear_namespace(v.buf, hl_ns, row, row + v.plan.count)
    api.nvim_buf_set_lines(v.buf, row, row + v.plan.count, false, lines)
    if #lines ~= v.plan.count then
      -- The lines below moved.
      for _, b in ipairs(v.blocks) do
        b.fold = nil
      end
      for _, a in ipairs(v.attachments) do
        a.fold = nil
      end
    end
    v.plan.count = #lines
  elseif #lines > 0 then
    local gap = v.stream == "message"
    close_stream(v)
    block_end(v)
    if gap then
      append(v, { "" })
    end
    v.work_above = nil
    row = append(v, lines)
    -- Left gravity so that replacing the plan's own lines does not push the mark past them.
    v.plan = {
      mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, { right_gravity = false }),
      count = #lines,
    }
  else
    return
  end
  for i, h in ipairs(hls) do
    range_hl(v, row + i - 1, h[1], h[2])
  end
end

--- Lines of a prompt block: `❯ ` before the first line of `text`, two spaces before the others.
local function prompt_lines(text, mark)
  local lines = {}
  for i, l in ipairs(vim.split(text, "\n", { plain = true })) do
    -- An empty line stays empty: two trailing spaces are a markdown hard break.
    lines[i] = i == 1 and (mark or "❯ ") .. l or l == "" and "" or "  " .. l
  end
  return lines
end

--- Who sent the message a turn or a queued prompt runs: `oak`, `oak in safetensors`; nil for
--- the user's own.
local function sender(u)
  local from = val(u.from)
  if not from then
    return nil
  end
  local workspace = val(u.from_workspace)
  return workspace and ("%s in %s"):format(from, workspace) or from
end

--- Text of the prompt of a send with `note` and `mode`.
local function prompt_text(note, mode)
  note = note and vim.trim(note) or ""
  if mode == "raw" then
    return note
  end
  return note == "" and "sketch" or "sketch " .. note
end

--- `line` cut into rows of at most `width` columns, at spaces where it has some; the rows after
--- the first are indented like the text of a prompt. Virtual lines are not wrapped by the window.
local function wrapped(line, width)
  if not width or vim.fn.strdisplaywidth(line) <= width then
    return { line }
  end
  local rows, row, used = {}, {}, 0
  local function flush()
    rows[#rows + 1] = table.concat(row)
    row, used = { "  " }, 2
  end
  for word, space in line:gmatch("(%S*)(%s*)") do
    local w = vim.fn.strdisplaywidth(word)
    if used + w > width and used > 2 then
      flush()
    end
    while used + w > width do
      local n = vim.fn.strcharlen(word)
      local take = n
      while take > 1 and used + vim.fn.strdisplaywidth(vim.fn.strcharpart(word, 0, take)) > width do
        take = take - 1
      end
      row[#row + 1] = vim.fn.strcharpart(word, 0, take)
      word = vim.fn.strcharpart(word, take)
      w = vim.fn.strdisplaywidth(word)
      flush()
    end
    row[#row + 1] = word .. space
    used = used + w + vim.fn.strdisplaywidth(space)
  end
  if used > 2 or #rows == 0 then
    rows[#rows + 1] = table.concat(row)
  end
  return rows
end

--- Shows the pending prompts as virtual lines under the last line, in send order.
function draw_pending(v)
  if #v.pending == 0 then
    if v.pending_mark then
      api.nvim_buf_del_extmark(v.buf, pending_ns, v.pending_mark)
      v.pending_mark = nil
    end
  else
    local virt = {}
    for _, p in ipairs(v.pending) do
      virt[#virt + 1] = { { "", "DevPendingPrompt" } }
      local from = p.from
      local lines, width = {}, text_width(v)
      for _, l in
        ipairs(
          from and prompt_lines("message from " .. from .. "\n" .. prompt_text(p.note, p.mode), "◆ ")
            or prompt_lines(prompt_text(p.note, p.mode))
        )
      do
        vim.list_extend(lines, wrapped(l, width))
      end
      for i = 1, math.min(#lines, PENDING_LINES) do
        virt[#virt + 1] = { { lines[i], "DevPendingPrompt" } }
      end
      if #lines > PENDING_LINES then
        virt[#virt + 1] = { { ("  … %d more lines"):format(#lines - PENDING_LINES), "DevPendingPrompt" } }
      end
    end
    if #M.queue(v.key) > 0 then
      virt[#virt + 1] = { { "  ctrl-enter to send now", "DevFooter" } }
    end
    local row = api.nvim_buf_line_count(v.buf) - 1
    v.pending_mark = api.nvim_buf_set_extmark(v.buf, pending_ns, row, 0, { id = v.pending_mark, virt_lines = virt })
  end
  local queued = #M.queue(v.key)
  if queued ~= v.queued then
    v.queued = queued
    require("dev.input").set_queue(v.key, queued)
  end
end

-- The pending prompts are wrapped by hand: again when a window changes width.
api.nvim_create_autocmd("WinResized", {
  group = api.nvim_create_augroup("dev.activity.pending", {}),
  callback = function()
    for _, v in pairs(views) do
      if #v.pending > 0 and api.nvim_buf_is_valid(v.buf) then
        draw_pending(v)
      end
    end
  end,
})

local function prompt(v, u)
  local text = prompt_text(val(u.note), u.mode)
  -- A message of another session: the band says who sent it, not the user's mark.
  local from = sender(u)
  local mark = from and "◆ " or "❯ "
  if from then
    text = ("message from %s\n%s"):format(from, text)
  end
  local lines = prompt_lines(text, mark)
  close_stream(v)
  block_end(v)
  v.work_above = nil
  if not v.empty then
    append(v, { "" })
  end
  local row = append(v, lines)
  v.prompts[#v.prompts + 1] = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {})
  local turn = tonumber(val(u.turn))
  if turn then
    v.turns[turn] = v.prompts[#v.prompts]
  end
  if text:find("\n%s*```") or text:find("^%s*```") or text:find("\n%s*~~~") or text:find("^%s*~~~") then
    local last = api.nvim_buf_set_extmark(v.buf, ns, row + #lines - 1, 0, {})
    v.fenced[#v.fenced + 1] = { first = v.prompts[#v.prompts], last = last }
    v.split = true
  end
  local start = v.regions[1] and mark_row(v, v.regions[#v.regions]) or 0
  if row - start >= REGION_LINES then
    v.regions[#v.regions + 1] = v.prompts[#v.prompts]
    v.split = true
  end
  for r = row, row + #lines - 1 do
    line_hl(v, r, "DevPrompt")
  end
  for _, b in ipairs(require("dev.attach").blocks(vim.split(text, "\n", { plain = true }))) do
    v.attachments[#v.attachments + 1] = {
      mark = api.nvim_buf_set_extmark(v.buf, ns, row + b[1] - 1, 0, {}),
      last = api.nvim_buf_set_extmark(v.buf, ns, row + b[2] - 1, 0, {}),
      label = b[3],
      prefix = b[1] == 1 and mark or "  ",
    }
  end
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, { end_col = #vim.trim(mark), hl_group = "DevPromptMark" })
  local stat = val(u.diff_stat)
  if stat then
    stat = type(stat) == "string" and stat or vim.json.encode(stat)
    local summary = vim.split(vim.trim(stat), "\n", { plain = true })
    line_hl(v, append(v, { "  " .. vim.trim(summary[#summary]) }), "DevPromptStat")
  end
  append(v, { "" })
end

local function footer(v, text, group)
  close_stream(v)
  block_end(v)
  line_hl(v, append(v, { text }), group)
end

--- How a message went: `queued`, `started`, `held: hop cap`, `drafted`.
local function delivery_text(u)
  local d = val(u.delivery) or ""
  local reason = val(u.reason)
  if d == "held" and reason then
    return ("held: %s"):format((reason:gsub("_", " ")))
  end
  return d
end

local HELD_HINT = "· <CR> to release or drop it"

--- A message sent to (`message_sent`) or received from (`message_received`) another session:
--- one line saying who and how it went, its text under it, folded when long. One that runs
--- here has no text under it: the prompt of its turn shows it.
local function message(v, u)
  local sent = u.kind == "message_sent"
  local who = val(sent and u.to or u.from) or "?"
  local workspace = val(sent and u.to_workspace or u.from_workspace)
  if workspace then
    who = ("%s in %s"):format(who, workspace)
  end
  local delivery = delivery_text(u)
  local head = sent and ("◆ sent to %s"):format(who) or ("◆ message from %s"):format(who)
  if delivery ~= "" then
    head = ("%s · %s"):format(head, delivery)
  end
  local text = vim.split(vim.trim(val(u.text) or ""), "\n", { plain = true })
  close_stream(v)
  block_end(v)
  local row = append(v, { head })
  api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, { end_col = #head, hl_group = "DevMessage" })
  -- Prose under it, wrapped by the window; none for one that runs here: its turn's prompt
  -- shows it.
  if not sent and (delivery == "started" or delivery == "queued" or delivery == "steered") then
    text = {}
  end
  local lines = vim.tbl_map(function(l)
    return l == "" and "" or "  " .. l
  end, text)
  local first = #lines > 0 and append(v, lines) or row
  local keep = require("dev.attach").MAX_LINES
  if #lines > keep + 1 then
    v.attachments[#v.attachments + 1] = {
      mark = api.nvim_buf_set_extmark(v.buf, ns, first + keep, 0, {}),
      last = api.nvim_buf_set_extmark(v.buf, ns, first + #lines - 1, 0, {}),
      label = ("  … %d more lines"):format(#lines - keep),
      prefix = "",
      plain = true,
    }
  end
  local id = val(u.message)
  if not sent and id then
    local m = { mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {}), delivery = delivery }
    v.messages[id] = m
    if delivery:match("^held") then
      m.hint = api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, {
        virt_text = { { HELD_HINT, "DevMessageHint" } },
        virt_text_pos = "eol",
      })
    end
  end
end

--- The message `id` received here went on as `word` (`released`, `dropped`, `in the input`):
--- its line says so instead of how it was kept.
local function message_done(v, id, word)
  local m = v.messages[id]
  if not m then
    return
  end
  local row = mark_row(v, m.mark)
  local line = api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
  local from, to = line:find(" · " .. m.delivery, 1, true)
  if from then
    api.nvim_buf_set_text(v.buf, row, from - 1, row, to, { " · " .. word })
  end
  if m.hint then
    api.nvim_buf_del_extmark(v.buf, hl_ns, m.hint)
    m.hint = nil
  end
  m.delivery = word
end

--- The id of the held message on line `row` (0-based) of `key`'s conversation, if any.
function M.held_at(key, row)
  local v = views[key]
  for id, m in pairs(v and v.messages or {}) do
    if m.delivery:match("^held") and mark_row(v, m.mark) == row then
      return id
    end
  end
end

--- A note of the daemon's rules (`allowed by rule: …`): one dim line; consecutive ones of the
--- same rule are one line with a count.
local function rule_note(v, u)
  local rule = val(u.rule)
  local text = "· " .. oneline(val(u.description) and ("allowed by rule: " .. u.description) or u.text or "")
  local last = api.nvim_buf_line_count(v.buf) - 1
  local run = v.rule_run
  if run and run.rule == rule and not v.empty and mark_row(v, run.mark) == last and not v.block then
    run.count = run.count + 1
    local old = api.nvim_buf_get_lines(v.buf, last, last + 1, false)[1]
    api.nvim_buf_set_text(v.buf, last, 0, last, #old, { ("%s ×%d"):format(run.text, run.count) })
    return
  end
  close_stream(v)
  block_end(v)
  local row = append(v, { text })
  line_hl(v, row, "DevFooter")
  v.rule_run = { rule = rule, text = text, count = 1, mark = api.nvim_buf_set_extmark(v.buf, ns, row, 0, {}) }
end

local function show(v, u, live)
  local kind = u.kind
  if kind == "turn_started" then
    v.tools, v.plan = {}, nil
    take(v, val(u.client_id), val(u.queue_id))
    -- The prompts that waited behind it went with it, in its note.
    for _, m in ipairs(val(u.merged) or {}) do
      take(v, val(m.client_id), val(m.queue_id))
    end
    prompt(v, u)
  elseif kind == "steered" then
    take(v, val(u.client_id))
    prompt(v, { mode = "raw", note = u.note, from = u.from, from_workspace = u.from_workspace })
  elseif kind == "queued" then
    local client_id = val(u.client_id)
    local p
    for i, q in ipairs(v.pending) do
      if client_id and q.client_id == client_id then
        p = table.remove(v.pending, i)
        break
      end
    end
    if not p then
      pending_seq = pending_seq + 1
      p = { seq = pending_seq, client_id = client_id }
    end
    p.id, p.note, p.mode, p.from = u.id, val(u.note), u.mode, sender(u)
    -- In the order of the queue, before the sends not answered yet.
    local at = #v.pending + 1
    while at > 1 and v.pending[at - 1].id == nil do
      at = at - 1
    end
    table.insert(v.pending, at, p)
    draw_pending(v)
  elseif kind == "unqueued" then
    take(v, val(u.client_id), u.id)
  elseif kind == "compaction" then
    compaction_update(v, u)
  elseif val(u.parent) then
    -- The work of a subagent shows as a count on its own tool call line.
    if kind == "tool_call" or kind == "tool_call_update" then
      subagent_call(v, u.parent, u.id)
    end
  elseif kind == "message" or kind == "thought" then
    stream(v, kind, u.text or "")
  elseif kind == "tool_call" or kind == "tool_call_update" then
    tool_call(v, u)
    if not live then
      replay_answers(v, u.id)
    end
  elseif kind == "plan" then
    plan(v, val(u.entries) or {})
  elseif kind == "turn_ended" then
    stop_tools(v)
    local reason = val(u.stop_reason)
    if reason == "end_turn" then
      close_stream(v)
      block_end(v)
    else
      footer(v, "■ turn stopped: " .. tostring(reason or "ended"), "DevFooter")
    end
  elseif kind == "error" then
    footer(v, "✗ error: " .. oneline(u.message or ""), "DevError")
  elseif kind == "note" and val(u.rule) and (u.text or ""):match("^allowed by rule") then
    rule_note(v, u)
  elseif kind == "note" then
    footer(v, "· " .. oneline(u.text or ""), "DevFooter")
  elseif kind == "message_sent" or kind == "message_received" then
    message(v, u)
  elseif kind == "message_released" then
    message_done(v, val(u.message), "released")
  elseif kind == "message_dropped" then
    message_done(v, val(u.message), "dropped")
  elseif kind == "draft_taken" then
    message_done(v, val(u.message), "in the input")
  end
  -- A session the user does not look at stays in the background.
  if live and kind == "turn_started" and require("dev.sessions").is_current(v.key) then
    require("dev.panel").open(v.root)
  end
end

--- Writes the streamed text waiting for its frame.
local function flush(v)
  local chunks = v.chunks
  if not chunks or not api.nvim_buf_is_loaded(v.buf) then
    return
  end
  v.chunks = nil
  edit(v, function()
    for _, c in ipairs(chunks) do
      stream(v, c[1], c[2])
    end
  end)
end

--- Renders one `dev/update` payload; `live` is false while replaying retained events. Live
--- text chunks are written together once per FRAME, and before anything else.
function M.apply(key, u, live)
  local kind = u.kind
  if kind == "compaction_summary" then
    return
  end
  local v = view(key)
  if kind == "message" or kind == "thought" then
    if val(u.parent) then
      return
    end
    if live then
      local chunks = v.chunks
      if not chunks then
        chunks = {}
        v.chunks = chunks
        v.timer = v.timer or assert(vim.uv.new_timer())
        v.timer:start(
          M.FRAME,
          0,
          vim.schedule_wrap(function()
            flush(v)
          end)
        )
      end
      local last = chunks[#chunks]
      if last and last[1] == kind and last[3] == u.id then
        last[2] = last[2] .. (u.text or "")
      else
        chunks[#chunks + 1] = { kind, u.text or "", u.id }
      end
      return
    end
  end
  flush(v)
  edit(v, function()
    show(v, u, live)
  end)
end

-- Kinds of events that only come inside a turn: a replay starting with one was cut by the
-- daemon's cap on the events it keeps.
local MID_TURN = {
  message = true,
  thought = true,
  tool_call = true,
  tool_call_update = true,
  plan = true,
  steered = true,
  turn_ended = true,
  compaction_summary = true,
}

--- Clears the view of `key` and replays `events` (update payloads or full notification params).
function M.rebuild(key, events)
  local v = view(key)
  -- Sends the daemon has not answered yet stay pending, unless the events took them.
  local unanswered = vim.tbl_filter(function(p)
    return p.id == nil
  end, v.pending)
  -- The events hold them.
  v.chunks = nil
  -- Emptying the buffer puts its windows at the top: each goes back to the end it followed, or
  -- to where it looked.
  local last, current = api.nvim_buf_line_count(v.buf), api.nvim_get_current_win()
  local looked = {}
  for _, w in ipairs(vim.fn.win_findbuf(v.buf)) do
    looked[w] = not following(w, last, current) and api.nvim_win_call(w, vim.fn.winsaveview)
  end
  -- Trees edited by every line of the replay take seconds to parse again: drop them.
  local parser = vim.treesitter.get_parser(v.buf, "markdown", { error = false })
  if parser then
    parser:invalidate(true)
  end
  edit(v, function()
    api.nvim_buf_clear_namespace(v.buf, ns, 0, -1)
    api.nvim_buf_clear_namespace(v.buf, hl_ns, 0, -1)
    api.nvim_buf_set_lines(v.buf, 0, -1, false, {})
    reset(v)
    v.pending = unanswered
    local first = events[1] and (events[1].update or events[1])
    if first and (val(first.parent) or MID_TURN[first.kind]) then
      footer(v, "· earlier conversation not replayed: the daemon keeps its latest events only", "DevFooter")
    end
    for _, ev in ipairs(events) do
      show(v, ev.update or ev, false)
    end
    draw_pending(v)
  end)
  for w, saved in pairs(looked) do
    if saved then
      api.nvim_win_call(w, function()
        vim.fn.winrestview(saved)
      end)
    else
      api.nvim_win_set_cursor(w, { api.nvim_buf_line_count(v.buf), 0 })
      align(w, true)
    end
  end
  update_follow(v)
  parse_regions(v)
end

--- Shows the prompt of a send of `key` as pending until the daemon reports it taken (by
--- `client_id`); returns its place in the send order.
function M.pend(key, client_id, note, mode)
  local v = view(key)
  pending_seq = pending_seq + 1
  v.pending[#v.pending + 1] = { seq = pending_seq, client_id = client_id, note = note, mode = mode }
  edit(v, function()
    draw_pending(v)
  end)
  return pending_seq
end

--- Drops the pending prompt of the send `client_id` of `key`, which failed.
function M.unpend(key, client_id)
  local v = view(key)
  edit(v, function()
    take(v, client_id)
  end)
end

--- Forgets the pending prompts of `key`, which the daemon dropped with the session.
function M.clear_queue(key)
  local v = view(key)
  v.pending = {}
  draw_pending(v)
end

--- Shows `label` (`brave-otter · its task`, or nil for the tool call's title) and `settings`
--- (its model and effort where they differ from its session's, or nil) on the line of the tool
--- call `id` that runs a subagent of `key`.
function M.subagent(key, id, label, settings)
  local v = view(key)
  local t = tool_of(v, id)
  if not t then
    t = { id = id, agent = true }
    v.tools[id] = t
  end
  if t.settings == settings and t.label == label then
    return
  end
  t.settings, t.label = settings, label
  if t.mark then
    flush(v)
    edit(v, function()
      put_tool(v, t)
    end)
  end
end

--- The number of tool calls the running (else the last) turn of `key` made, those of its
--- subagents aside; with `id`, of those the subagent run by tool call `id` made.
function M.tool_calls(key, id)
  local v = views[key]
  if not v then
    return 0
  end
  if id then
    local t = tool_of(v, id)
    return t and t.calls or 0
  end
  local n = 0
  for _, t in pairs(v.tools) do
    n = n + (t.mark and 1 or 0)
  end
  return n
end

--- Shows the tool calls of `key` that run the live subagents `ids` (a set) as running, and
--- the others as their status says.
function M.live(key, ids)
  local v = views[key]
  if not v then
    return
  end
  local changed = {}
  for id in pairs(v.live) do
    if not ids[id] then
      changed[id] = false
    end
  end
  for id in pairs(ids) do
    if not v.live[id] then
      changed[id] = true
    end
  end
  if next(changed) == nil then
    return
  end
  flush(v)
  edit(v, function()
    for id, on in pairs(changed) do
      v.live[id] = on or nil
      local t = tool_of(v, id)
      if t then
        t.live = v.live[id]
        if t.block then
          t.block.fold = nil
        end
        if t.mark then
          put_tool(v, t)
        end
      end
    end
  end)
end

--- Shows permission request `p` unless the view already does; returns whether it did not.
function M.permission(key, p)
  local v = view(key)
  asked_about[key] = asked_about[key] or {}
  asked_about[key][p.id] = val(p.tool_call_id)
  if v.perms[p.id] then
    return false
  end
  flush(v)
  edit(v, function()
    range_hl(
      v,
      permission_line(v, p.id, (p.form and "? question: " or "? permission: ") .. require("dev.permission").subject(p)),
      1,
      "DevPermission"
    )
  end)
  return true
end

--- Shows at the end of the line of permission `id` that `keys` ask it, or nothing when nil.
function M.permission_hint(key, id, keys)
  local v = view(key)
  local mark = v.perms[id]
  if not mark then
    return
  end
  local row = api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1]
  range_hl(v, row, 1, "DevPermission")
  if keys then
    api.nvim_buf_set_extmark(v.buf, hl_ns, row, 0, {
      virt_text = { { ("· %s to answer"):format(keys), "DevPermissionHint" } },
      virt_text_pos = "eol",
    })
  end
end

--- Marks permission `id` as answered with `option`, which a rebuild shows again under the line
--- of the tool call it was about.
function M.permission_done(key, id, option)
  local v = view(key)
  local text = (option.answer and "%s question: %s" or "%s permission: %s"):format(
    option.kind and option.kind:match("^reject") and "✗" or "✓",
    oneline(option.name)
  )
  local tool = asked_about[key] and asked_about[key][id]
  if tool then
    answered[key] = answered[key] or {}
    answered[key][tool] = answered[key][tool] or {}
    table.insert(answered[key][tool], { id = id, text = text })
  end
  local mark = v.perms[id]
  if not mark then
    return
  end
  local row = api.nvim_buf_get_extmark_by_id(v.buf, ns, mark, {})[1]
  edit(v, function()
    local old = api.nvim_buf_get_lines(v.buf, row, row + 1, false)[1]
    api.nvim_buf_set_text(v.buf, row, 0, row, #old, { text })
    answer_hl(v, row, text)
  end)
end

--- Clears the view of `key` for a new conversation, which `text` announces.
function M.clear(key, text)
  answered[key], asked_about[key] = nil, nil
  M.rebuild(key, { { kind = "note", text = text } })
end

return M
