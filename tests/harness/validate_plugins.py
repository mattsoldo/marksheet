#!/usr/bin/env python3
"""Validate all coding-harness plugin manifests, skills, MCP configs, and hooks."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def load_json(relative: str) -> dict:
    path = ROOT / relative
    assert path.is_file(), f"missing manifest: {relative}"
    return json.loads(path.read_text(encoding="utf-8"))


def check_manifests() -> None:
    claude = load_json(".claude-plugin/plugin.json")
    assert claude["name"] == "marksheet"
    assert (ROOT / claude["skills"].removeprefix("./")).is_dir()
    assert (ROOT / claude["hooks"].removeprefix("./")).is_file()
    assert (ROOT / claude["mcpServers"].removeprefix("./")).is_file()

    marketplace = load_json(".claude-plugin/marketplace.json")
    assert marketplace["name"] == "marksheet"
    assert any(p["name"] == "marksheet" for p in marketplace["plugins"])

    mcp = load_json(".mcp.json")
    server = mcp["mcpServers"]["marksheet"]
    assert server["command"] == "marksheet"
    assert server["args"][:2] == ["mcp", "--workspace"]

    hooks = load_json("hooks/hooks.json")
    post_hooks = hooks["hooks"]["PostToolUse"]
    assert post_hooks and post_hooks[0]["hooks"][0]["type"] == "command"
    hook_script = ROOT / "hooks/check-marksheet.sh"
    assert hook_script.is_file() and os.access(hook_script, os.X_OK)
    subprocess.run(["sh", "-n", str(hook_script)], check=True)

    cursor = load_json(".cursor-plugin/plugin.json")
    assert cursor["name"] == "marksheet"
    assert (ROOT / cursor["rules"]).is_dir()
    assert (ROOT / cursor["skills"]).is_dir()
    assert (ROOT / cursor["mcpServers"]).is_file()
    rule_text = (ROOT / ".cursor/rules/marksheet.mdc").read_text(encoding="utf-8")
    assert '"**/*.ms"' in rule_text

    gemini = load_json("gemini-extension.json")
    assert gemini["name"] == "marksheet"
    assert (ROOT / gemini["contextFileName"]).is_file()
    assert gemini["mcpServers"]["marksheet"]["command"] == "marksheet"

    # Canonical skill and synced copy
    canonical = (ROOT / "skills/marksheet/SKILL.md").read_text(encoding="utf-8")
    synced = (ROOT / "integrations/skill/SKILL.md").read_text(encoding="utf-8")
    assert canonical == synced, "skills/marksheet/SKILL.md and integrations/skill/SKILL.md drifted"
    assert canonical.startswith("---\nname: marksheet\n")
    openai_yaml = (ROOT / "skills/marksheet/agents/openai.yaml").read_text(encoding="utf-8")
    assert "display_name:" in openai_yaml and "allow_implicit_invocation:" in openai_yaml


def check_hook_runtime() -> None:
    binary = ROOT / "target/debug/marksheet"
    if not binary.exists():
        binary = ROOT / "target/release/marksheet"
    if not binary.exists():
        print("skipping runtime hook check (binary not built)", file=sys.stderr)
        return

    env = dict(os.environ)
    env["PATH"] = f"{binary.parent}:{env.get('PATH', '')}"
    hook = ROOT / "hooks/check-marksheet.sh"

    # Valid .ms file passes with exit 0.
    valid_payload = json.dumps(
        {"tool_input": {"file_path": str(ROOT / "examples/budget.ms")}}
    )
    res = subprocess.run(
        [str(hook)], input=valid_payload, text=True, capture_output=True, env=env
    )
    assert res.returncode == 0, f"expected pass for budget.ms: {res.stderr}"

    # Non-.ms file is ignored with exit 0.
    other_payload = json.dumps({"tool_input": {"file_path": str(ROOT / "README.md")}})
    res_other = subprocess.run(
        [str(hook)], input=other_payload, text=True, capture_output=True, env=env
    )
    assert res_other.returncode == 0

    # Invalid .ms file exits 2 with stderr message.
    with tempfile.NamedTemporaryFile(suffix=".ms", mode="w", delete=False) as tmp:
        tmp.write("#!marksheet broken\n@sheet s \"S\"\n")
        bad_path = tmp.name
    try:
        bad_payload = json.dumps({"tool_input": {"file_path": bad_path}})
        res_bad = subprocess.run(
            [str(hook)], input=bad_payload, text=True, capture_output=True, env=env
        )
        assert res_bad.returncode == 2, f"expected exit 2, got {res_bad.returncode}"
        assert "MS1001" in res_bad.stderr
    finally:
        os.unlink(bad_path)


def main() -> int:
    check_manifests()
    check_hook_runtime()
    print("coding-harness plugins, manifests, skills, and hooks validated")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
