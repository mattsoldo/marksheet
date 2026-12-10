# Marksheet for OpenAI Codex

## 1. Install the `marksheet` CLI

```sh
brew install mattsoldo/tap/marksheet
# or: cargo install marksheet-cli
```

## 2. Register the native MCP server

```sh
codex mcp add marksheet -- marksheet mcp --workspace .
```

Or add directly to `~/.codex/config.toml`:

```toml
[mcp_servers.marksheet]
command = "marksheet"
args = ["mcp", "--workspace", "."]
```

## 3. Install the `$marksheet` skill

```sh
npx skills add mattsoldo/marksheet
```

The skill includes `skills/marksheet/agents/openai.yaml` so Codex surfaces it
with a clean title, description, and default prompt.
