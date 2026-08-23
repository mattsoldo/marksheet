if vim.g.loaded_marksheet then
  return
end
vim.g.loaded_marksheet = true

require("marksheet").setup()
