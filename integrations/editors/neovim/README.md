# Marksheet for Neovim

This plugin targets Neovim 0.10 or newer and uses the installed `marksheet`
CLI as its language server and preview engine. It provides `.ms` filetype
detection, lightweight syntax highlighting, live diagnostics for unsaved
buffers, and a calculated grid preview in a scratch split.

Add this directory with your plugin manager, or add it to `runtimepath`, then
ensure `marksheet` is on `PATH`. The plugin configures itself with defaults;
to override them, call:

```lua
require("marksheet").setup({
  command = "/path/to/marksheet",
  preview_rows = 40,
  preview_columns = 16,
})
```

Use `:MarksheetPreview` for the first sheet's bounded calculated preview. For
a bare `.csv` or Markdown-table `.md` workbook, run `:setfiletype marksheet`
to opt that buffer into live diagnostics without globally taking over those
widely used extensions.

The plugin writes the current unsaved buffer to a private temporary file only
for `inspect` and `calc`, deletes it after the request, and never parses or
rewrites workbook source itself.

## Headless verification

With Neovim installed, run the focused integration check from the repository
root:

```sh
nvim --headless -u NONE -l integrations/editors/neovim/tests/headless.lua
```

It exercises explicit setup after the default bootstrap, repeated preview
updates of one scratch buffer, command-launch failure cleanup, and the syntax
rules for version headers, comments, and decimal numbers.
