#!/usr/bin/env bash
# Runs `koke check` on real Git repositories and lists every stale-path, stale-command,
# stale-env, stale-symbol, and broken-link finding with its source line, so a reviewer can audit
# the corpus for false positives.
#
# Usage: scripts/verify-corpus.sh REPO [REPO...]
#
# Exits 0 when koke ran on every repository (findings are expected), 2 otherwise.
set -uo pipefail

if [ $# -eq 0 ]; then
  echo "usage: $0 REPO [REPO...]" >&2
  echo "Builds koke, checks each Git repository, and prints a summary plus every" >&2
  echo "stale-path, stale-command, stale-env, stale-symbol, and broken-link finding for" >&2
  echo "false-positive review." >&2
  exit 2
fi
if ! command -v jq >/dev/null; then
  echo "verify-corpus: jq is required" >&2
  exit 2
fi

root=$(cd "$(dirname "$0")/.." && pwd)
cargo build --quiet --release --manifest-path "$root/Cargo.toml" -p koke-cli || exit 2
koke="$root/target/release/koke"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

echo "koke $(git -C "$root" rev-parse --short HEAD)$(git -C "$root" diff --quiet HEAD || echo '+dirty')"
echo
row='%-16s %-13s %-9s %8s %8s %6s %12s %11s %14s %10s %13s %9s\n'
# shellcheck disable=SC2059
printf "$row" repo head history rd-recs checked total broken-link stale-path stale-command stale-env \
  stale-symbol warnings

status=0
index=0
for repo in "$@"; do
  index=$((index + 1))
  name=$(basename "$(cd "$repo" 2>/dev/null && pwd || echo "$repo")")
  head=$(git -C "$repo" rev-parse --short=12 HEAD 2>/dev/null || echo -)
  # Rename and deletion records are what stale-path needs; zero means it cannot fire.
  records=$(git -C "$repo" log --diff-filter=RD -M --name-only --format= 2>/dev/null | grep -c . || true)
  json="$work/$index.json"
  "$koke" check "$repo" --format json >"$json" 2>"$work/$index.err"
  code=$?
  if [ $code -gt 1 ]; then
    status=2
    # shellcheck disable=SC2059
    printf "$row" "$name" "$head" error - - - - - - - - -
    sed 's/^/    /' "$work/$index.err"
    continue
  fi
  # shellcheck disable=SC2059
  printf "$row" "$name" "$head" $(jq -r --arg records "$records" '
    def count(rule): [.diagnostics[] | select(.rule == rule)] | length;
    [.history_state, $records, .checked_files, (.diagnostics | length),
     count("broken-link"), count("stale-path"), count("stale-command"), count("stale-env"),
     count("stale-symbol"), (.warnings | length)] | map(tostring) | join(" ")' "$json")
done

index=0
for repo in "$@"; do
  index=$((index + 1))
  json="$work/$index.json"
  [ -s "$json" ] || continue
  for rule in stale-path stale-command stale-env stale-symbol broken-link; do
    findings=$(jq -r --arg rule "$rule" '
      .diagnostics[] | select(.rule == $rule)
      | [.file, (.span.start.line | tostring), (.span.start.column | tostring), .message,
         (.evidence.kind + (if .evidence.commit then " " + .evidence.commit[0:10] else "" end)
          + (if .fix then "; fix: " + .fix.replacement else "" end))]
      | join("\t")' "$json")
    [ -n "$findings" ] || continue
    echo
    echo "## $repo [$rule] $(printf '%s\n' "$findings" | grep -c .)"
    printf '%s\n' "$findings" | while IFS=$'\t' read -r file line column message detail; do
      echo "$file:$line:$column $message ($detail)"
      source=$(sed -n "${line}p" "$repo/$file" | sed 's/^[[:space:]]*//' | cut -c1-200)
      echo "    > $source"
    done
  done
done
exit $status
