#!/bin/sh
# Gives Claude Code a small broken project and no tools except pirca's, over the Model Context
# Protocol. Prints every tool call the agent made and what pirca would commit afterwards.
#
#   probes/claude_code_mcp.sh target/release/pirca [MODEL]
#
# It needs the `claude` program, signed in. The agent's own settings, hooks and memory are
# left out, and no session is saved. Everything happens in a temporary directory.
set -eu

pirca=$(realpath "$1")
model=${2:-haiku}
work=$(mktemp -d "${TMPDIR:-/tmp}/pirca-agent-XXXXXX")
trap 'rm -rf "$work"' EXIT
mkdir "$work/app" "$work/home" "$work/store"
cd "$work/app"
printf 'def mean(prices):\n    return sum(prices) / len(prices)\n' > calc.py
printf 'import calc\n\nassert calc.mean([2, 4, 6]) == 4\nassert calc.mean([]) == 0\nprint("passed")\n' > test_calc.py
git init -q .
git -c user.name=probe -c user.email=probe@example.com add -A
git -c user.name=probe -c user.email=probe@example.com commit -q -m "a failing test"

cat > "$work/mcp.json" <<JSON
{"mcpServers": {"pirca": {"command": "$pirca", "args": ["mcp"],
  "env": {"PIRCA_STORE": "$work/store", "HOME": "$work/home"}}}}
JSON

claude -p 'In this project `python3 -B test_calc.py` fails. Find out why, fix calc.py, and run the test again to show that it passes. The pirca tools are the only way you have to run commands.' \
    --model "$model" --mcp-config "$work/mcp.json" --strict-mcp-config --tools "" \
    --allowedTools mcp__pirca --setting-sources project --no-session-persistence \
    --output-format stream-json --verbose < /dev/null > "$work/transcript.jsonl" || true

python3 - "$work/transcript.jsonl" <<'PY'
import json, sys
calls = {}
for line in open(sys.argv[1]):
    try:
        event = json.loads(line)
    except ValueError:
        continue
    if event.get("type") == "system" and event.get("subtype") == "init":
        print("agent:", "Claude Code", event.get("claude_code_version", ""), "with", event.get("model", ""))
        print("tools:", " ".join(tool for tool in event.get("tools", [])))
    for block in (event.get("message") or {}).get("content") or []:
        if not isinstance(block, dict):
            continue
        if block.get("type") == "tool_use":
            calls[block["id"]] = block
            print(f"\n{block['name'].removeprefix('mcp__pirca__')} {json.dumps(block['input'])}")
        if block.get("type") == "tool_result":
            content = block.get("content")
            text = content if isinstance(content, str) else "".join(part.get("text", "") for part in content or [])
            print(text.rstrip())
    if event.get("type") == "result":
        print(f"\nthe agent ended after {event.get('num_turns')} turns:", (event.get("result") or "").strip().splitlines()[0][:200])
PY

run() { env PIRCA_STORE="$work/store" HOME="$work/home" "$pirca" "$@"; }
echo
echo "--- the real directory before a commit"
changed=$(git status --short)
echo "git status: ${changed:-clean}"
cat calc.py
echo "--- pirca diff"
run diff
echo "--- pirca commit"
run commit
changed=$(git status --short)
echo "git status: ${changed:-clean}"
python3 -B test_calc.py
