local conn = require("dev.client")
local util = require("dev.pr.util")
local context = require("dev.pr.context")

local val = conn.val

local M = {}

--- The title (the first line) and the body (the rest) of the text of the PR editor.
function M.split(text)
  local lines = util.lines(text or "")
  local title = vim.trim(lines[1] or "")
  local body = vim.trim(table.concat(vim.list_slice(lines, 2), "\n"))
  return title, body
end

--- Opens the editor of the draft PR of the current branch context: its first line is the
--- title, the rest the body. Saving asks once more, naming the repository, the branch and its
--- base and saying that it pushes; only that answer sends `dev/context/createPr` with `confirm`.
function M.create()
  local c = context.current()
  if not c then
    return util.notify("a PR is created from a branch context: open one with :DevPR")
  end
  if c.number then
    return util.notify(("this context is %s#%d already"):format(c.repo, c.number))
  end
  local root = c.path
  local into = c.base or "the default branch"
  require("dev.pr.editor").open({
    root = root,
    key = "create-pr",
    title = ("draft PR of %s:%s → %s · first line: title"):format(c.repo, c.branch or "?", into),
    send = function(text, done)
      local title, body = M.split(text)
      if title == "" then
        return done("the first line is the PR's title: it is empty")
      end
      local question = ("dev: push %s to %s and open a draft PR %s → %s?"):format(c.branch, c.repo, c.branch, into)
      local answered = false
      require("dev.permission").select(
        { "push and open the draft PR", "cancel" },
        { prompt = question, kind = "dev.confirm" },
        function(choice)
          if answered then
            return
          end
          answered = true
          if choice ~= "push and open the draft PR" then
            return done("not created: nothing was pushed")
          end
          util.notify(("pushing %s and opening the draft PR…"):format(c.branch))
          context.request(
            "dev/context/createPr",
            { root = root, title = title, body = body, confirm = true },
            function(err, r)
              if err or not r then
                return done(err and err.message or "no answer")
              end
              done()
              c.number, c.kind, c.draft = val(r.number), "pr", true
              util.notify(("opened the draft PR %s#%d: %s"):format(c.repo, c.number, val(r.url) or ""))
              require("dev.pr.threads").reset(root)
              context.load(function()
                require("dev.review").context_changed(root)
              end)
              require("dev.input").refresh()
              vim.cmd.redrawstatus()
            end,
            true
          )
        end
      )
    end,
  })
end

return M
