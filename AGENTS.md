# Instructions for coding agents

Read [CONTRIBUTING.md](CONTRIBUTING.md) first: checks to run, commit and changelog conventions, project layout.

## One worktree per pull request

Several agents often work on this repository at the same time. Never develop in the main checkout, and never touch a worktree you did not create.

**Before starting**, create a worktree next to the main checkout, from an up-to-date `main`:

```bash
git fetch origin
git worktree add -b fix/123-short-name ../void-fix-123 origin/main
cd ../void-fix-123
```

- One ticket, one branch, one worktree, one pull request.
- If a change needs another one that is not merged yet, branch from it instead of `main`, and say in the pull request which one must be merged first.

**Once the pull request is merged**, remove the worktree and the branch. Run this from the main checkout:

```bash
gh pr view <number> --json state --jq .state   # must print MERGED
git worktree remove ../void-fix-123
git branch -D fix/123-short-name
git fetch --prune origin
```

- `git worktree remove` also deletes the worktree's `target/`, which takes 10 to 50 GB. Forgotten worktrees fill the disk.
- It refuses when there are uncommitted changes. Look at them before you decide; do not pass `--force` to get rid of the message.
- If the pull request is closed without being merged, ask before deleting the branch.

To save disk space while several worktrees are in use, build without debug information: `export CARGO_PROFILE_DEV_DEBUG=0`.

## Continuous integration

macOS tests run on `main` only, not on pull requests. If you work on a Mac, run `./scripts/check.sh` before you push.
