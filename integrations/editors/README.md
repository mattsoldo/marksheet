# Marksheet editor integrations

Every integration delegates validation and workbook semantics to the same
Marksheet implementation. None maintains a second format parser.

| Editor | Diagnostics | Preview | Source association |
|---|---|---|---|
| [Visual Studio Code](vscode/) | `marksheet check` on live buffers | bounded calculated webview | `.ms` language; `.csv`/`.md` commands remain available |
| [Zed](zed/) | `marksheet lsp` | bounded terminal task | `.ms`; opt-in Marksheet mode for `.csv`/`.md` |
| [Neovim](neovim/) | `marksheet lsp` | bounded calculated scratch split | `.ms`; opt-in filetype for `.csv`/`.md` |

This association policy is intentional. Marksheet source forms are selected
from bytes, but CSV and Markdown are broad ecosystems; an editor plugin should
not globally claim those extensions merely because some such files are valid
workbooks.

The shared language server currently implements full-document synchronization
and diagnostics. Preview clients request a bounded first-sheet rectangle and
show calculated values. Future hover, navigation, formatting, code actions,
and richer preview protocols should extend this common boundary rather than
embedding format logic in editor-specific code.

These directories are development and packaging sources. Marketplace,
registry, or plugin-index publication is an explicit release operation and is
not performed automatically by this repository.
