#!/usr/bin/env bash
# Announce a published release in Discord, or check that the webhook works
# without posting anything. After Burnwright's (IamMrCupp/burnwright#252).
#
#   scripts/release/announce-discord.sh post v1.2.3
#   scripts/release/announce-discord.sh check
#
# ANNOUNCE_NAME is the project's name in the post's title ("Castwright v1.2.3").
# ANNOUNCE_FEATURES_ONLY=1 posts only releases whose notes have new features,
# for the repos that release several times a day; a fix-only release is left
# out. Either way the post is short: the name and version, the feature lines
# (the fix lines when there are no features), and the link. ANNOUNCE_NOTE, if
# set, is one more line just above the link ("The macOS package isn't on this
# release yet.").
#
# DISCORD_RELEASES_WEBHOOK is the webhook's address. Unset means there's
# nothing to announce to (forks), and that's not an error. The address is a
# secret: anyone who has it can post. So it goes to curl on stdin, never in
# its arguments, and nothing here prints it.
#
# `post` reads the release with gh, so it needs GH_TOKEN and GH_REPO. It
# doesn't retry: a timeout can hide a post that worked, and two announcements
# are worse than a failed job you can run again. For the same reason, on a
# re-run (GITHUB_RUN_ATTEMPT above 1) it posts nothing if an earlier attempt's
# "Announce on Discord" job succeeded: re-running a failed build re-runs the
# jobs after it, this one included.
set -euo pipefail

die() { echo "::error::$*" >&2; exit 1; }

mode="${1:-}"
tag="${2:-}"
case "$mode" in
  post) [ -n "$tag" ] || die "usage: $0 post <tag>" ;;
  check) ;;
  *) die "usage: $0 post <tag> | check" ;;
esac

webhook="${DISCORD_RELEASES_WEBHOOK:-}"
if [ -z "$webhook" ]; then
  echo "::notice::DISCORD_RELEASES_WEBHOOK isn't set, so nothing goes to Discord."
  exit 0
fi
[[ "$webhook" =~ ^https://(discord|discordapp)\.com/api/webhooks/[0-9]+/[A-Za-z0-9_-]+$ ]] ||
  die "DISCORD_RELEASES_WEBHOOK isn't a Discord webhook address."

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT

# call <query> <curl args...>: prints the HTTP status, leaves the answer in
# $work/answer.
call() {
  local query="$1"
  shift
  printf 'url = "%s%s"\n' "$webhook" "$query" |
    curl --config - --silent --show-error --max-time 30 \
      --output "$work/answer" --write-out '%{http_code}' "$@"
}

if [ "$mode" = check ]; then
  # Discord answers with the webhook's details, address included. Don't print it.
  status="$(call "")" || die "Couldn't reach Discord."
  [ "$status" = 200 ] || die "Discord doesn't know this webhook (HTTP $status)."
  echo "The Discord webhook works. Nothing was posted."
  exit 0
fi

name="${ANNOUNCE_NAME:-}"
[ -n "$name" ] || die "ANNOUNCE_NAME isn't set."

attempt="${GITHUB_RUN_ATTEMPT:-1}"
if [ "$attempt" -gt 1 ]; then
  for ((a = 1; a < attempt; a++)); do
    # Can't tell whether it posted: don't risk posting twice.
    done_before="$(gh api "repos/$GH_REPO/actions/runs/$GITHUB_RUN_ID/attempts/$a/jobs" --paginate \
      --jq '.jobs[] | select((.name | endswith("Announce on Discord")) and .conclusion == "success") | .id')" ||
      die "Couldn't read attempt $a's jobs, so it isn't announced again. Look in the channel."
    if [ -n "$done_before" ]; then
      echo "::notice::Attempt $a of this run already announced $tag, so it isn't announced again."
      exit 0
    fi
  done
fi

gh release view "$tag" --json body,url,isDraft,isPrerelease > "$work/release.json"
if [ "$(jq '.isDraft or .isPrerelease' "$work/release.json")" = true ]; then
  echo "::notice::$tag is a draft or a pre-release, so it isn't announced."
  exit 0
fi

# section <heading>: that "### <heading>" section's lines of release-please's
# notes, made to read well in Discord: bullets, no scopes, no commit links.
section() {
  jq -r .body "$work/release.json" | tr -d '\r' |
    awk -v want="### $1" '/^##/ { on = ($0 == want); next } on && /^\* / { print }' |
    sed -E -e 's/^\* (\*\*[^*]+:\*\* )?/• /' -e 's/ \(\[[0-9a-f]{7,40}\]\([^)]*\)\)//g'
}

section Features > "$work/lines"
heading=New
if [ ! -s "$work/lines" ]; then
  if [ "${ANNOUNCE_FEATURES_ONLY:-}" = 1 ]; then
    echo "::notice::$tag has no new features, so it isn't announced."
    exit 0
  fi
  section "Bug Fixes" > "$work/lines"
  heading=Fixes
fi
# Cut between lines if it's long; Discord allows 4096 in a description.
# Reads to the end rather than stopping early, so nothing upstream can die on a
# closed pipe.
awk '{ size += length($0) + 1; if (size > 1500) { if (!cut) print "…"; cut = 1; next } print }' "$work/lines" > "$work/notes"

jq -n --arg title "$name $tag" --arg heading "$heading" --rawfile notes "$work/notes" \
  --arg note "${ANNOUNCE_NOTE:-}" \
  --slurpfile release "$work/release.json" '{
  allowed_mentions: { parse: [] },
  embeds: [{
    title: $title,
    url: $release[0].url,
    description: ((if $notes == "" then "" else "**\($heading)**\n\($notes)\n" end)
      + (if $note == "" then "" else "\($note)\n" end)
      + "[Release notes and downloads](\($release[0].url))")
  }]
}' > "$work/message.json"

# wait=true makes Discord say whether the message really went out.
status="$(call "?wait=true" --header 'Content-Type: application/json' \
  --data-binary "@$work/message.json")" ||
  die "Couldn't tell if Discord got the announcement. Look in the channel before running this again."
[ "$status" = 200 ] ||
  die "Discord refused the announcement (HTTP $status): $(jq -r '.message // empty' "$work/answer" 2>/dev/null || true)"
echo "Announced $tag on Discord."
