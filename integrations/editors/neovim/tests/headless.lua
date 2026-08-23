local script = debug.getinfo(1, "S").source
if script:sub(1, 1) ~= "@" then
  error("could not locate the headless test script", 0)
end
local root = vim.fn.fnamemodify(script:sub(2), ":p:h:h")
vim.opt.runtimepath:prepend(root)

local function fail(message)
  error(message, 0)
end

local function assert_equal(actual, expected, message)
  if actual ~= expected then
    fail(string.format("%s (expected %s, got %s)", message, vim.inspect(expected), vim.inspect(actual)))
  end
end

local function wait_for(predicate, message)
  if not vim.wait(1000, predicate, 10) then
    fail(message)
  end
end

vim.cmd("runtime plugin/marksheet.lua")
local marksheet = require("marksheet")
marksheet.setup({ command = "marksheet-test", preview_rows = 2, preview_columns = 2 })
marksheet.setup()

local original_system = vim.system
local original_notify = vim.notify
local notifications = {}
local calc_requests = 0

vim.system = function(arguments, _, callback)
  local payload
  if arguments[2] == "inspect" then
    payload = {
      version = "marksheet-inspect@1",
      workbook = { sheets = { { id = "sheet1", label = "Sheet 1" } } },
    }
  else
    calc_requests = calc_requests + 1
    payload = {
      version = "marksheet-calc@1",
      cells = { { coordinate = "A1", value = { kind = "number", value = calc_requests } } },
    }
  end
  callback({ code = 0, stdout = vim.json.encode(payload), stderr = "" })
  return {}
end
vim.notify = function(message)
  table.insert(notifications, message)
end

local source = vim.api.nvim_create_buf(true, true)
vim.api.nvim_set_current_buf(source)
vim.api.nvim_buf_set_name(source, "preview-source.ms")
vim.api.nvim_buf_set_lines(source, 0, -1, false, { "#!marksheet 0.1", '@sheet s "Sheet"' })

marksheet.preview()
wait_for(function()
  local preview = vim.fn.bufnr("Marksheet Preview")
  return preview ~= -1
    and vim.api.nvim_buf_get_lines(preview, 4, 5, false)[1] == "  1 1"
end, "first preview did not render")

local preview = vim.fn.bufnr("Marksheet Preview")
assert_equal(vim.api.nvim_buf_get_lines(preview, 0, 1, false)[1], "preview-source.ms — Sheet 1 · A1:B2 · calculated preview", "explicit setup options were not preserved")

vim.api.nvim_set_current_buf(source)
marksheet.preview()
wait_for(function()
  return vim.api.nvim_buf_is_valid(preview)
    and vim.api.nvim_buf_get_lines(preview, 4, 5, false)[1] == "  1 2"
end, "second preview did not reuse and update the scratch buffer")

local preview_count = 0
for _, buffer in ipairs(vim.api.nvim_list_bufs()) do
  if vim.fn.fnamemodify(vim.api.nvim_buf_get_name(buffer), ":t") == "Marksheet Preview" then
    preview_count = preview_count + 1
  end
end
assert_equal(preview_count, 1, "repeated previews created multiple scratch buffers")

vim.api.nvim_set_current_buf(source)
local failed_temporary
vim.system = function(arguments, _, callback)
  if arguments[2] == "inspect" then
    callback({
      code = 0,
      stdout = vim.json.encode({
        version = "marksheet-inspect@1",
        workbook = { sheets = { { id = "sheet1", label = "Sheet 1" } } },
      }),
      stderr = "",
    })
    return {}
  end
  failed_temporary = arguments[3]
  error("simulated launch failure")
end
marksheet.preview()
wait_for(function()
  return #notifications == 1
end, "launch failure was not reported")
assert_equal(vim.uv.fs_stat(failed_temporary), nil, "launch failure did not remove the temporary file")

vim.cmd("enew")
vim.bo.filetype = "marksheet"
vim.api.nvim_buf_set_lines(0, 0, -1, false, { "#!marksheet 0.1", "#!marksheet 0.1", "# TODO comment", "1.25", "1x25", ".25", "1.2.3" })
vim.cmd("runtime! syntax/marksheet.vim")

local function syntax_name(line, column)
  return vim.fn.synIDattr(vim.fn.synID(line, column, true), "name")
end

assert_equal(syntax_name(1, 1), "marksheetHeader", "first version line should be a header")
assert_equal(syntax_name(2, 1), "marksheetComment", "later header-like text should be a comment")
assert_equal(syntax_name(3, 3), "marksheetTodo", "comment TODO should retain its nested highlight")
assert_equal(syntax_name(4, 1), "marksheetNumber", "valid decimal should be highlighted")
assert_equal(syntax_name(5, 1), "", "non-decimal text should not be highlighted as a number")
assert_equal(syntax_name(6, 2), "", "leading-dot text should not be highlighted as a number")
assert_equal(syntax_name(7, 1), "", "multiple-dot text should not be highlighted as a number")

vim.system = original_system
vim.notify = original_notify
vim.cmd("qa!")
