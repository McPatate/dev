local M = {}

-- Reuse the permission picker's long, scrollable preview for confirmations.
function M.ask(p, pick, current, done)
  local schema = p.form
  local fields = schema.properties or {}
  local keys = vim.tbl_keys(fields)
  table.sort(keys)
  local values = vim.empty_dict()
  local function choose(title, items, callback)
    pick({ title = title, form = true }, items, function(item)
      vim.schedule(function()
        if not current() then
          return
        end
        if not item then
          return done(nil)
        end
        if item.decline then
          return done({ name = "Declined", kind = "reject", answer = { action = "decline" } })
        end
        callback(item)
      end)
    end)
  end

  local function step(i)
    local key = keys[i]
    local decline = { name = "Decline", decline = true }
    if not key then
      local summary = { p.title }
      if schema.description then
        table.insert(summary, schema.description)
      end
      for _, k in ipairs(keys) do
        if values[k] ~= nil then
          local v = values[k]
          table.insert(
            summary,
            (fields[k].title or k) .. "  " .. (type(v) == "table" and table.concat(v, ", ") or tostring(v))
          )
        end
      end
      local actions = { { name = #keys == 0 and "Accept" or "Submit" }, decline }
      if #keys > 0 then
        table.insert(actions, 2, { name = "Start over", restart = true })
      end
      return choose(table.concat(summary, "\n"), actions, function(choice)
        if choice.restart then
          values = vim.empty_dict()
          return step(1)
        end
        done({ name = "Answered", answer = { action = "accept", content = values } })
      end)
    end
    local f = fields[key]
    local required = vim.tbl_contains(schema.required or {}, key)
    local title = table.concat({ p.title, f.title or key, f.description or "" }, "\n")
    local multi = f.type == "array"
    local source = multi and f.items or f
    local options = source.oneOf or source.anyOf
    if f.type == "boolean" then
      options = { { title = "Yes", const = true }, { title = "No", const = false } }
    elseif source.enum then
      options = {}
      for n, value in ipairs(source.enum) do
        table.insert(options, { title = (source.enumNames or {})[n] or value, const = value })
      end
    end
    local function advance(value)
      values[key] = value
      step(i + 1)
    end
    local items, selected, previews = {}, values[key] or {}, {}
    if options then
      for _, o in ipairs(options) do
        local name = (o.title or o.const) .. (o.description and "  " .. o.description or "")
        local preview = vim.tbl_get(o, "_meta", "_claude/askUserQuestionOption", "preview")
        if preview then
          table.insert(previews, name .. "\n" .. preview)
        end
        local checked = multi and vim.tbl_contains(selected, o.const)
        table.insert(items, { name = (checked and "✓ " or "") .. name:gsub("%s+", " "), value = o.const })
      end
      if multi and #selected >= (f.minItems or 1) and #selected <= (f.maxItems or math.huge) then
        table.insert(items, 1, { name = "Done", finished = true })
      end
    elseif vim.tbl_contains({ "string", "integer", "number" }, f.type) then
      table.insert(items, { name = "Enter answer", input = true })
    end
    if not required then
      table.insert(items, { name = "Skip", skip = true })
    end
    table.insert(items, decline)
    choose(title .. "\n" .. table.concat(previews, "\n"), items, function(choice)
      if choice.skip then
        return advance(nil)
      end
      if choice.input then
        return vim.ui.input({ prompt = (f.title or key):gsub("%s+", " ") .. "  " }, function(value)
          if not current() then
            return
          end
          if value == nil then
            return done(nil)
          end
          if f.type ~= "string" then
            value = tonumber(value)
          end
          if value == nil or (f.type == "integer" and value % 1 ~= 0) or (required and value == "") then
            return step(i)
          end
          advance(value)
        end)
      end
      if not multi then
        return advance(choice.value)
      end
      if choice.finished then
        return advance(selected)
      end
      local idx = vim.fn.index(selected, choice.value)
      if idx < 0 then
        table.insert(selected, choice.value)
      else
        table.remove(selected, idx + 1)
      end
      values[key] = selected
      step(i)
    end)
  end
  step(1)
end

return M
