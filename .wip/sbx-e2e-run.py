#!/usr/bin/env python3
"""Sandboxed end-to-end check: dla install and a .NET heap capture with the plugin data
directory read-only (Claude Code keeps its configuration directory read-only to sandboxed
commands)."""
import json, os, shutil, subprocess
W = "/root/dla-real/sbx-e2e/sb"
os.makedirs(W, exist_ok=False)
config = os.path.join(W, "config"); data = os.path.join(config, "plugins", "data", "dla-inline")
project = os.path.join(W, "project"); tmp = os.path.join(W, "tmp"); cache = os.path.join(W, "cache")
for d in (data, tmp, cache): os.makedirs(d)
shutil.copytree("/home/user/dla/bench/fixtures/dotnet-poller/project", project)
g = ["git", "-C", project, "-c", "user.name=t", "-c", "user.email=t@example.invalid"]
subprocess.run(["git", "-C", project, "init", "-q"], check=True)
subprocess.run(g + ["add", "-A"], check=True); subprocess.run(g + ["commit", "-qm", "i"], check=True)
shutil.copy("/tmp/claude-0/s/534427872574/scratchpad/sbx-fix/e2e.sh", os.path.join(W, "e2e.sh"))
home = ["/root/.nuget", "/root/.dotnet", "/root/.templateengine", "/root/.aspnet", "/root/.local/share"]
nuget = ["api.nuget.org", "globalcdn.nuget.org", "www.nuget.org", "crl3.digicert.com",
         "crl4.digicert.com", "ocsp.digicert.com"]
settings = {"sandbox": {"enabled": True, "autoAllowBashIfSandboxed": True,
            "allowUnsandboxedCommands": False, "failIfUnavailable": True,
            "filesystem": {"allowWrite": [project, tmp, cache, "/tmp", data] + home},
            "network": {"allowedDomains": nuget}},
            "permissions": {"allow": ["Bash"]}}
sp = os.path.join(W, "settings.json"); json.dump(settings, open(sp, "w"), indent=1)
DENY_PREFIX = ("CLAUDE", "CCR_", "DOCUMENTS_MCP", "SBX_", "DLA_", "MODAL_", "FSSPEC_", "CLOUDSDK_")
DENY_NAME = {"AI_AGENT", "SESSION_INGRESS_URL", "MAX_THINKING_TOKENS", "GH_TOKEN", "GITHUB_TOKEN", "IS_SANDBOX", "_JAVA_OPTIONS"}
env = {k: v for k, v in os.environ.items() if not k.startswith(DENY_PREFIX) and k not in DENY_NAME}
env.update({"CLAUDE_CONFIG_DIR": config, "DISABLE_AUTOUPDATER": "1", "CLAUDE_CODE_TMPDIR": tmp,
            "DLA_BIN": "/root/dla-real/sbx-e2e/dla", "DLA_CONSENT_TIERS": "1-4",
            "DLA_CONSENT_RAW_VALUES": "1", "DOTNET_CLI_TELEMETRY_OPTOUT": "1", "DOTNET_NOLOGO": "1"})
prompt = ("Run exactly this one Bash command, unchanged, with the Bash tool's timeout set to 600000 "
          "milliseconds, and then reply with only its full output:\n\nbash " + os.path.join(W, "e2e.sh"))
r = subprocess.run(["claude", "-p", prompt, "--settings", sp, "--strict-mcp-config",
                    "--no-session-persistence", "--model", "claude-haiku-5-5", "--max-turns", "4",
                    "--output-format", "stream-json", "--verbose", "--plugin-dir", "/home/user/dla"],
                   cwd=project, env=env, capture_output=True, text=True, timeout=1500,
                   stdin=subprocess.DEVNULL)
open(os.path.join(W, "out.jsonl"), "w").write(r.stdout)
for line in r.stdout.splitlines():
    try: e = json.loads(line)
    except Exception: continue
    m = e.get("message", {})
    for c in (m.get("content") if isinstance(m.get("content"), list) else []):
        if c.get("type") == "tool_use": print("USE", json.dumps(c["input"])[:300])
        if c.get("type") == "tool_result":
            cc = c.get("content"); print("RES", (cc if isinstance(cc, str) else json.dumps(cc))[:6000])
print("exit", r.returncode, r.stderr[-400:])
