--- The attachments of a prompt, as `<leader>aa` writes them: a file's lines (`path:12-162` over
--- a fenced block), a review hunk (a fenced `diff` block with its `---`/`+++`/`@@` lines) and
--- transcript text (a blockquote). Lines or a hunk of a tree with a PR have a line above them
--- that names it, `PR #412 of owner/name`. Those longer than MAX_LINES fold to one line saying
--- what they are; the text stays as it is.
local M = {}

M.MAX_LINES = 5

--- The line that closes the fence opened by `fence` (its backticks), after line `from`.
local function closing(lines, from, fence)
  for i = from + 1, #lines do
    if lines[i] == fence then
      return i
    end
  end
end

--- The attachments of `lines` longer than MAX_LINES, in order: `{ first, last, label }`, with
--- 1-based lines.
function M.blocks(lines)
  local out = {}
  local i, n = 1, #lines
  while i <= n do
    -- The line that names the PR is part of what follows it.
    local first = i
    local pr = lines[i + 1] and lines[i]:match("^PR (#%d+)")
    if pr then
      i = i + 1
    end
    local of = pr and " · PR " .. pr or ""
    local line = lines[i]
    local path, from, to = line:match("^(%S+):(%d+)%-(%d+)$")
    local fence = path and (lines[i + 1] or ""):match("^(```+)")
    local last
    if fence then
      last = closing(lines, i + 1, fence)
      if last and last - i - 2 > M.MAX_LINES then
        out[#out + 1] = { first, last, ("[%s L%s-%s%s]"):format(vim.fs.basename(path), from, to, of) }
      end
    elseif line:match("^```+diff$") then
      fence = line:match("^(```+)")
      local file = (lines[i + 2] or ""):match("^%+%+%+ b/(.+)$") or (lines[i + 1] or ""):match("^%-%-%- a/(.+)$")
      local start, count = (lines[i + 3] or ""):match("^@@ %-%S+ %+(%d+),?(%d*) @@")
      last = file and start and (lines[i + 1] or ""):match("^%-%-%- ") and closing(lines, i + 3, fence)
      if last and last - i - 4 > M.MAX_LINES then
        start, count = tonumber(start), tonumber(count) or 1
        local range = count > 1 and ("L%d-%d"):format(start, start + count - 1) or ("L%d"):format(start)
        out[#out + 1] = { first, last, ("[%s hunk %s%s]"):format(vim.fs.basename(file), range, of) }
      end
    elseif line:match("^>") then
      last = i
      while lines[last + 1] and lines[last + 1]:match("^>") do
        last = last + 1
      end
      if last - i + 1 > M.MAX_LINES then
        out[#out + 1] = { i, last, ("[quote · %d lines]"):format(last - i + 1) }
      end
    end
    i = (last or i) + 1
  end
  return out
end

function M.highlights()
  vim.api.nvim_set_hl(0, "DevAttachment", { link = "Special", default = true })
end

return M
