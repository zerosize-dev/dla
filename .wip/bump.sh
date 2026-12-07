#!/bin/bash
# usage: bump.sh <old version> <new version>
# Changes the version in the four files a version commit touches (Cargo.toml, Cargo.lock,
# .claude-plugin/plugin.json, .claude-plugin/marketplace.json) and nothing else.
set -euo pipefail
old="$1"; new="$2"
cd /home/user/dla
o=$(printf '%s' "$old" | sed 's/\./\\./g')
sed -i "s/\"$o\"/\"$new\"/g" Cargo.toml .claude-plugin/plugin.json .claude-plugin/marketplace.json
# Cargo.lock: only the workspace's own packages (name = "dla..." or "dla-bench...") carry this version.
python3 - "$old" "$new" <<'PY'
import re, sys
old, new = sys.argv[1], sys.argv[2]
p = "Cargo.lock"
s = open(p).read()
s2 = re.sub(r'(\[\[package\]\]\nname = "[^"]+"\nversion = )"' + re.escape(old) + '"', lambda m: m.group(1) + '"' + new + '"', s)
open(p, "w").write(s2)
PY
grep -c "\"$new\"" Cargo.toml .claude-plugin/plugin.json .claude-plugin/marketplace.json Cargo.lock
if grep -q "\"$old\"" Cargo.toml .claude-plugin/plugin.json .claude-plugin/marketplace.json Cargo.lock; then echo "old version left"; exit 1; fi
