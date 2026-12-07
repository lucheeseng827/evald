#!/usr/bin/env bash
# The CI step evald's GitHub Action and its GitLab template share: run an eval (or a suite),
# optionally compare it with a baseline, and write one Markdown report, the body a pull-request
# comment or merge-request note carries (ops/pr-comment.sh posts it).
#
# Inputs (environment):
#   COMMAND       eval (evald eval run) or suite (evald suite run)
#   CONFIG        the eval or suite YAML
#   DATA_DIR      where `eval run` keeps scores (cache it between builds to compare with)
#   JUNIT         the JUnit XML report's path
#   ARGS          extra arguments for the command, split on whitespace
#   COMPARE       with COMMAND=eval: `previous` or a run id to compare the run with; empty: none
#   COMPARE_ARGS  gates for the comparison, e.g. `--fail-on-regression --significance`
#   EVALD_CI_DIR      where the reports go (default: $RUNNER_TEMP, else a new temp directory)
#   EVALD_CI_LINK     a link to the CI run, appended to the report (optional)
#   EVALD_CI_OUTPUT   a file to append `key=value` outputs to (GitHub: $GITHUB_OUTPUT)
#   EVALD_CI_SUMMARY  a file to append the report to (GitHub: $GITHUB_STEP_SUMMARY)
#
# It writes $EVALD_CI_DIR/evald-comment.md (the report) and $EVALD_CI_DIR/evald-exit-code (the
# verdict: 0 passed, 1 a gate failed, 2 could not run), and always exits 0 itself, so a comment
# step can still run on a failed gate; the job then fails on the recorded verdict. Needs bash;
# jq to read the run id for a comparison.
set -uo pipefail

COMMAND=${COMMAND:-eval}
DATA_DIR=${DATA_DIR:-.evald-data}
JUNIT=${JUNIT:-evald-junit.xml}
ARGS=${ARGS:-}
COMPARE=${COMPARE:-}
COMPARE_ARGS=${COMPARE_ARGS:-}
dir=${EVALD_CI_DIR:-${RUNNER_TEMP:-}}
[ -n "$dir" ] || dir=$(mktemp -d)
mkdir -p "$dir"

out="$dir/evald-output.txt"
run_json="$dir/evald-report.json"
run_md="$dir/evald-report.md"
cmp_json="$dir/evald-compare.json"
cmp_md="$dir/evald-compare.md"
body="$dir/evald-comment.md"
rm -f "$out" "$run_json" "$run_md" "$cmp_json" "$cmp_md" "$body"
: >"$out"

code=0
cmd=()
if [ -z "${CONFIG:-}" ]; then
  echo "evald-ci: CONFIG is not set (the eval or suite YAML)" | tee -a "$out"
  code=2
else
  case "$COMMAND" in
    eval) cmd=(evald eval run --config "$CONFIG" --data-dir "$DATA_DIR" --junit "$JUNIT" --report-json "$run_json" --report-markdown "$run_md") ;;
    suite) cmd=(evald suite run --config "$CONFIG" --junit "$JUNIT") ;;
    *) echo "evald-ci: command must be eval or suite, not '$COMMAND'" | tee -a "$out"; code=2 ;;
  esac
fi
if [ ${#cmd[@]} -gt 0 ]; then
  # Extra arguments split on whitespace, deliberately (no eval, no globbing).
  set -f
  # shellcheck disable=SC2206
  extra=($ARGS)
  set +f
  # `${extra[@]+...}`: Bash 3.2 (macOS runners) calls an empty array unbound under set -u.
  "${cmd[@]}" ${extra[@]+"${extra[@]}"} 2>&1 | tee "$out"
  code=${PIPESTATUS[0]}
fi

run_id=
if [ -s "$run_json" ] && command -v jq >/dev/null 2>&1; then
  run_id=$(jq -r '.run_id // empty' "$run_json")
fi
if [ -n "$COMPARE" ]; then
  if [ "$COMMAND" != eval ]; then
    echo "evald-ci: compare needs COMMAND=eval" | tee -a "$out"
    code=2
  elif [ -z "$run_id" ]; then
    # A comparison was asked for and cannot run. After a failed eval the job fails anyway; after
    # one that passed, the requested gate must not be skipped quietly, so it could not run (2).
    if ! command -v jq >/dev/null 2>&1; then
      echo "evald-ci: the comparison needs jq on the runner to read the run id; it did not run" | tee -a "$out"
    else
      echo "evald-ci: no run id in the eval's report; the comparison did not run" | tee -a "$out"
    fi
    [ "$code" -eq 0 ] && code=2
  else
    set -f
    # shellcheck disable=SC2206
    gates=($COMPARE_ARGS)
    set +f
    evald eval compare "$COMPARE" "$run_id" --data-dir "$DATA_DIR" --report-json "$cmp_json" --report-markdown "$cmp_md" ${gates[@]+"${gates[@]}"} 2>&1 | tee -a "$out"
    ccode=${PIPESTATUS[0]}
    # The worse of the two: could not run (2), then a failed gate (1), then passed.
    [ "$ccode" -gt 2 ] && ccode=2
    [ "$ccode" -gt "$code" ] && code=$ccode
  fi
fi
[ "$code" -gt 2 ] && code=2

# A comment holds at most 65,536 characters (GitHub's limit; a GitLab note allows more). Each
# report is cut to 60,000 bytes, so a comparison and a run together can pass it.
MAX_BODY=64000

size() { wc -c <"$1" | tr -d ' '; }

# The shortest run of backticks that no line of the file $1 can close: a fence for raw output.
fence_for() {
  local longest
  longest=$(grep -o '`*' "$1" 2>/dev/null | awk '{ if (length($0) > m) m = length($0) } END { print m + 0 }')
  [ "$longest" -lt 3 ] && longest=2
  printf "%$((longest + 1))s" '' | tr ' ' '`'
}

# The last of the command's output, fenced so nothing in it renders as Markdown.
output_tail() {
  tail -n "$1" "$out" | tail -c 16000 >"$dir/evald-tail.txt"
  local fence
  fence=$(fence_for "$dir/evald-tail.txt")
  echo "${fence}text"
  cat "$dir/evald-tail.txt"
  echo
  echo "$fence"
}

run_section() {
  if [ -s "$run_md" ]; then
    cat "$run_md"
  else
    echo '<!-- evald-report -->'
    case "$code" in
      0) echo "### evald $COMMAND: ✅ passed" ;;
      1) echo "### evald $COMMAND: ❌ the gate failed" ;;
      *) echo "### evald $COMMAND: could not run (exit $code)" ;;
    esac
    echo
    output_tail 100
  fi
}

ci_link() {
  if [ -n "${EVALD_CI_LINK:-}" ]; then
    echo
    echo "[The CI run]($EVALD_CI_LINK)"
  fi
}

# The report: the comparison first (what a reviewer reads), then the run. Both start with
# evald's marker, so the first line is the marker either way.
{
  if [ -s "$cmp_md" ]; then cat "$cmp_md"; echo; fi
  run_section
  ci_link
} >"$body"
run_dropped=
if [ "$(size "$body")" -gt "$MAX_BODY" ] && [ -s "$cmp_md" ]; then
  # Both do not fit: the comparison stays, and the run's report goes where the job keeps it
  # (the job summary on GitHub, the `evald-report.md` artifact on GitLab).
  run_dropped=1
  {
    cat "$cmp_md"
    echo
    echo "_The run's own report does not fit in this comment too: see the job's summary, or its \`evald-report.md\` artifact._"
    ci_link
  } >"$body"
fi
if [ "$(size "$body")" -gt "$MAX_BODY" ]; then
  # Never expected (each report is bounded); cut at a line rather than have the forge refuse it.
  head -c "$MAX_BODY" "$body" | sed '$d' >"$body.cut"
  printf '\n\n… cut to fit a comment; the full report is among the job'"'"'s files.\n' >>"$body.cut"
  mv "$body.cut" "$body"
fi
echo "$code" >"$dir/evald-exit-code"

if [ -n "${EVALD_CI_OUTPUT:-}" ]; then
  report_json=
  if [ -s "$cmp_json" ]; then report_json=$cmp_json; elif [ -s "$run_json" ]; then report_json=$run_json; fi
  {
    echo "exit-code=$code"
    echo "run-id=$run_id"
    echo "report-json=$report_json"
    echo "report-markdown=$body"
  } >>"$EVALD_CI_OUTPUT"
fi
if [ -n "${EVALD_CI_SUMMARY:-}" ]; then
  {
    cat "$body"
    if [ -n "$run_dropped" ]; then
      echo
      run_section
    fi
    echo
    echo '<details><summary>evald output</summary>'
    echo
    output_tail 200
    echo '</details>'
  } >>"$EVALD_CI_SUMMARY"
fi
exit 0
