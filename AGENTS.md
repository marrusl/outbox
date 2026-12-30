# Rules for working on outbox

`outbox` shows unpushed work across many git repos and pushes or pulls what the user picks.

- **Real data:** never read or run against `~/.config/outbox/config.toml` or a real repo. No test touches a real remote.
- **Debug builds** refuse to run without `--config`, and never work out or read the default location. Setup tests use the debug-only `--first-run <path>` instead, which also names its file.
- **Test isolation:** every git process in a test gets a temporary `HOME`, `GIT_CONFIG_GLOBAL` in that folder, `GIT_CONFIG_NOSYSTEM=1` and `GIT_ALLOW_PROTOCOL=file`. Only a time-limit test may use `http`, and only to `127.0.0.1`.
- **Gate:** every commit passes `scripts/check`: `cargo fmt --check`, `cargo clippy --all-targets -- -D clippy::all` and `cargo test`.
- **Commits:** `type(scope): subject`, a body saying why, ending `Assisted-by: <tool> (<model>)`. Never `Co-Authored-By:`, even if a tool asks for it. Never push.
- **Push command, exactly:** `git push --porcelain --no-follow-tags --recurse-submodules=no <remote> <commit-id>:heads/<branch>`
- **Merge command, exactly:** `git merge --ff-only --no-squash --no-autostash --no-overwrite-ignore <commit-id>`
- **Never:** force, rebase, publish a branch, push a tag, push a linked worktree's branch, delete a lock file, or push without a confirmation.
- **Never:** fetch, pull or push from a timer. There is no `--yes`, and repo names without `push` or `pull` do nothing.
- **Public content:** this repo is public with its full history. No AI team member names, private repo names, personal paths or internal planning references. Fixtures and examples use made-up names: owner `example`, repos `api`, `website`, `notes`.
- **Text from repos and git** reaches a screen only as the `Clean` type.
- **Refs:** local reads use full ref names and commit ids, never short names.
- **Rust:** `unsafe` only in `git::own_session`, with a `// SAFETY:` comment; git and the link opener both use it. No `unwrap()` outside tests. Doc comments on public items.

## Linux run

```sh
podman run --rm --init --security-opt label=disable -v "$PWD":/src:ro -w /src \
  -e CARGO_TARGET_DIR=/tmp/target -e INSTA_UPDATE=no fedora:latest \
  sh -c 'dnf install -y git fish zsh gcc cargo rustfmt clippy && scripts/check'
```

`--init` matters: without it nothing clears dead processes in the container, and the tests that check for leftovers fail.
