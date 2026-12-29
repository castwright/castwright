#!/usr/bin/env bash
# Test announce-discord.sh with stand-ins for curl and gh, so it needs no
# webhook, no secrets and no network.
#
#   scripts/release/test-announce-discord.sh
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

fail() { echo "FAIL: $*" >&2; exit 1; }

mkdir "$work/bin"

# curl: logs its arguments and stdin, keeps the message, answers $STATUS.
cat > "$work/bin/curl" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$WORK/args"
cat >> "$WORK/stdin"
while [ $# -gt 0 ]; do
  case "$1" in
    --output) out="$2"; shift ;;
    --data-binary) cp "${2#@}" "$WORK/sent.json"; shift ;;
  esac
  shift
done
[ "$STATUS" != timeout ] || exit 28
echo '{"message":"Unknown Webhook","token":"sekrit-token"}' > "$out"
printf '%s' "$STATUS"
STUB
cat > "$work/bin/gh" <<'STUB'
#!/usr/bin/env bash
echo "$*" >> "$WORK/gh"
if [ "$1" = api ]; then
  # An earlier attempt's jobs: "$WORK/announced" names the attempt that posted.
  attempt="$(sed -E 's#.*/attempts/([0-9]+)/jobs.*#\1#' <<<"$2")"
  if [ "$attempt" = "$(cat "$WORK/announced" 2>/dev/null)" ]; then
    echo 1
  fi
  exit 0
fi
cat "$WORK/release.json"
STUB
chmod +x "$work/bin/"*

# release <draft> <prerelease> <notes>
release() {
  jq -n --argjson draft "$1" --argjson pre "$2" --arg body "$3" \
    '{body: $body, url: "https://example.test/v1.2.3", isDraft: $draft, isPrerelease: $pre}' > "$work/release.json"
}

# run <webhook> <http status> <features only> <args...>: sets $rc and $log.
# ATTEMPT is the run's attempt (default 1), NOTE the post's extra line.
run() {
  local webhook="$1" status="$2" only="$3"
  shift 3
  rm -f "$work/args" "$work/stdin" "$work/sent.json" "$work/gh"
  rc=0
  log="$(env -i PATH="$work/bin:$PATH" WORK="$work" STATUS="$status" ANNOUNCE_NAME=Thing \
    ANNOUNCE_FEATURES_ONLY="$only" DISCORD_RELEASES_WEBHOOK="$webhook" \
    GH_REPO=o/r GITHUB_RUN_ID=77 GITHUB_RUN_ATTEMPT="${ATTEMPT:-1}" ANNOUNCE_NOTE="${NOTE:-}" \
    "$here/announce-discord.sh" "$@" 2>&1)" || rc=$?
  ! grep -q sekrit <<<"$log" || fail "printed the webhook's secret: $log"
  if [ -e "$work/args" ] && grep -q sekrit "$work/args"; then
    fail "put the webhook's secret in curl's arguments"
  fi
}

desc() { jq -r '.embeds[0].description' "$work/sent.json"; }

hook="https://discord.com/api/webhooks/123/sekrit-token"
# shellcheck disable=SC2016 # backticks are part of the notes
both='## [1.2.3](https://example.test/compare) (2026-01-01)


### Features

* **ui:** show @everyone a "bigger" window ([#5](https://example.test/5)) ([3bd01ce](https://example.test/c/3bd01ce))
* another thing ([abcdef1](https://example.test/c/abcdef1))


### Bug Fixes

* stop guessing ([0a1b2c3](https://example.test/c/0a1b2c3))

### Packages
- `thing_1.2.3_amd64.deb`: the package.'
fixes='## [1.2.4](https://example.test/compare) (2026-01-02)


### Bug Fixes

* **api:** stop guessing ([0a1b2c3](https://example.test/c/0a1b2c3))'

release false false "$both"
run "" 200 1 post v1.2.3
[ "$rc" -eq 0 ] || fail "no webhook: exited $rc: $log"
[ ! -e "$work/args" ] || fail "no webhook: called Discord"
echo "ok: no webhook set -> skips"

run "https://example.test/sekrit" 200 1 post v1.2.3
[ "$rc" -ne 0 ] || fail "wrong address: should have failed"
[ ! -e "$work/args" ] || fail "wrong address: called it"
echo "ok: an address that isn't a Discord webhook -> refused"

run "$hook" 200 1 post v1.2.3
[ "$rc" -eq 0 ] || fail "post: exited $rc: $log"
grep -qxF "url = \"$hook?wait=true\"" "$work/stdin" || fail "post: wrong address"
[ "$(jq -r '.embeds[0].title' "$work/sent.json")" = "Thing v1.2.3" ] || fail "post: wrong title"
[ "$(jq -c .allowed_mentions "$work/sent.json")" = '{"parse":[]}' ] || fail "post: could ping people"
want='**New**
• show @everyone a "bigger" window ([#5](https://example.test/5))
• another thing

[Release notes and downloads](https://example.test/v1.2.3)'
[ "$(desc)" = "$want" ] || fail "post: wrong text: $(desc)"
echo "ok: features -> title, the feature lines only, link, no pings"

release false false "$fixes"
run "$hook" 200 1 post v1.2.4
[ "$rc" -eq 0 ] || fail "fix-only, features only: exited $rc: $log"
[ ! -e "$work/args" ] || fail "fix-only, features only: announced it"
grep -q "no new features" <<<"$log" || fail "fix-only, features only: didn't say why: $log"
echo "ok: features only, a fix-only release -> not announced"

run "$hook" 200 "" post v1.2.4
[ "$rc" -eq 0 ] || fail "fix-only: exited $rc: $log"
want='**Fixes**
• stop guessing

[Release notes and downloads](https://example.test/v1.2.3)'
[ "$(desc)" = "$want" ] || fail "fix-only: wrong text: $(desc)"
echo "ok: every release, a fix-only one -> the fix lines"

release false false "$both"
NOTE="The macOS package isn't on this release yet." run "$hook" 200 1 post v1.2.3
[ "$rc" -eq 0 ] || fail "note: exited $rc: $log"
want='**New**
• show @everyone a "bigger" window ([#5](https://example.test/5))
• another thing

The macOS package isn'"'"'t on this release yet.
[Release notes and downloads](https://example.test/v1.2.3)'
[ "$(desc)" = "$want" ] || fail "note: wrong text: $(desc)"
echo "ok: a note -> one line just above the link"

release false false "$(printf '### Features\n\n'; for i in $(seq 200); do echo "* change number $i"; done)"
run "$hook" 200 1 post v1.2.3
[ "$rc" -eq 0 ] || fail "long notes: exited $rc: $log"
[ "$(jq '.embeds[0].description | length' "$work/sent.json")" -lt 4096 ] || fail "long notes: over Discord's limit"
jq -e '.embeds[0].description | endswith("…\n\n[Release notes and downloads](https://example.test/v1.2.3)")' "$work/sent.json" > /dev/null ||
  fail "long notes: lost the link"
echo "ok: very long notes -> cut, link kept"

for kind in "true false" "false true"; do
  # shellcheck disable=SC2086 # two words on purpose
  release $kind "$both"
  run "$hook" 200 "" post v1.2.3
  [ "$rc" -eq 0 ] || fail "draft/pre-release: exited $rc: $log"
  [ ! -e "$work/args" ] || fail "draft/pre-release: announced it"
done
echo "ok: a draft or a pre-release -> not announced"

release false false "$both"
run "$hook" 404 "" post v1.2.3
[ "$rc" -ne 0 ] || fail "refused: should have failed"
grep -q "HTTP 404): Unknown Webhook" <<<"$log" || fail "refused: unexpected error: $log"
echo "ok: Discord refuses -> fails and says why"

run "$hook" timeout "" post v1.2.3
[ "$rc" -ne 0 ] || fail "timeout: should have failed"
[ "$(wc -l < "$work/args")" -eq 1 ] || fail "timeout: tried again"
grep -q "Look in the channel" <<<"$log" || fail "timeout: unexpected error: $log"
echo "ok: Discord doesn't answer -> fails, no second try"

release false false "$both"
echo 1 > "$work/announced"
ATTEMPT=3 run "$hook" 200 "" post v1.2.3
[ "$rc" -eq 0 ] || fail "re-run, posted before: exited $rc: $log"
[ ! -e "$work/args" ] || fail "re-run, posted before: announced it again"
grep -q "Attempt 1 of this run already announced" <<<"$log" || fail "re-run: didn't say why: $log"
rm "$work/announced"
ATTEMPT=2 run "$hook" 200 "" post v1.2.3
[ "$rc" -eq 0 ] || fail "re-run, not posted before: exited $rc: $log"
[ -e "$work/sent.json" ] || fail "re-run, not posted before: didn't announce"
echo "ok: a re-run -> announces only if no earlier attempt did"

run "$hook" 200 "" check
[ "$rc" -eq 0 ] || fail "check: exited $rc: $log"
[ ! -e "$work/sent.json" ] || fail "check: posted something"
[ ! -e "$work/gh" ] || fail "check: read a release"
run "$hook" 404 "" check
[ "$rc" -ne 0 ] || fail "check, dead webhook: should have failed"
echo "ok: check -> says if the webhook works, posts nothing"

echo "All Discord announcement checks passed."
