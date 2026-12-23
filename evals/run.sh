#!/usr/bin/env bash
# Minimal eval runner. Usage: evals/run.sh [--validate] [--repeat K] [task-name ...]
# Live mode needs credentials (ANTHROPIC_API_KEY or a Cursor login) and HARNESS_MODEL.
# Each task (evals/tasks/*.json: prompt, setup, check) runs in a fresh temp dir.
# check runs there with $EVAL_OUT = file holding the agent's stdout; exit 0 = pass.
# --validate: offline; runs setup only and requires check to FAIL (non-vacuous).
# --repeat K (or EVAL_REPEAT=K, default 1): run each task K times, report passes as n/K.
# Per run, tool calls come from the session log (role "tool" lines) and cost from the
# footer's `$x.xxxx` if the harness printed one; both are best effort ("-" when absent).
set -u
here="$(cd "$(dirname "$0")" && pwd)"
validate=0; repeat="${EVAL_REPEAT:-1}"
while [ $# -gt 0 ]; do
  case "$1" in
    --validate) validate=1; shift ;;
    --repeat) repeat="${2:?--repeat needs a number}"; shift 2 ;;
    --repeat=*) repeat="${1#--repeat=}"; shift ;;
    *) break ;;
  esac
done
case "$repeat" in ''|*[!0-9]*|0) echo "repeat must be a positive integer" >&2; exit 2 ;; esac
[ $validate -eq 1 ] && repeat=1
tasks=("$@"); [ ${#tasks[@]} -eq 0 ] && tasks=($(cd "$here/tasks" && ls *.json | sed 's/\.json$//'))
[ $validate -eq 0 ] && : "${HARNESS_MODEL:?set HARNESS_MODEL, e.g. anthropic/claude-sonnet-5-5}"
sessions="${HYPOMNEMA_DATA_DIR:-$HOME/.local/share/hypomnema}/harness-sessions"
pass=0; fail=0; total_runs=0; total_pass=0; total_tools=0; total_cost=0
for t in "${tasks[@]}"; do
  f="$here/tasks/$t.json"
  task_pass=0; task_tools=0; task_cost=0
  for i in $(seq 1 "$repeat"); do
    dir="$(mktemp -d)"; export EVAL_OUT="$dir.out"; : > "$EVAL_OUT"
    (cd "$dir" && bash -c "$(jq -r .setup "$f")") >/dev/null 2>&1
    tr=""; tools="-"; cost="-"
    if [ $validate -eq 0 ]; then
      touch "$dir.mark"
      (cd "$dir" && harness --model "$HARNESS_MODEL" "$(jq -r .prompt "$f")") > "$EVAL_OUT" 2>"$dir.err"
      tr="$(find "$sessions" -type f -newer "$dir.mark" 2>/dev/null | head -1)"
      [ -n "$tr" ] && tools="$(grep -c '"role":"tool"' "$tr")"
      c="$(cat "$EVAL_OUT" "$dir.err" 2>/dev/null | sed 's/\x1b\[[0-9;]*m//g' | grep '─' | grep -o '\$[0-9][0-9.]*' | tail -1 | tr -d '$')"
      [ -n "$c" ] && cost="$c"
    fi
    (cd "$dir" && bash -c "$(jq -r .check "$f")") >/dev/null 2>&1; rc=$?
    if [ $validate -eq 1 ]; then
      [ $rc -ne 0 ] && { ok=1; label="OK (check fails before agent)"; } || { ok=0; label="VACUOUS (check passes with no agent)"; }
    else
      [ $rc -eq 0 ] && { ok=1; label=PASS; } || { ok=0; label=FAIL; }
    fi
    total_runs=$((total_runs+1))
    [ $ok = 1 ] && { task_pass=$((task_pass+1)); total_pass=$((total_pass+1)); }
    [ "$tools" != "-" ] && { task_tools=$((task_tools+tools)); total_tools=$((total_tools+tools)); }
    [ "$cost" != "-" ] && { task_cost="$(awk "BEGIN{print $task_cost+$cost}")"; total_cost="$(awk "BEGIN{print $total_cost+$cost}")"; }
    echo "$label  $t  run $i/$repeat  tools=$tools cost=$cost${tr:+  transcript=$tr}  dir=$dir"
  done
  [ $task_pass -eq "$repeat" ] && pass=$((pass+1)) || fail=$((fail+1))
  echo "== $t: $task_pass/$repeat  tools=$task_tools cost=\$$task_cost"
done
echo "--- tasks: $pass all-ok, $fail with failures, $((pass+fail)) total; runs: $total_pass/$total_runs ok; tools=$total_tools cost=\$$total_cost"
[ $fail -eq 0 ]
