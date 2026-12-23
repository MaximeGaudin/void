#!/usr/bin/env bash
# One worktree per pull request, next to the main checkout.
#
# Usage:
#   ./scripts/worktree.sh new <branch> [<base>]   # create ../void-<branch>, from origin/main by default
#   ./scripts/worktree.sh done <branch>           # once its pull request is merged: remove worktree and branch
#
# `new` clones the main checkout's build files when the file system can share
# their blocks (APFS, Btrfs, XFS): third-party crates are then neither compiled
# again nor stored twice. Fill them once, and after a dependency update, with
# `cargo test --workspace --no-run` in the main checkout.
set -euo pipefail

usage() { sed -n '4,6p' "$0" | cut -c3-; exit 2; }
[ $# -ge 2 ] || usage

ACTION="$1"
BRANCH="$2"
# The first worktree listed is always the main checkout.
MAIN="$(git worktree list --porcelain | sed -n '1s/^worktree //p')"
DIR="$(dirname "$MAIN")/void-${BRANCH//\//-}"

case "$ACTION" in
  new)
    git -C "$MAIN" fetch --quiet origin
    git -C "$MAIN" worktree add --no-track -b "$BRANCH" "$DIR" "${3:-origin/main}"
    if [ -d "$MAIN/target/debug" ]; then
      mkdir -p "$DIR/target"
      case "$(uname -s)" in
        Darwin) CLONE=(cp -Rpc) ;;
        *) CLONE=(cp -a --reflink=always) ;;
      esac
      # Never a full copy: without shared blocks it would only waste space.
      if ! "${CLONE[@]}" "$MAIN/target/debug" "$DIR/target/debug" 2>/dev/null; then
        rm -rf "$DIR/target"
        echo "This file system cannot share build files: the first build starts from scratch."
      fi
    else
      echo "No build files to share: run \`cargo test --workspace --no-run\` in $MAIN once."
    fi
    echo "$DIR"
    ;;
  done)
    HEAD="$(git -C "$MAIN" rev-parse "refs/heads/$BRANCH")"
    MERGED="$(gh pr list --head "$BRANCH" --state merged --json headRefOid --jq '.[].headRefOid')"
    if ! grep -qx "$HEAD" <<<"$MERGED"; then
      echo "No merged pull request ends at the last commit of $BRANCH: nothing removed." >&2
      exit 1
    fi
    # Refuses when there are uncommitted changes.
    git -C "$MAIN" worktree remove "$DIR"
    git -C "$MAIN" branch -D "$BRANCH"
    git -C "$MAIN" fetch --quiet --prune origin
    ;;
  *) usage ;;
esac
