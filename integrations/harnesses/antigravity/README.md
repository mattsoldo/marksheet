# Marksheet for Google Antigravity

## 1. Install the `marksheet` CLI

```sh
brew install mattsoldo/tap/marksheet
# or: cargo install marksheet-cli
```

## 2. Connect the native MCP server

Add `marksheet` to your Antigravity MCP configuration:

```json
{
  "mcpServers": {
    "marksheet": {
      "command": "marksheet",
      "args": ["mcp", "--workspace", "."]
    }
  }
}
```

## 3. Install the Marksheet skill

```sh
npx skills add mattsoldo/marksheet
```

Or copy `skills/marksheet/` into your project's `.agents/skills/marksheet/`
directory.
