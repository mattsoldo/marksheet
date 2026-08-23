local M = {}

local defaults = {
  command = "marksheet",
  preview_rows = 30,
  preview_columns = 12,
}

local options = vim.deepcopy(defaults)
local preview_buffer_name = "Marksheet Preview"

local function is_candidate(buffer)
  local extension = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(buffer), ":e"):lower()
  return vim.bo[buffer].filetype == "marksheet"
    or extension == "ms"
    or extension == "csv"
    or extension == "md"
end

local function column_name(index)
  local result = ""
  while index > 0 do
    index = index - 1
    result = string.char(65 + (index % 26)) .. result
    index = math.floor(index / 26)
  end
  return result
end

local function value_text(value)
  if not value or value.kind == "blank" then
    return ""
  end
  if value.value ~= nil then
    return tostring(value.value)
  end
  return tostring(value.code or value.kind or "")
end

local function preview_buffer()
  local buffer = vim.fn.bufnr(preview_buffer_name)
  if buffer ~= -1 and vim.api.nvim_buf_is_valid(buffer) then
    local window = vim.fn.bufwinid(buffer)
    if window == -1 then
      vim.cmd("botright vnew")
      vim.api.nvim_win_set_buf(0, buffer)
    else
      vim.api.nvim_set_current_win(window)
    end
    return buffer
  end

  vim.cmd("botright vnew")
  buffer = vim.api.nvim_get_current_buf()
  vim.bo[buffer].buftype = "nofile"
  vim.bo[buffer].bufhidden = "hide"
  vim.bo[buffer].buflisted = false
  vim.bo[buffer].swapfile = false
  vim.bo[buffer].filetype = "marksheetpreview"
  vim.api.nvim_buf_set_name(buffer, preview_buffer_name)
  return buffer
end

local function render_preview(file_name, sheet, range, calculation)
  local grid = {}
  local row_count, column_count = 1, 1
  for _, cell in ipairs(calculation.cells or {}) do
    local letters, digits = cell.coordinate:match("^([A-Z]+)([1-9][0-9]*)$")
    local text = value_text(cell.value)
    if letters and text ~= "" then
      local column = 0
      for index = 1, #letters do
        column = column * 26 + letters:byte(index) - 64
      end
      local row = tonumber(digits)
      row_count = math.max(row_count, row)
      column_count = math.max(column_count, column)
      grid[row] = grid[row] or {}
      grid[row][column] = text:gsub("[\r\n]", "↵")
    end
  end

  local widths = {}
  for column = 1, column_count do
    widths[column] = vim.fn.strdisplaywidth(column_name(column))
    for row = 1, row_count do
      widths[column] = math.max(
        widths[column],
        vim.fn.strdisplaywidth(grid[row] and grid[row][column] or "")
      )
    end
  end

  local function formatted_row(values)
    local fields = {}
    for column = 1, column_count do
      local value = values[column] or ""
      fields[column] = value .. string.rep(" ", widths[column] - vim.fn.strdisplaywidth(value))
    end
    return table.concat(fields, " │ ")
  end

  local header = {}
  for column = 1, column_count do
    header[column] = column_name(column)
  end
  local lines = {
    string.format("%s — %s · %s · calculated preview", file_name, sheet, range),
    "",
    "    " .. formatted_row(header),
  }
  local rule_width = vim.fn.strdisplaywidth(lines[#lines])
  table.insert(lines, string.rep("─", rule_width))
  for row = 1, row_count do
    table.insert(lines, string.format("%3d %s", row, formatted_row(grid[row] or {})))
  end

  local buffer = preview_buffer()
  vim.bo[buffer].modifiable = true
  vim.api.nvim_buf_set_lines(buffer, 0, -1, false, lines)
  vim.bo[buffer].modifiable = false
end

local function source_to_temporary_file(buffer)
  local source = table.concat(vim.api.nvim_buf_get_lines(buffer, 0, -1, false), "\n")
  if vim.bo[buffer].endofline then
    source = source .. "\n"
  end
  local extension = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(buffer), ":e")
  local temporary = vim.fn.tempname() .. "." .. (extension ~= "" and extension or "ms")
  local file, error_message = io.open(temporary, "wb")
  if not file then
    error(error_message)
  end
  file:write(source)
  file:close()
  return temporary
end

local function decode_report(result, version)
  local stdout = result and result.stdout or ""
  local stderr = result and result.stderr or ""
  if stdout == "" then
    error(stderr ~= "" and stderr or "marksheet produced no output")
  end
  local report = vim.json.decode(stdout)
  if report.version ~= version then
    error("expected " .. version .. " output from marksheet")
  end
  return report
end

local function remove_temporary_file(temporary)
  if temporary then
    vim.uv.fs_unlink(temporary)
  end
end

local function launch_preview_command(arguments, temporary, callback)
  local started, launch_error = pcall(vim.system, arguments, { text = true }, vim.schedule_wrap(callback))
  if not started then
    remove_temporary_file(temporary)
    vim.notify("Marksheet preview failed to start: " .. tostring(launch_error), vim.log.levels.ERROR)
    return false
  end
  return true
end

function M.preview()
  local buffer = vim.api.nvim_get_current_buf()
  if not is_candidate(buffer) then
    vim.notify("Open a .ms, .csv, or .md workbook first", vim.log.levels.ERROR)
    return
  end
  local ok, temporary = pcall(source_to_temporary_file, buffer)
  if not ok then
    vim.notify("Marksheet preview failed: " .. temporary, vim.log.levels.ERROR)
    return
  end
  local file_name = vim.fn.fnamemodify(vim.api.nvim_buf_get_name(buffer), ":t")
  launch_preview_command({ options.command, "inspect", temporary }, temporary, function(inspect_result)
    local inspected, inspection = pcall(decode_report, inspect_result, "marksheet-inspect@1")
    if not inspected then
      remove_temporary_file(temporary)
      vim.notify("Marksheet preview failed: " .. inspection, vim.log.levels.ERROR)
      return
    end
    local sheet = inspection.workbook and inspection.workbook.sheets[1] or nil
    if not sheet then
      remove_temporary_file(temporary)
      vim.notify("Marksheet preview failed: workbook has no previewable sheet", vim.log.levels.ERROR)
      return
    end
    local range = string.format("A1:%s%d", column_name(options.preview_columns), options.preview_rows)
    launch_preview_command({
      options.command,
      "calc",
      temporary,
      "--sheet",
      sheet.id,
      "--range",
      range,
      "--format",
      "json",
    }, temporary, function(calc_result)
      remove_temporary_file(temporary)
      local calculated, calculation = pcall(decode_report, calc_result, "marksheet-calc@1")
      if not calculated then
        vim.notify("Marksheet preview failed: " .. calculation, vim.log.levels.ERROR)
        return
      end
      render_preview(file_name, sheet.label, range, calculation)
    end)
  end)
end

function M.setup(user_options)
  options = vim.tbl_deep_extend("force", options, user_options or {})
  local group = vim.api.nvim_create_augroup("marksheet", { clear = true })
  vim.api.nvim_create_autocmd({ "BufRead", "BufNewFile" }, {
    group = group,
    pattern = "*.ms",
    callback = function(event)
      vim.bo[event.buf].filetype = "marksheet"
    end,
  })
  vim.api.nvim_create_autocmd("FileType", {
    group = group,
    pattern = "marksheet",
    callback = function(event)
      if vim.fn.executable(options.command) == 1 then
        vim.lsp.start({
          name = "marksheet",
          cmd = { options.command, "lsp" },
          root_dir = vim.fs.root(event.buf, { ".git" }) or vim.fn.getcwd(),
        })
      else
        vim.notify("Marksheet CLI is not on PATH", vim.log.levels.WARN)
      end
    end,
  })
  vim.api.nvim_create_user_command("MarksheetPreview", M.preview, { force = true })
end

return M
