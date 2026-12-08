#!/bin/bash
# Runs inside the sandboxed Bash tool. Project = cwd of the session.
W=/root/dla-real/sbx-e2e/sb
cd "$W/project" || exit 1
export PATH=/home/user/dla/bin:$PATH
out() { python3 -I -c "$1" "${@:2}"; }
echo "== shim and data dir"
dla --version
ls -d "$W"/config/plugins/data/dla-* 2>&1
touch "$W/config/plugins/data/dla-inline/x" 2>&1 | head -1
echo "== init, discover, gen"
dla run init --session-id t > "$W/tmp/init.json" 2>&1; echo "init rc=$?"
dla workload discover --lang dotnet > /dev/null 2>&1; echo "discover rc=$?"
dla harness gen --lang dotnet > /dev/null 2>&1; echo "gen rc=$?"
echo "== install"
dla install dotnet-diagnostics > "$W/tmp/install.json" 2>&1; echo "install rc=$?"
out 'import json,sys; d=json.load(open(sys.argv[1])); s=d.get("summary",{}); print("ok", d.get("ok"), "| tools_dir", s.get("tools_dir"), "| note", s.get("tools_dir_note"), "| error", (d.get("error") or {}).get("message","")[:300])' "$W/tmp/install.json"
ls -la .dla/tools/dotnet/helper/DlaDotnetTools.dll 2>&1
ls "$W"/config/plugins/data/dla-inline 2>&1
echo "== probe"
dla probe > /dev/null 2>&1; echo "probe rc=$?"
out 'import json,glob; d=json.load(open(glob.glob(".dla/2*/coverage.json")[0])); print("coverage dotnet-diagnostics:", json.dumps(d["workers"]["dotnet"]["backends"].get("dotnet-diagnostics"))[:300])'
echo "== heap capture"
dla harness run H1 --capture heap > "$W/tmp/run.json" 2>&1; echo "run rc=$?"
out 'import json,glob; r=json.load(open(sorted(glob.glob(".dla/2*/harness/H1/run-S*.json"))[-1])); print("captures:", len(r.get("captures",[]))); [print(" L:", l[:200]) for l in r.get("limitations",[]) if "--capture" in l or "capture failed" in l]'
echo "== summarize"
out 'import json,sys; d=json.load(open(sys.argv[1])); s=d.get("summary",{}); cmds=s.get("capture",{}).get("summarize") or s.get("next") or []; print("\n".join(c for c in (cmds if isinstance(cmds,list) else [cmds]) if "summarize" in c))' "$W/tmp/run.json" > "$W/tmp/sum.txt"
cat "$W/tmp/sum.txt"
first=$(grep -m1 "dla summarize heap-graph" "$W/tmp/sum.txt" | sed 's/^.*\(dla summarize heap-graph\)/\1/')
if [ -n "$first" ]; then
  eval "$first" > "$W/tmp/summ.json" 2>&1; echo "summarize rc=$?"
  out 'import json,sys; d=json.load(open(sys.argv[1])); print("ok", d.get("ok"), "| backend", d.get("backend"), "| dumps", len(d.get("dumps",[])), "| gate", d.get("gate"), "| error", (d.get("error") or {}).get("message","")[:300])' "$W/tmp/summ.json"
fi
echo "== done"
