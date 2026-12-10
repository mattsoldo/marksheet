# Coding-Harness Plugins & Integrations

Marksheet ships first-class plugins, skills, and a **native Rust MCP server**
(`marksheet mcp --workspace .`) with zero Python or Node runtime requirements.

## Install by coding harness

### Universal skill (Claude Code, Codex, Cursor, OpenCode, Windsurf, Cline, Copilot)

```sh
npx skills add mattsoldo/marksheet
```

Installs [skills/marksheet/SKILL.md](../../skills/marksheet/SKILL.md) with
syntax cheatsheets, authoring workflows, and examples.

### Claude Code (plugin + MCP + automatic `.ms` validation hook)

```text
/plugin marketplace add mattsoldo/marksheet
/plugin install marksheet@marksheet
```

Includes:
- Native MCP tools via [`.mcp.json`](../../.mcp.json) (`marksheet mcp --workspace .`)
- Automatic `PostToolUse` hook ([`hooks/hooks.json`](../../hooks/hooks.json))
  running `marksheet test` whenever Claude writes or edits a `.ms` file
- Canonical skill ([`skills/marksheet/SKILL.md`](../../skills/marksheet/SKILL.md))

### OpenAI Codex

```sh
codex mcp add marksheet -- marksheet mcp --workspace .
npx skills add mattsoldo/marksheet
```

See [codex/README.md](codex/README.md) for workspace config and `$marksheet`
invocation metadata (`skills/marksheet/agents/openai.yaml`).

### Cursor

Install the repository as a Cursor plugin (uses
[`.cursor-plugin/plugin.json`](../../.cursor-plugin/plugin.json)), or copy
[`.cursor/rules/marksheet.mdc`](../../.cursor/rules/marksheet.mdc) and
[`.mcp.json`](../../.mcp.json) into your project.

### Gemini CLI

```sh
gemini extensions install https://github.com/mattsoldo/marksheet
```

Uses [`gemini-extension.json`](../../gemini-extension.json) to register both
the `marksheet` MCP server and `skills/marksheet/SKILL.md` context.

### Google Antigravity

See [antigravity/README.md](antigravity/README.md) for MCP server and skill
registration.

### Any MCP-compatible client (Windsurf, Cline, Zed, Continue, OpenCode)

Add to your `mcpServers` JSON configuration:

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

## Acceptance harness

`integrations/harnesses/claude-code/harness.json` and
`integrations/harnesses/codex/harness.json` wire the automated acceptance suite
verified by `tests/harness/validate.sh` and `tests/harness/validate_plugins.py`.
