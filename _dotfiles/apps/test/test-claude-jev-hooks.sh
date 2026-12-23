#!/usr/bin/env bash
# #883 D1 tester: the desktop Claude settings register the Jev gate as a hook, and "no gate" is "no opinion".
#  - PermissionRequest (Bash|Edit|Write) and UserPromptSubmit both call `jev-gate claude`,
#  - each command is guarded: with no jev-gate on PATH it exits 0 and prints NOTHING,
#  - nothing in the registration can deny (no PreToolUse, no blocking exit code, no `deny` rule added),
#  - the three committed copies (src SoT, dist, project .claude) are identical.
# Run: bash _dotfiles/apps/test/test-claude-jev-hooks.sh
set -u
ROOT="$(cd "$(dirname "$0")/../../.." && pwd)"
S="$ROOT/_dotfiles/apps/src/claude/settings.json"
fail=0
check() { if [ "$2" != "$3" ]; then echo "FAIL $1: got '$2' want '$3'"; fail=1; fi; }
# The gate is found by name, never by position: other hooks (ai-usage) share the event. Exactly one per event.
gate() { q "[dict(h, matcher=e.get('matcher')) for e in d['hooks']['$1'] for h in e['hooks'] if 'jev-gate' in h['command']]$2"; }
q() { python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(eval(sys.argv[2], {"d": d}))' "$S" "$1"; }

check "jev events present beside the c3 guards" "$(q 'sorted(set(d["hooks"]) & {"PermissionRequest","UserPromptSubmit"})')" "['PermissionRequest', 'UserPromptSubmit']"
check "gate matcher tools (Bash/Edit/Write) are not denied" "$(q '[t for t in d["permissions"]["deny"] if t.split("(")[0] in ("Bash","Edit","Write")]')" "[]"
for ev in PermissionRequest UserPromptSubmit; do
  n="$(gate "$ev" '.__len__()')"
  check "$ev has exactly one jev-gate hook" "$n" "1"
  [ "$n" = 1 ] || continue
  [ "$ev" != PermissionRequest ] || check "PermissionRequest matcher" "$(gate "$ev" '[0]["matcher"]')" "Bash|Edit|Write"
  cmd="$(gate "$ev" '[0]["command"]')"
  case "$cmd" in *"exec jev-gate claude") ;; *) echo "FAIL $ev command is not 'jev-gate claude': $cmd"; fail=1 ;; esac
  out="$(PATH=/usr/bin:/bin sh -c "$cmd" </dev/null 2>&1)"; rc=$?
  check "$ev without jev-gate: no output, exit 0" "$out|$rc" "|0"
  tmo="$(gate "$ev" '[0]["timeout"]')"
  [ "$tmo" -ge 12 ] || { echo "FAIL $ev timeout $tmo below the gate's own 6 s call + margin"; fail=1; }
  # with a stub gate on PATH the command really runs it
  mkdir -p "$(dirname "$0")/.stub" && printf '#!/bin/sh\necho ran-$1\n' > "$(dirname "$0")/.stub/jev-gate" && chmod +x "$(dirname "$0")/.stub/jev-gate"
  out="$(PATH="$(cd "$(dirname "$0")/.stub" && pwd):/usr/bin:/bin" sh -c "$cmd" </dev/null 2>&1)"
  check "$ev with jev-gate: it runs" "$out" "ran-claude"
  rm -rf "$(dirname "$0")/.stub"
done
for c in _dotfiles/apps/dist/dotfiles/claude/settings.json .claude/settings.json; do
  cmp -s "$S" "$ROOT/$c" || { echo "FAIL $c differs from the SoT"; fail=1; }
done
[ $fail = 0 ] && echo PASS || { echo FAILED; exit 1; }
