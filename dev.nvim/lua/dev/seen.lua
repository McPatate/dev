--- Tells the daemon when the user saw a session whose last turn is unread: the one its panel
--- shows, while the editor has the focus. Unread is the daemon's word, for every client, until
--- one says so.
local api = vim.api

local M = {}

local focused = true

--- The sessions the daemon said are unread, by conversation key.
local unread = {}

--- Says the session the panel shows was seen, if it is unread and the editor is in front.
function M.mark()
  local shown = require("dev.panel").key()
  if not (focused and shown and unread[shown]) then
    return
  end
  unread[shown] = nil
  local params = require("dev.sessions").params(shown, {})
  require("dev.client").request(params.root, "dev/seen", params, function() end, true)
end

--- Takes the `dev/roots` entries `roots`: which sessions are unread now.
function M.roots(roots)
  local sessions, val = require("dev.sessions"), require("dev.client").val
  unread = {}
  for _, r in ipairs(roots) do
    local list = val(r.sessions)
    for _, s in ipairs(type(list) == "table" and #list > 0 and list or { r }) do
      if val(s.unread) == true then
        unread[sessions.key(r.root, val(s.name))] = true
      end
    end
  end
  M.mark()
end

local group = api.nvim_create_augroup("dev.seen", { clear = true })
api.nvim_create_autocmd("FocusGained", {
  group = group,
  callback = function()
    focused = true
    M.mark()
  end,
})
api.nvim_create_autocmd("FocusLost", {
  group = group,
  callback = function()
    focused = false
  end,
})

return M
