#!/usr/bin/env bash
# Post evald's report as ONE comment on a pull request (GitHub) or merge request (GitLab), and
# edit that same comment on every re-run instead of adding another.
#
#   pr-comment.sh github <report.md>    # GITHUB_TOKEN, GITHUB_REPOSITORY, GITHUB_EVENT_PATH
#   pr-comment.sh gitlab <report.md>    # EVALD_GITLAB_TOKEN, CI_API_V4_URL, CI_PROJECT_ID,
#                                       # CI_MERGE_REQUEST_IID
#
# The report is what `evald eval run|compare --report-markdown` wrote. Its first line is the
# marker below, which is how the script finds its own comment on a re-run: the first comment on
# the PR whose first line is the marker AND that the token's own identity wrote. A comment by
# anyone else is never adopted or edited, marker or not. This is the only step that talks to the
# forge; evald itself stays offline, and the token is used for nothing else. Outside a pull or
# merge request it does nothing and exits 0.
#
# Optional:
#   EVALD_COMMENT_KEY     one comment per key: `<!-- evald-report:KEY -->` (letters, digits, `.`,
#                         `_`, `-`), for a workflow with several evald jobs (a matrix, an eval and a
#                         suite) that would otherwise share one comment
#   EVALD_COMMENT_AUTHOR  the login (GitHub) or username (GitLab) the token posts as, when the
#                         forge will not say: GitHub's Actions token cannot read GET /user, and is
#                         taken to be github-actions[bot]; a GitHub App's token posts as
#                         <app-slug>[bot]
#
# Needs bash, curl and jq (all three are on GitHub's hosted runners). Exit 0 when the comment was
# posted or edited (or there was nothing to comment on), non-zero when the forge refused.
set -euo pipefail

MARKER='<!-- evald-report -->'
PER_PAGE=100
KEY=${EVALD_COMMENT_KEY:-}

die() {
  echo "pr-comment: $*" >&2
  exit 2
}

[ $# -eq 2 ] || die "usage: pr-comment.sh <github|gitlab> <report.md>"
platform=$1
report=$2
[ -r "$report" ] || die "cannot read the report $report"
for tool in curl jq; do
  command -v "$tool" >/dev/null 2>&1 || die "needs $tool on the runner"
done
if [ -n "$KEY" ]; then
  case "$KEY" in
    *[!A-Za-z0-9._-]*) die "EVALD_COMMENT_KEY may hold letters, digits, '.', '_' and '-' only" ;;
  esac
  [ "${#KEY}" -le 64 ] || die "EVALD_COMMENT_KEY is at most 64 characters"
  line="<!-- evald-report:$KEY -->"
else
  line=$MARKER
fi

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# The token goes in a header file, not on curl's command line where `ps` would show it.
umask 077
headers="$work/headers"
body="$work/body.md"
# The body's first line is this comment's marker line: the report's own marker is replaced, or
# the marker line is added above a report without one.
first=
IFS= read -r first <"$report" || true
if [ "$first" = "$MARKER" ]; then
  { echo "$line"; tail -n +2 "$report"; } >"$body"
else
  { echo "$line"; cat "$report"; } >"$body"
fi

# A GET of one page of comments; prints the response body.
get() {
  curl -fsS -H @"$headers" "$1"
}

# The id of the first comment in a JSON page that is ours: its first line is the marker line,
# and $1 (a jq expression over the comment) says the token's identity wrote it.
mine() {
  jq -r --arg m "$line" "[.[] | select(((.body // \"\") | split(\"\\n\")[0] | rtrimstr(\"\\r\")) == \$m and ($1))][0].id // empty"
}

case "$platform" in
github)
  : "${GITHUB_TOKEN:?pr-comment: GITHUB_TOKEN is not set (the github-token input)}"
  : "${GITHUB_REPOSITORY:?pr-comment: GITHUB_REPOSITORY is not set}"
  api=${GITHUB_API_URL:-https://api.github.com}
  pr=${EVALD_PR_NUMBER:-}
  if [ -z "$pr" ] && [ -n "${GITHUB_EVENT_PATH:-}" ] && [ -r "$GITHUB_EVENT_PATH" ]; then
    pr=$(jq -r '.pull_request.number // .issue.number // empty' "$GITHUB_EVENT_PATH")
  fi
  if [ -z "$pr" ]; then
    echo "pr-comment: not a pull request; no comment posted"
    exit 0
  fi
  {
    echo "Authorization: Bearer $GITHUB_TOKEN"
    echo "Accept: application/vnd.github+json"
    echo "X-GitHub-Api-Version: 2022-11-28"
  } >"$headers"
  # Who the token posts as: given, else what GET /user says (a personal token), else the Actions
  # token's bot, which cannot read GET /user.
  author=${EVALD_COMMENT_AUTHOR:-}
  if [ -z "$author" ]; then
    author=$(get "$api/user" 2>/dev/null | jq -r '.login // empty' 2>/dev/null || true)
  fi
  [ -n "$author" ] || author='github-actions[bot]'
  ours=".user.login == $(jq -n --arg a "$author" '$a')"
  id=
  page=1
  while :; do
    get "$api/repos/$GITHUB_REPOSITORY/issues/$pr/comments?per_page=$PER_PAGE&page=$page" >"$work/page.json"
    id=$(mine "$ours" <"$work/page.json")
    [ -n "$id" ] && break
    [ "$(jq length "$work/page.json")" -lt "$PER_PAGE" ] && break
    page=$((page + 1))
  done
  jq -Rs '{body: .}' <"$body" >"$work/payload.json"
  if [ -n "$id" ]; then
    curl -fsS -o /dev/null -X PATCH -H @"$headers" -H 'Content-Type: application/json' \
      --data-binary @"$work/payload.json" "$api/repos/$GITHUB_REPOSITORY/issues/comments/$id"
    echo "pr-comment: edited comment $id on #$pr"
  else
    curl -fsS -o /dev/null -X POST -H @"$headers" -H 'Content-Type: application/json' \
      --data-binary @"$work/payload.json" "$api/repos/$GITHUB_REPOSITORY/issues/$pr/comments"
    echo "pr-comment: posted a comment on #$pr"
  fi
  ;;
gitlab)
  : "${EVALD_GITLAB_TOKEN:?pr-comment: EVALD_GITLAB_TOKEN is not set (a project access token with api scope)}"
  : "${CI_API_V4_URL:?pr-comment: CI_API_V4_URL is not set}"
  : "${CI_PROJECT_ID:?pr-comment: CI_PROJECT_ID is not set}"
  mr=${CI_MERGE_REQUEST_IID:-}
  if [ -z "$mr" ]; then
    echo "pr-comment: not a merge request pipeline; no note posted"
    exit 0
  fi
  echo "PRIVATE-TOKEN: $EVALD_GITLAB_TOKEN" >"$headers"
  notes="$CI_API_V4_URL/projects/$CI_PROJECT_ID/merge_requests/$mr/notes"
  # Who the token posts as: its user id from GET /user, else the username given.
  uid=$(get "$CI_API_V4_URL/user" 2>/dev/null | jq -r '.id // empty' 2>/dev/null || true)
  case "$uid" in *[!0-9]*) uid= ;; esac # it goes into the jq filter below: digits only
  if [ -n "$uid" ]; then
    ours=".author.id == $uid"
  elif [ -n "${EVALD_COMMENT_AUTHOR:-}" ]; then
    ours=".author.username == $(jq -n --arg a "$EVALD_COMMENT_AUTHOR" '$a')"
  else
    die "cannot tell which notes are ours: GET /user failed for EVALD_GITLAB_TOKEN; set EVALD_COMMENT_AUTHOR to the username it posts as"
  fi
  id=
  page=1
  while :; do
    get "$notes?per_page=$PER_PAGE&page=$page&sort=asc&order_by=created_at" >"$work/page.json"
    id=$(mine "$ours" <"$work/page.json")
    [ -n "$id" ] && break
    [ "$(jq length "$work/page.json")" -lt "$PER_PAGE" ] && break
    page=$((page + 1))
  done
  if [ -n "$id" ]; then
    curl -fsS -o /dev/null -X PUT -H @"$headers" --data-urlencode "body@$body" "$notes/$id"
    echo "pr-comment: edited note $id on !$mr"
  else
    curl -fsS -o /dev/null -X POST -H @"$headers" --data-urlencode "body@$body" "$notes"
    echo "pr-comment: posted a note on !$mr"
  fi
  ;;
*)
  die "the platform is github or gitlab, not '$platform'"
  ;;
esac
