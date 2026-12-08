#!/usr/bin/env python3
"""Does the Claude Code sandbox let a Bash command write under CLAUDE_CONFIG_DIR/plugins/data
when allowWrite lists that directory? Control: a cache directory outside the config dir."""
import json, os, subprocess, sys
work = "/root/dla-real/sbx-test"
os.makedirs(work, exist_ok=False)
config = os.path.join(work, "config"); data = os.path.join(config, "plugins", "data")
cache = os.path.join(work, "cache")
for d in (data, cache): os.makedirs(d)
settings = {"sandbox": {"enabled": True, "autoAllowBashIfSandboxed": True,
            "allowUnsandboxedCommands": False, "failIfUnavailable": True,
            "filesystem": {"allowWrite": [data, cache, "/tmp"]}, "network": {"allowedDomains": []}},
            "permissions": {"allow": ["Bash"]}}
sp = os.path.join(work, "settings.json"); json.dump(settings, open(sp, "w"))
DENY_PREFIX = ("CLAUDE", "CCR_", "DOCUMENTS_MCP", "SBX_", "DLA_", "MODAL_", "FSSPEC_", "CLOUDSDK_")
DENY_NAME = {"AI_AGENT", "SESSION_INGRESS_URL", "MAX_THINKING_TOKENS", "GH_TOKEN", "GITHUB_TOKEN", "IS_SANDBOX"}
env = {k: v for k, v in os.environ.items() if not k.startswith(DENY_PREFIX) and k not in DENY_NAME}
env.update({"CLAUDE_CONFIG_DIR": config, "DISABLE_AUTOUPDATER": "1"})
cmd_text = (f"mkdir -p {data}/dla-inline/tools && touch {data}/dla-inline/tools/x; echo data_rc=$?; "
            f"touch {data}/y; echo datatop_rc=$?; mkdir -p {cache}/z && touch {cache}/z/x; echo cache_rc=$?")
prompt = ("Run exactly this one Bash command, unchanged, and then reply with only its output:\n\n" + cmd_text)
r = subprocess.run(["claude", "-p", prompt, "--settings", sp, "--strict-mcp-config",
                    "--no-session-persistence", "--model", "claude-haiku-5-5", "--max-turns", "4",
                    "--output-format", "stream-json", "--verbose"],
                   cwd=work, env=env, capture_output=True, text=True, timeout=600)
open(os.path.join(work, "out.jsonl"), "w").write(r.stdout)
for line in r.stdout.splitlines():
    try: e = json.loads(line)
    except Exception: continue
    m = e.get("message", {})
    for c in (m.get("content") if isinstance(m.get("content"), list) else []):
        if c.get("type") == "tool_use": print("USE", json.dumps(c["input"])[:400])
        if c.get("type") == "tool_result":
            cc = c.get("content"); print("RES", (cc if isinstance(cc, str) else json.dumps(cc))[:600])
print("exit", r.returncode, r.stderr[-400:])
print("on disk:", os.path.exists(f"{data}/dla-inline/tools/x"), os.path.exists(f"{data}/y"), os.path.exists(f"{cache}/z/x"))
