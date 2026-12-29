# outbox

`outbox` shows the commits you have not pushed across many git repos, and pushes
or pulls them by name. You list the folders your repos live in once, and it
finds the repos on its own. It runs on macOS and Fedora.

It is at an early stage. The plain commands and the first-run setup work. The
full screen view is still being built, so for now `outbox` on its own only runs
the setup, and once you have a config it points you to `outbox status`.

## Install

You need git and Rust 1.88 or newer. On Fedora, install them first (fish is only
needed for completion and the greeting below):

```sh
sudo dnf install cargo gcc git fish
```

Then, from a checkout of this repository:

```sh
cargo install --path . --locked
```

This puts `outbox` in `~/.cargo/bin`, which needs to be on your `PATH`.

## First run

Run `outbox` in a terminal. With no config yet, it asks where your repos are.
Here Enter answers both questions:

```
$ outbox
No config yet. Which folders should outbox look in for repos?
Separate several with commas.

Folders [~/Work]:

Found 3 repos:
  api      ~/Work/api
  notes    ~/Work/notes
  website  ~/Work/website

Save to ~/.config/outbox/config.toml? [Y/n]
Saved. Try "outbox status".
```

The suggestion in brackets is the folder you are in, or the folder that holds it
if you are inside a repo. It never suggests your home folder or anything above
it. You can name single repos as well as folders of repos. A folder with no repo
in it is refused, and you are asked again.

Nothing is written until you answer the last question with Enter, `y` or `yes`.
An existing config is never replaced. The setup contacts no remote.

## Commands

| Command | What it does | Contacts remotes |
|---|---|---|
| `outbox status` | Prints the table | Never |
| `outbox status --fetch` | Fetches, then prints the table | Yes |
| `outbox summary` | Prints one line if commits are waiting | Never |
| `outbox pull [repo...]` | Fast-forwards the named repos, or all | Yes |
| `outbox push [repo...]` | Fetches, lists commits, asks, then pushes the named repos, or all | Yes |
| `outbox completions fish` | Prints the fish completion script | Never |

`--config <path>` works with any command and uses that file instead of the usual
one.

Names are the ones in the table, and case is ignored. A name always needs a
verb: `outbox api` does nothing but tell you to say what to do, for example
`outbox push api`.

```
$ outbox status
  Repo     push pull  State
  api         2
  website     1       1 changed
  notes            1
```

`push` counts commits waiting to go out, and `pull` counts commits waiting to
come in, as of the last fetch. `State` says what blocks a repo, or what is worth
knowing about it, such as uncommitted changes or a branch other than `main` or
`master`. `summary` for the same repos prints `2 repos, 3 commits to push`.

```
$ outbox push api website
api       main -> example/api main       2 commits
  2bd4b77 return 404 for unknown ids
  f5ac4ff add health check
website   main -> example/website main   1 commit
  fc0820b update the pricing page
Push 3 commits from 2 repos? [y/N] y
api: pushed 2
website: pushed 1
2 pushed.
```

`push` needs a terminal and has no `--yes`. What git and its hooks print for a
repo appears once that repo is done.

Press Ctrl+C during a push or pull to stop after the current repo. Press it
again to stop the current one too. A push stopped that way may or may not have
arrived, and is reported as `unknown`.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Everything asked for was done, or there was nothing to do |
| 1 | Something failed, was skipped or was declined |
| 2 | Bad usage, a bad or missing config, no terminal for `push`, or `outbox` alone while there is no full screen view |
| 130 | Stopped by Ctrl+C |

`status` exits 0 when repos are blocked, and 1 when a fetch fails or a repo
cannot be read. `summary` exits 0 even when your setup has a problem, so it is
safe in a shell greeting. For a broken config, a listed path that is missing or
a repo it cannot read, it prints `outbox: setup problem, run "outbox status"`.
With no config at all it prints nothing.

## Config

The config is `~/.config/outbox/config.toml`, on macOS too. If
`XDG_CONFIG_HOME` is set to a full path, it is `outbox/config.toml` under that
folder. This example uses every setting:

```toml
depth = 3                     # default for every folder below
roots = [
  "~/Work",
  { path = "~/src", depth = 1 },
]
repos = ["~/notes"]           # one-off repos
exclude = ["~/Work/archive"]  # skips everything below it

[[rule]]
path = "~/Work/some-upstream"
push = false
```

- `roots`: folders to search. A plain path uses the top-level `depth`, and
  `{ path, depth }` sets its own.
- `depth`: how many folders below a root to search. The default is 3. With 1,
  only the root and the folders directly in it are checked.
- `repos`: single repos to add, such as one outside every root or inside another
  repo.
- `exclude`: folders to skip while searching the roots, with everything below
  them. It does not remove a repo listed in `repos`.
- `[[rule]]` with `push = false`: never push the repo at `path`, or any repo
  below it. It can still be pulled.

Paths start with `~/` or `/`. The search stops at each repo it finds, and skips
hidden folders and symlinks. Linked worktrees and submodules are left out. A
root or listed repo that is not there shows as `not found`. An unknown key or a
bad value is an error that names the line.

## What it will not do

- Push without you typing `y` or `yes` after seeing the commits.
- Force push or rebase.
- Push tags or submodules.
- Create a branch on the remote. Publish a new branch yourself with
  `git push -u`.
- Merge or rebase on pull. Pulls only fast-forward, so a diverged repo is left
  for you.
- Fetch or push on a schedule.

It runs your installed `git`, so your git hooks run as usual, including
`pre-push` on a push. It also will not push a repo if git would send the branch
somewhere other than its upstream.

## fish

Install completion for commands and repo names:

```fish
outbox completions fish > ~/.config/fish/completions/outbox.fish
```

To see what is waiting each time you open a shell, put this in
`~/.config/fish/functions/fish_greeting.fish`:

```fish
function fish_greeting
    outbox summary
end
```

## Signing in

`outbox` uses the sign-in git already has, such as a credential helper or your
SSH agent, and never asks for a password. It runs git with no terminal, so when
git needs a password, a passphrase or a yes to a new SSH host, git fails for
that repo and its message is shown, for example:

```
outbox: api: fatal: could not read Username for 'https://github.com': terminal prompts disabled
```

To fix it, make git work without asking. For HTTPS, set up a credential helper,
then run `git fetch` in the repo once and sign in. For SSH, add a key that has a
passphrase with `ssh-add`, and connect to a new host once by hand.

A credential helper that opens a window can still do so. A fetch gives up after
2 minutes. A push has no time limit, so press Ctrl+C twice to end a stuck one.

## Known limits

- Each repo has one upstream, and only the branch checked out in its main folder
  is pushed or pulled.
- A pull can make a commit that is waiting on a hook fail, with its staged work
  intact. If something else switches branch at the instant of the pull, the new
  branch is fast-forwarded instead.
- An amend made at the instant of a push sends the commit you confirmed, and
  leaves the repo diverged.
- A branch deleted on the remote shows `no upstream` only after your local copy
  of it is pruned. Until then git refuses the push.
- If the branch is rewound on the remote while you read the list, or the fetch
  before the list failed, a push can send more commits than were listed.
- A remote branch literally named `heads/<branch>` can defeat the check that
  stops a push from creating a deleted branch again.
- In a partial clone, git older than 2.45 may contact the remote while reading
  the repo.
- The setup cannot take a folder name with a comma, or a folder with no repos
  yet. Add those to the config by hand.
- Completion is for fish only. Linux distributions other than Fedora are
  untested, and there are no packages or ready-built binaries.

## Building and testing

`scripts/check` runs the format check, clippy and the tests. The tests need fish,
and on Fedora the checks also need `rustfmt` and `clippy`. [AGENTS.md](AGENTS.md)
holds the rules for changes.

## License

[MIT](LICENSE)
