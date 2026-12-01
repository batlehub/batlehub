#!/usr/bin/env bash
# Comment ratchet: no scope listed in .comment-ratchet may gain comment lines.
# Counted with grep rather than tokei: tokei 15 counts Rust `///` and `//!` as code.
# shortcut: counts Rust line comments only, extend the pattern when a non-Rust scope is listed.
set -eu
cd "$(git rev-parse --show-toplevel)"
fail=0
while read -r scope max; do
  [ -n "$scope" ] || continue
  n=$(git ls-files -z -- "$scope/*.rs" | xargs -0 -r cat | grep -cE '^\s*//' || true)
  if [ "$n" -gt "$max" ]; then
    echo "$scope: $n comment lines, maximum $max. Delete the new comments, or record the decision in an ADR."
    fail=1
  elif [ "$n" -lt "$max" ]; then
    echo "$scope: $n comment lines, below $max. Lower it in .comment-ratchet."
  fi
done < .comment-ratchet
exit "$fail"
