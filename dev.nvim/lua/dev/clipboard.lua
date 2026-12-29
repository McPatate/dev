local M = {}

local mac = [[
ObjC.import('AppKit')
const board = $.NSPasteboard.generalPasteboard
const img = $.NSImage.alloc.initWithPasteboard(board)
if (!img || !img.isValid) throw Error('Copy an image first')
const rep = $.NSBitmapImageRep.imageRepWithData(img.TIFFRepresentation)
let data = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}))
if (data.length > 3145728) {
  data = rep.representationUsingTypeProperties($.NSBitmapImageFileTypeJPEG, $({NSImageCompressionFactor:0.82}))
}
if (data.length > 3145728) throw Error('Image exceeds 3 MiB')
ObjC.unwrap(data.base64EncodedStringWithOptions(0))
]]

function M.read(done)
  local cmd
  local apple = vim.fn.has("mac") == 1
  if apple then
    cmd = { "osascript", "-l", "JavaScript", "-e", mac }
  elseif vim.env.WAYLAND_DISPLAY and vim.fn.executable("wl-paste") == 1 then
    cmd = { "wl-paste", "--no-newline", "--type", "image/png" }
  elseif vim.fn.executable("xclip") == 1 then
    cmd = { "xclip", "-selection", "clipboard", "-t", "image/png", "-o" }
  else
    return done("Image paste needs macOS, wl-paste or xclip")
  end
  vim.system(
    cmd,
    { timeout = 10000 },
    vim.schedule_wrap(function(result)
      if result.code ~= 0 or result.stdout == "" then
        return done((result.stderr or ""):find("3 MiB", 1, true) and "Image exceeds 3 MiB" or "Copy an image first")
      end
      local data = apple and vim.trim(result.stdout) or vim.base64.encode(result.stdout)
      if #data > 4 * 1024 * 1024 then
        return done("Image exceeds 3 MiB")
      end
      done(nil, data)
    end)
  )
end

return M
