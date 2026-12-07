#!/usr/bin/env bash
# The monorepo CI's test step for this module (.github/workflows/rust.yml runs it when present):
# the default build's suite, then the judge and webhook features' own tests, which only those
# builds compile (the HTTP client and the tests that drive it against a loopback server).
#
# Each feature pass builds its own copy of the crate's tests (other features, other hashes), so
# the previous pass's test binaries are never used again. They are removed before the next pass:
# the default pass alone leaves about 9 GiB of them at the dev profile (most link DataFusion),
# and three passes kept side by side come within a few hundred MiB of a standard runner's disk.
# There, `evald serve`'s disk floor (256 MiB free) refuses every span with a 503, which is how the
# webhook pass's monitors tests failed. `cargo clean -p` keeps the dependencies, so nothing else
# is rebuilt. The free space after each pass is printed, whether the pass passed or failed, so a
# full disk is never a guess again.
#
# By 2026-11 the default pass alone came within a few hundred MiB of a standard runner's disk:
# 528 MiB free after it on main's scheduled run of 2026-11-28, 345 MiB on PR 2067's, where `ld`
# died twice with SIGBUS (signal 7) writing a test binary to the full disk. So on a GitHub-hosted
# runner, before anything is built here, the toolchains its image preinstalls and this module
# never uses are deleted: .NET, the Android SDK, GHC and CodeQL, usually well over 10 GiB. Only
# there: the runner is thrown away after the job, and a developer's machine is never touched.
# Nothing is ever asked for (`sudo -n`), and a path the image does not have is skipped.
set -euo pipefail
disk() { echo "ci-test: $(df -h --output=avail . | tail -1 | tr -d ' ') free after $1"; }
# Runs one pass, reports the free space either way, and keeps the pass's exit status.
pass() {
  local label=$1 status=0
  shift
  "$@" || status=$?
  disk "$label"
  return "$status"
}
if [ "${GITHUB_ACTIONS:-}" = "true" ] && [ "${RUNNER_ENVIRONMENT:-}" = "github-hosted" ]; then
  disk "the build step"
  for unused in /usr/share/dotnet /usr/local/lib/android /opt/ghc /usr/local/.ghcup \
    /opt/hostedtoolcache/CodeQL; do
    if [ -d "$unused" ]; then
      sudo -n rm -rf "$unused" || echo "ci-test: could not remove $unused; going on"
    fi
  done
  disk "removing the runner's unused toolchains"
fi
pass "the default pass" cargo test --verbose -p evald
cargo clean -p evald
pass "the judge pass" cargo test --verbose --features judge --lib --test judge_endpoints --test egress --test replay
cargo clean -p evald
pass "the webhook pass" cargo test --verbose --features webhook --lib --test monitors
