# Instructions for coding agents

Read [CONTRIBUTING.md](CONTRIBUTING.md) first: checks to run, commit and changelog conventions, project layout.

## One worktree per pull request

Several agents often work on this repository at the same time. Never develop in the main checkout, and never touch a worktree you did not create.

**Before starting**, create a worktree next to the main checkout, from an up-to-date `main`:

```bash
./scripts/worktree.sh new fix/123-short-name    # prints its path: ../void-fix-123-short-name
```

The script also clones the build files of the main checkout. On macOS (APFS) the copies share their disk blocks, so third-party crates are neither compiled again nor stored twice: a worktree takes about 3 GB instead of 15. Do not point several worktrees at one `CARGO_TARGET_DIR` instead: builds would wait for each other, and tests could run the binary of another branch.

- One ticket, one branch, one worktree, one pull request.
- If a change needs another one that is not merged yet, branch from it instead of `main`, and say in the pull request which one must be merged first.

**Once the pull request is merged**, remove the worktree and the branch:

```bash
./scripts/worktree.sh done fix/123-short-name
```

- It checks that the pull request is merged. Forgotten worktrees fill the disk.
- It refuses when there are uncommitted changes. Look at them before you decide; do not use `git worktree remove --force` to get rid of the message.
- If the pull request is closed without being merged, ask before deleting the branch.

Use `cargo clean` in the main checkout when its `target/` grows past 20 GB, then `cargo test --workspace --no-run` to fill it again.

## Continuous integration

macOS tests run on `main` only, not on pull requests. If you work on a Mac, run `./scripts/check.sh` before you push.
