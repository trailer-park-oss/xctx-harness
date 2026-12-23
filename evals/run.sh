#!/usr/bin/env bash
# Minimal eval runner. Usage: evals/run.sh [--validate] [task-name ...]
# Live mode needs credentials (ANTHROPIC_API_KEY or a Cursor login) and HARNESS_MODEL.
# Each task (evals/tasks/*.json: prompt, setup, check) runs in a fresh temp dir.
# check runs there with $EVAL_OUT = file holding the agent's stdout; exit 0 = pass.
# --validate: offline; runs setup only and requires check to FAIL (non-vacuous).
set -u
here="$(cd "$(dirname "$0")" && pwd)"
validate=0; [ "${1:-}" = "--validate" ] && { validate=1; shift; }
tasks=("$@"); [ ${#tasks[@]} -eq 0 ] && tasks=($(cd "$here/tasks" && ls *.json | sed 's/\.json$//'))
[ $validate -eq 0 ] && : "${HARNESS_MODEL:?set HARNESS_MODEL, e.g. anthropic/claude-sonnet-5-5}"
sessions="${HYPOMNEMA_DATA_DIR:-$HOME/.local/share/hypomnema}/harness-sessions"
pass=0; fail=0
for t in "${tasks[@]}"; do
  f="$here/tasks/$t.json"
  dir="$(mktemp -d)"; export EVAL_OUT="$dir.out"; : > "$EVAL_OUT"
  (cd "$dir" && bash -c "$(jq -r .setup "$f")") >/dev/null 2>&1
  tr=""
  if [ $validate -eq 0 ]; then
    touch "$dir.mark"
    (cd "$dir" && harness --model "$HARNESS_MODEL" "$(jq -r .prompt "$f")") > "$EVAL_OUT" 2>"$dir.err"
    tr="$(find "$sessions" -type f -newer "$dir.mark" 2>/dev/null | head -1)"
  fi
  (cd "$dir" && bash -c "$(jq -r .check "$f")") >/dev/null 2>&1; rc=$?
  if [ $validate -eq 1 ]; then
    [ $rc -ne 0 ] && { ok=1; label="OK (check fails before agent)"; } || { ok=0; label="VACUOUS (check passes with no agent)"; }
  else
    [ $rc -eq 0 ] && { ok=1; label=PASS; } || { ok=0; label=FAIL; }
  fi
  [ $ok = 1 ] && pass=$((pass+1)) || fail=$((fail+1))
  echo "$label  $t${tr:+  transcript=$tr}  dir=$dir"
done
echo "--- $pass ok, $fail bad, $((pass+fail)) total"
[ $fail -eq 0 ]
