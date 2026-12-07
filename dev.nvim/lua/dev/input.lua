local api = vim.api

local M = {}

M.MIN_HEIGHT = 3
M.MAX_HEIGHT = 10

--- Called with `(root, text)` when the input of `root` is sent; set by `dev`.
---@type fun(root: string, text: string)
M.on_send = function() end

--- Display name of the agent `root` sends to; set by `dev`.
---@type fun(root: string): string
M.agent_name = function()
  return "agent"
end

---@type table<string, integer>
local bufs = {}

local ns = api.nvim_create_namespace("dev.input")

function M.highlights()
  local links = {
    DevInputHint = "Comment",
    DevInputPrompt = "DevPrompt",
  }
  for group, link in pairs(links) do
    api.nvim_set_hl(0, group, { link = link, default = true })
  end
end

--- Sets the text height of input window `win` to its content, within MIN_HEIGHT..MAX_HEIGHT.
function M.resize(win)
  if not api.nvim_win_is_valid(win) then
    return
  end
  local lines = api.nvim_win_text_height(win, {}).all
  -- The API's height includes the winbar, `winheight()` does not.
  local bar = api.nvim_win_get_height(win) - vim.fn.winheight(win)
  -- Lines freed by shrinking go to the conversation window: hand them to the editor windows.
  local conv = require("dev.panel").conv_of(win)
  local conv_height = conv and api.nvim_win_is_valid(conv) and api.nvim_win_get_height(conv)
  api.nvim_win_set_height(win, bar + math.min(M.MAX_HEIGHT, math.max(M.MIN_HEIGHT, lines)))
  if conv_height then
    api.nvim_win_set_height(conv, conv_height)
  end
  if lines <= M.MAX_HEIGHT then
    api.nvim_win_call(win, function()
      vim.fn.winrestview({ topline = 1 })
    end)
  end
end

local function resize_all(buf)
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    M.resize(w)
  end
end

--- Shows who the input goes to and the keys while the input of `root` is empty.
function M.hint(root)
  local buf = bufs[root]
  if not (buf and api.nvim_buf_is_valid(buf)) then
    return
  end
  api.nvim_buf_clear_namespace(buf, ns, 0, -1)
  if api.nvim_buf_line_count(buf) == 1 and api.nvim_buf_get_lines(buf, 0, 1, false)[1] == "" then
    api.nvim_buf_set_extmark(buf, ns, 0, 0, {
      virt_text = { { ("ask %s · ⏎ send · q close"):format(M.agent_name(root)), "DevInputHint" } },
      virt_text_pos = "overlay",
    })
  end
end

local function submit(root)
  local buf = bufs[root]
  local text = vim.trim(table.concat(api.nvim_buf_get_lines(buf, 0, -1, false), "\n"))
  if text == "" then
    vim.notify("dev: nothing to send", vim.log.levels.WARN)
    return
  end
  api.nvim_buf_set_lines(buf, 0, -1, false, {})
  vim.bo[buf].modified = false
  vim.cmd.stopinsert()
  resize_all(buf)
  M.hint(root)
  M.on_send(root, text)
end

--- The input buffer of `root`, created on first use and kept (with its draft) afterwards.
function M.buf(root)
  local buf = bufs[root]
  if buf and api.nvim_buf_is_valid(buf) then
    return buf
  end
  buf = api.nvim_create_buf(false, true)
  bufs[root] = buf
  api.nvim_buf_set_name(buf, "dev://input" .. root)
  vim.bo[buf].buftype = "acwrite"
  vim.bo[buf].bufhidden = "hide"
  vim.bo[buf].swapfile = false
  vim.bo[buf].filetype = "markdown"
  vim.b[buf].dev_root = root
  -- blink.cmp's opt-out: the prompt is prose, word and snippet popups are noise there.
  vim.b[buf].completion = false
  local function send()
    submit(root)
  end
  api.nvim_create_autocmd("BufWriteCmd", { buf = buf, callback = send })
  api.nvim_create_autocmd({ "TextChanged", "TextChangedI" }, {
    buf = buf,
    callback = function()
      -- A draft must not make `:qa` fail with "No write since last change".
      vim.bo[buf].modified = false
      resize_all(buf)
      M.hint(root)
    end,
  })
  -- The agent can change while the input is empty.
  api.nvim_create_autocmd({ "BufWinEnter", "BufEnter" }, {
    buf = buf,
    callback = function()
      M.hint(root)
    end,
  })
  vim.keymap.set("n", "<CR>", send, { buf = buf, desc = "dev: send" })
  vim.keymap.set({ "n", "i" }, "<C-s>", send, { buf = buf, desc = "dev: send" })
  vim.keymap.set("n", "q", function()
    require("dev.panel").close()
  end, { buf = buf, desc = "dev: close the panel, keeping the draft" })
  return buf
end

function M.setup_win(win)
  for name, value in pairs({
    winfixheight = true,
    number = false,
    relativenumber = false,
    signcolumn = "no",
    foldcolumn = "0",
    cursorline = false,
    wrap = true,
    linebreak = true,
    winbar = "",
    statuscolumn = "%#DevInputPrompt#%{v:lnum == 1 && v:virtnum == 0 ? '❯ ' : '  '}",
  }) do
    api.nvim_set_option_value(name, value, { scope = "local", win = win })
  end
end

return M
