#!/usr/bin/env bash
# test-release-plan.sh: offline fault-injection fixtures for .github/release/plan.sh.
#
# Runs the actual planner (which sources the actual .github/release/lib.sh) against a mock
# `gh` placed first on PATH. The mock fails every request it does not recognise, and no
# network or publish operation is reachable: the planner only ever calls `gh api`, and the
# mock answers from fixed fixtures. Each case asserts the exit status and that a failed plan
# appends nothing to $GITHUB_OUTPUT.
set -uo pipefail

repo_root=$(cd "$(dirname "$0")/.." && pwd)
planner="$repo_root/.github/release/plan.sh"
work=$(mktemp -d "${TMPDIR:-/tmp}/baku-release-plan-test.XXXXXX") || exit 1
trap 'rm -rf "$work"' EXIT

mkdir -p "$work/bin" "$work/proj"
cat > "$work/proj/Cargo.toml" <<'EOF'
[workspace.package]
version = "0.6.1"
EOF

# Mock gh: $2 is always the api endpoint (gh api <endpoint> [options...]).
cat > "$work/bin/gh" <<'MOCK'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${MOCK_LOG:?}"
endpoint="${2:-}"
case "$endpoint" in
  repos/*/git/matching-refs/tags/v)
    case "${MOCK_MODE:?}" in
      http401) echo "gh: HTTP 401: Bad credentials" >&2; exit 1 ;;
      http429) echo "gh: HTTP 429: API rate limit exceeded" >&2; exit 1 ;;
      http503) echo "gh: HTTP 503: Service Unavailable" >&2; exit 1 ;;
      partial) printf 'refs/tags/v1.2.3\n'; echo "gh: HTTP 503: Service Unavailable" >&2; exit 1 ;;
      empty|invalid-channel) exit 0 ;;
      unordered) printf 'refs/tags/v1.2.3\nrefs/tags/v1.10.0\nrefs/tags/v1.9.9\nrefs/tags/v0.99.99\n' ;;
      prerelease) printf 'refs/tags/v2.0.0-rc.1\nrefs/tags/v1.5.0-beta.2\nrefs/tags/v1.0\n' ;;
      collision|stable-at-sha) printf 'refs/tags/v1.2.3\n' ;;
      *) echo "mock gh: unhandled list mode ${MOCK_MODE}" >&2; exit 99 ;;
    esac
    ;;
  repos/*/git/matching-refs/tags/*)
    case "${MOCK_MODE:?}" in
      collision|stable-at-sha) echo 1 ;;
      empty|unordered|prerelease) echo 0 ;;
      *) echo "mock gh: unexpected exact-tag lookup in mode ${MOCK_MODE}" >&2; exit 99 ;;
    esac
    ;;
  repos/*/commits/*)
    case "${MOCK_MODE:?}" in
      collision) echo "1111111111111111111111111111111111111111" ;;
      stable-at-sha) echo "${MOCK_COMMIT_SHA:?}" ;;
      *) echo "mock gh: unexpected commit lookup in mode ${MOCK_MODE}" >&2; exit 99 ;;
    esac
    ;;
  *) echo "mock gh: unexpected request: $*" >&2; exit 99 ;;
esac
MOCK
chmod +x "$work/bin/gh"

sha="2222222222222222222222222222222222222222"
passed=0
failed=0

# run_case <name> <mode> <expect-ok|expect-fail> <expected-tag-or-""> [extra env KEY=VAL ...]
run_case() {
  local name="$1" mode="$2" verdict="$3" want_tag="$4"; shift 4
  local out="$work/$name.out" summary="$work/$name.summary" log="$work/$name.mocklog"
  : > "$out"; : > "$summary"; : > "$log"
  local rc=0
  (
    cd "$work/proj" || exit 97
    env -i PATH="$work/bin:/usr/bin:/bin" HOME="$work" \
      MOCK_MODE="$mode" MOCK_LOG="$log" MOCK_COMMIT_SHA="$sha" \
      EVENT=workflow_dispatch REF_TYPE=branch REF_NAME=dev CHANNEL=stable BUMP=patch \
      SHA="$sha" GITHUB_SHA="$sha" GITHUB_REPOSITORY=owner/repo \
      GITHUB_RUN_NUMBER=7 GITHUB_RUN_ATTEMPT=1 GH_TOKEN=dummy \
      GITHUB_OUTPUT="$out" GITHUB_STEP_SUMMARY="$summary" \
      "$@" \
      bash "$planner" > "$work/$name.stdout" 2> "$work/$name.stderr"
  ) || rc=$?
  local ok=1 why=""
  if [ "$verdict" = expect-ok ] && [ "$rc" -ne 0 ]; then ok=0; why="exit $rc, wanted success"; fi
  if [ "$verdict" = expect-fail ] && [ "$rc" -eq 0 ]; then ok=0; why="exit 0, wanted failure"; fi
  if [ "$verdict" = expect-fail ] && [ -s "$out" ]; then ok=0; why="GITHUB_OUTPUT not empty on failure: $(cat "$out")"; fi
  if [ -n "$want_tag" ] && ! grep -Fx "tag=$want_tag" "$out" > /dev/null; then
    ok=0; why="output missing tag=$want_tag (got: $(tr '\n' ' ' < "$out"))"
  fi
  if [ "$ok" -eq 1 ]; then
    passed=$((passed + 1)); printf 'ok   %s\n' "$name"
  else
    failed=$((failed + 1))
    printf 'FAIL %s: %s\n' "$name" "$why"
    sed 's/^/     stderr: /' "$work/$name.stderr"
    sed 's/^/     mock:   /' "$log"
  fi
}

run_case http401 http401 expect-fail ""
run_case http429 http429 expect-fail ""
run_case http503 http503 expect-fail ""
run_case partial-then-fail partial expect-fail ""
run_case empty-list-fallback empty expect-ok "v0.6.1"
run_case unordered-stable unordered expect-ok "v1.10.1"
run_case prerelease-only prerelease expect-ok "v0.6.1"
run_case exact-tag-collision collision expect-fail ""
run_case stable-tag-at-sha stable-at-sha expect-ok "v1.2.4"
run_case invalid-channel invalid-channel expect-fail "" CHANNEL=bogus
run_case invalid-ref empty expect-fail "" REF_NAME=main
run_case mismatched-sha empty expect-fail "" GITHUB_SHA="3333333333333333333333333333333333333333"

printf '%d passed, %d failed\n' "$passed" "$failed"
[ "$failed" -eq 0 ]
