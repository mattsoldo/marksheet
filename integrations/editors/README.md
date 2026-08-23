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
and diagnostics. `marksheet lsp` uses stdio JSON-RPC framing, requires an
`initialize`/`shutdown`/`exit` lifecycle, translates UTF-8 source spans to
UTF-16 LSP positions, and caps each message at 16 MiB with an 8 KiB header
budget. Preview clients request a bounded first-sheet rectangle and show
calculated values. Future hover, navigation, formatting, code actions,
incremental synchronization, and richer preview protocols should extend this
common boundary rather than embedding format logic in editor-specific code.

The current integration limits are deliberate: VS Code previews through a
read-only calculated webview, Zed previews the implicit `sheet1!A1:L30` range
in a terminal task, and Neovim previews a configurable first-sheet range in a
scratch split. None edits source through the preview. `.ms` is claimed
automatically; `.csv` and `.md` require an explicit Marksheet language or
filetype selection in Zed and Neovim, while VS Code leaves their normal language
associations intact and exposes explicit commands for them. The packages have
not been published to their respective marketplaces or registries.

These directories are development and packaging sources. Marketplace,
registry, or plugin-index publication is an explicit release operation and is
not performed automatically by this repository.
