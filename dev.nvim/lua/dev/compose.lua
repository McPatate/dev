local api = vim.api

local M = {}

local buf
local on_send

local function close()
  for _, w in ipairs(vim.fn.win_findbuf(buf)) do
    pcall(api.nvim_win_close, w, false)
  end
end

local function submit()
  local text = vim.trim(table.concat(api.nvim_buf_get_lines(buf, 0, -1, false), "\n"))
  if text == "" then
    vim.notify("dev: nothing to send", vim.log.levels.WARN)
    return
  end
  api.nvim_buf_set_lines(buf, 0, -1, false, {})
  vim.bo[buf].modified = false
  close()
  on_send(text)
end

local function create()
  buf = api.nvim_create_buf(false, true)
  api.nvim_buf_set_name(buf, "dev://ask")
  vim.bo[buf].buftype = "acwrite"
  vim.bo[buf].filetype = "markdown"
  api.nvim_create_autocmd("BufWriteCmd", { buf = buf, callback = submit })
  vim.keymap.set("n", "<CR>", submit, { buf = buf, desc = "dev: send" })
  vim.keymap.set("n", "q", close, { buf = buf, desc = "dev: close, keeping the draft" })
end

--- Opens a markdown buffer to write a prompt in. `:w` or <CR> in normal mode calls
--- `send(text)` and closes it; `q` closes it and keeps the draft for next time.
function M.open(send)
  on_send = send
  if not (buf and api.nvim_buf_is_valid(buf)) then
    create()
  end
  local win = vim.fn.win_findbuf(buf)[1]
  if win then
    api.nvim_set_current_win(win)
  else
    win = api.nvim_open_win(buf, true, { split = "below", win = 0, height = 10 })
    vim.wo[win].winfixheight = true
    vim.wo[win].wrap = true
    vim.wo[win].linebreak = true
  end
  vim.cmd.startinsert({ bang = true })
end

return M
