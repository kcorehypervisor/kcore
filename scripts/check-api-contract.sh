#!/usr/bin/env bash
# Check the API compatibility contract pieces that live outside cargo test.
# See docs/api-compatibility.md.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

VERSION="$(tr -d '[:space:]' < VERSION)"
fail=0

echo "==> deprecations.toml vs option deprecated = true"
mapfile -t deprecated_symbols < <(
  # rpc Name(...) { option deprecated = true; }  — capture the rpc name
  # and message Name { option deprecated = true; }
  python3 - <<'PY'
import re, pathlib
root = pathlib.Path("proto")
for path in sorted(root.glob("*.proto")):
    text = path.read_text()
    pkg = re.search(r"package\s+([\w.]+)\s*;", text)
    package = pkg.group(1) if pkg else path.stem
    # RPCs
    for m in re.finditer(
        r"rpc\s+(\w+)\s*\([^)]*\)\s*returns\s*\([^)]*\)\s*\{[^}]*option\s+deprecated\s*=\s*true",
        text,
        re.S,
    ):
        # Find enclosing service
        before = text[: m.start()]
        services = list(re.finditer(r"service\s+(\w+)\s*\{", before))
        service = services[-1].group(1) if services else "Unknown"
        print(f"{package}.{service}.{m.group(1)}")
    # Messages with option deprecated
    for m in re.finditer(
        r"message\s+(\w+)\s*\{[^}]*option\s+deprecated\s*=\s*true",
        text,
        re.S,
    ):
        print(f"{package}.{m.group(1)}")
PY
)

ledger_symbols="$(python3 - <<'PY'
import tomllib, pathlib
data = tomllib.loads(pathlib.Path("api/deprecations.toml").read_text())
for item in data.get("item", []):
    if item.get("kind") in ("rpc", "message"):
        print(item["symbol"])
PY
)"

for sym in "${deprecated_symbols[@]}"; do
  if ! grep -qxF "$sym" <<<"$ledger_symbols"; then
    echo "error: proto deprecated symbol missing from api/deprecations.toml: $sym" >&2
    fail=1
  fi
done

while IFS= read -r sym; do
  [[ -z "$sym" ]] && continue
  found=0
  for d in "${deprecated_symbols[@]}"; do
    if [[ "$d" == "$sym" ]]; then found=1; break; fi
  done
  if [[ "$found" -eq 0 ]]; then
    echo "error: ledger rpc/message not marked option deprecated in proto: $sym" >&2
    fail=1
  fi
done <<<"$ledger_symbols"

echo "==> overdue removals vs VERSION=$VERSION"
python3 - <<PY
import tomllib, pathlib, sys
version = tuple(int(x) for x in "$VERSION".split("."))
data = tomllib.loads(pathlib.Path("api/deprecations.toml").read_text())
overdue = []
for item in data.get("item", []):
    if item.get("permanent"):
        continue
    removed = item.get("removed_in")
    if not removed:
        continue
    parts = tuple(int(x) for x in removed.split("."))
    if parts <= version:
        overdue.append(f"{item['symbol']} removed_in={removed}")
if overdue:
    print("error: symbols past removed_in must be deleted from proto/CLI:", file=sys.stderr)
    for row in overdue:
        print(f"  {row}", file=sys.stderr)
    sys.exit(1)
print("ok: no overdue removals")
PY

echo "==> feature annotations on newly added fields (diff vs origin/main when available)"
if git rev-parse --verify origin/main >/dev/null 2>&1; then
  python3 - <<'PY'
import re, subprocess, sys
diff = subprocess.run(
    ["git", "diff", "origin/main...HEAD", "--", "proto/"],
    check=True, capture_output=True, text=True,
).stdout
# Look for added field or rpc lines without a preceding feature comment in the hunk.
fail = 0
lines = diff.splitlines()
i = 0
while i < len(lines):
    line = lines[i]
    if line.startswith("+") and not line.startswith("+++"):
        body = line[1:].strip()
        if re.match(r"rpc\s+\w+", body) or re.match(r"\w.+=\s*\d+\s*;", body):
            # skip GetApiInfo itself and comments
            if "GetApiInfo" in body or body.startswith("//"):
                i += 1
                continue
            # Rewriting an existing RPC to mark it deprecated is not a new field.
            if body.startswith("rpc ") and "option deprecated" in "\n".join(lines[i : i + 4]):
                i += 1
                continue
            # look back in the hunk for feature annotation
            look = lines[max(0, i - 5) : i]
            annotated = any(
                l.startswith("+") and "feature:" in l for l in look
            ) or any(
                (not l.startswith("-")) and "feature:" in l for l in look
            )
            # Grandfathered: only enforce when the added line is not part of
            # api.proto (new contract file) — api.proto has no per-field features.
            if "proto/api.proto" in "\n".join(lines[max(0,i-40):i]):
                i += 1
                continue
            # Heuristic: require annotation only for additions outside api.proto
            # when the surrounding file path from the diff header is not api.proto.
            # Find last --- a/ or +++ b/
            header = ""
            for j in range(i, -1, -1):
                if lines[j].startswith("+++ b/"):
                    header = lines[j]
                    break
            if header.endswith("proto/api.proto"):
                i += 1
                continue
            if not annotated and ("= " in body or body.startswith("rpc ")):
                # Existing fields being added as part of syncing GetApiInfo imports
                # and option deprecated blocks are exempt.
                if "option deprecated" in body or "import \"api.proto\"" in body:
                    i += 1
                    continue
                if body.startswith("rpc GetApiInfo"):
                    i += 1
                    continue
                # Contract bootstrap (import, deprecated option, GetApiInfo) is
                # exempt. Any other new field or RPC must carry a feature line.
                print(f"error: new proto line needs // feature: <id> since: X.Y.Z: {body}", file=sys.stderr)
                fail = 1
    i += 1
sys.exit(fail)
PY
else
  echo "skip: origin/main not available"
fi

echo "==> mcp protos in sync"
if ! bash kcore-mcp/scripts/sync-protos.sh --check; then
  echo "error: run kcore-mcp/scripts/sync-protos.sh" >&2
  fail=1
fi

if [[ "$fail" -ne 0 ]]; then
  exit 1
fi
echo "API contract checks passed."
