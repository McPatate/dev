local conn = require("dev.client")
local util = require("dev.pr.util")
local threads = require("dev.pr.threads")
local editor = require("dev.pr.editor")

local val = conn.val

local M = {}

local EVENTS = { Comment = "COMMENT", Approve = "APPROVE", ["Request changes"] = "REQUEST_CHANGES" }

local function select(items, prompt, kind, cb)
  require("dev.permission").select(items, { prompt = prompt, kind = kind }, cb)
end

--- `owner/repo` and the number of the PR at `url`.
function M.repo_of(url)
  local repo, number = tostring(url or ""):match("^https?://[^/]+/([^/]+/[^/]+)/pull/(%d+)")
  return repo, tonumber(number)
end

--- What the pending review of `s` posts, one line each, and the counts of comments and replies.
function M.summary(s)
  local lines, comments, replies = {}, 0, 0
  for _, c in ipairs(s.pending or {}) do
    local reply = val(c.in_reply_to) ~= nil
    if reply then
      replies = replies + 1
    else
      comments = comments + 1
    end
    local line = tonumber(val(c.line))
    local start = tonumber(val(c.start_line))
    local place = line and (start and ("%s:%d-%d"):format(c.path, start, line) or ("%s:%d"):format(c.path, line))
      or c.path
    lines[#lines + 1] = ("  %s  %s%s"):format(place, reply and "↳ " or "", util.first_line(c.body))
  end
  return lines, comments, replies
end

local function plural(n, one, many)
  return ("%d %s"):format(n, n == 1 and one or many)
end

local post

--- Submits the pending review of the current context: shows what it posts, offers to edit its
--- summary, asks which kind of review, then asks once more naming the repository and the PR;
--- only that answer sends `dev/pr/submit` with `confirm`. With nothing pending there is one
--- review to post, an approval, offered at once: as often as wanted, after a review of any kind.
function M.submit(root)
  if not root then
    local c = require("dev.pr.context").current()
    if not (c and c.number) then
      return util.notify(c and "this branch has no PR yet: no review to submit" or "not in a PR context")
    end
    root = c.path
  end
  threads.ensure(root, function()
    threads.reload_pending(root, function(s)
      local repo, number = M.repo_of(s.url)
      if not repo then
        return util.notify(
          "no PR to submit a review to here" .. (s.error and ": " .. s.error or ""),
          vim.log.levels.WARN
        )
      end
      local lines, comments, replies = M.summary(s)
      local body = val(s.body)
      local head = ("review of %s#%d: %s, %s"):format(
        repo,
        number,
        plural(comments, "new comment", "new comments"),
        plural(replies, "reply", "replies")
      )
      local shown = { head }
      vim.list_extend(shown, lines)
      shown[#shown + 1] = body and "summary: " .. util.first_line(body, 80) or "no summary"
      util.notify(table.concat(shown, "\n"))
      local empty = comments + replies == 0 and not body
      local first = empty and "approve" or "continue"
      select({ first, "edit the summary", "cancel" }, "dev: " .. head, "dev.pr.submit", function(choice)
        if choice == "approve" then
          post(root, repo, number, EVENTS.Approve, true)
        elseif choice == "edit the summary" then
          editor.open({
            root = root,
            key = "summary",
            title = ("summary of the review of %s#%d"):format(repo, number),
            text = body,
            empty = true,
            send = function(text, done)
              conn.request(root, "dev/pr/body", { root = root, body = text }, function(err)
                done(err and (err.message or vim.inspect(err)))
                if not err then
                  M.submit(root)
                end
              end, true)
            end,
          })
        elseif choice == "continue" then
          local kinds = { "Comment", "Approve", "Request changes", "cancel" }
          select(kinds, "dev: post it as", "dev.pr.event", function(kind)
            if EVENTS[kind] then
              post(root, repo, number, EVENTS[kind])
            end
          end)
        end
      end)
    end)
  end)
end

function post(root, repo, number, event, bare)
  local question = bare and ("Approve %s#%d?"):format(repo, number)
    or ("Post this review on %s#%d?"):format(repo, number)
  util.confirm(question, bare and "approve" or "post", function()
    util.notify(("posting the review on %s#%d…"):format(repo, number))
    conn.request(root, "dev/pr/submit", { root = root, event = event, confirm = true }, function(err, r)
      if err then
        return util.notify(
          (err.message or vim.inspect(err)) .. " · nothing local is lost: your pending review is kept",
          vim.log.levels.ERROR
        )
      end
      util.notify("review posted: " .. tostring(val(r and r.url) or ""))
      threads.fetch(root, false)
      -- What the review changes of the PR's line in the review tree: approved, ready to merge.
      for _, node in ipairs(require("dev.review").nodes(conn.home(root))) do
        if node.source == "pr" and node.link.pr == number and node.repo == repo then
          require("dev.pr.checks").fetch(node)
        end
      end
    end, true)
  end)
end

return M
