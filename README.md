# outbox

`outbox` shows the commits you have not pushed across many git repos, and pushes
or pulls them by name. You list the folders your repos live in once, and it
finds the repos on its own. It runs on macOS and Fedora.

`outbox` on its own opens a full screen view for reading the commits, selecting
repos, and pushing or pulling them. The same actions exist as plain commands.

## Install

You need git 2.31 or newer. Fetches use options that came with git 2.29, and the
view of one commit uses one that came with 2.31.

### With Homebrew

```sh
brew install marrusl/tap/outbox
```

This builds `outbox` from source, so Homebrew installs Rust for the build. It
also installs the [Tab completion](#tab-completion) for bash, fish and zsh. It
does not install git: `outbox` runs the one on your `PATH`.

### From source

You need Rust 1.88 or newer. On Fedora, install what the build and `outbox` need
first:

```sh
sudo dnf install cargo gcc git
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
```

Once the config is saved, the full screen view opens.

The suggestion in brackets is the folder you are in, or the folder that holds it
if you are inside a repo. It never suggests your home folder or anything above
it. You can name single repos as well as folders of repos. A folder with no repo
in it is refused, and you are asked again.

Nothing is written until you answer the last question with Enter, `y` or `yes`.
An existing config is never replaced. The setup contacts no remote, but the view
that opens after it fetches.

## The full screen view

```
  Repo                    push pull  State          | api  main -> example/api main
> api                        2                      | https://github.com/example/api
 *website                    1       1 changed      |
  notes                           1                 | To push (2)
                                                    | 2bd4b77 return 404 for unknown ids
                                                    | f5ac4ff add health check

1 selected: 1 commit to push.
space select | a all | p pull | P push | enter commits | esc clear | o GitHub | ? help
```

The left side is the same table that `outbox status` prints, explained under
[Commands](#commands). `>` marks the highlighted repo and `*` the selected ones.
The right side shows the commits of the highlighted repo: those to push, then
those to pull, or the ten latest if there are neither. It also says why a repo is
blocked or why its fetch failed.

The view needs a window of at least 80 by 24. Below 100 columns it shows one side
at a time, and Enter opens the commits.

| Key | What it does |
|---|---|
| Up, Down, `j`, `k` | Move by line |
| PgUp, PgDn | Move by page |
| `g`, `G` | Go to the top or bottom |
| Space | Select or clear the highlighted repo |
| `a` | Select every repo; again to clear all |
| `p` | Pull the selected repos, or the highlighted one |
| `P` | Push, same rule, after confirmation |
| Enter | Open the repo's commits or a run's output, then one commit |
| Esc | Go back, clear the selection, then quit. Never stops a run |
| Tab | Switch panes when two are shown |
| `o` | Open on GitHub: the commit if it is there, or the repo |
| `r` | Find repos again, fetch, refresh and re-sort |
| `?` | Show or close this list |
| `q` | Go back one level; quit from the table |
| Ctrl+C | Stop a run, again to stop git too. With no run, quit |

**Push.** `P` reads the repos again and then asks. The question lists every
commit that would go out and where it would go, with a `+` before those that were
not in the table yet. It also names the tags that stay behind, and the selected
repos it skips: those with commits it cannot push, and those that are missing or
unreadable. Only `y` pushes. Enter does nothing, and Esc cancels.

**Pull.** `p` fetches and then fast-forwards, without a question.

**After a run**, the right side shows what git and its hooks printed. Repos that
failed stay selected, so the same key tries them again.

**One commit.** Enter on a commit opens it over the whole width: its author and
date, its full message, and a list of the files it changed. There is no diff.

**Updates.** Leave the view open, and about every 10 seconds it looks for new
repos, commits and changes. That uses local data only and contacts no remote.
Only opening the view, `r`, `p` and a push you confirmed do. So pull counts are as
of the last fetch, and once that is 10 minutes old, the view says so.

**Links.** `o` opens the browser. A commit you have not pushed has no page yet,
so `o` opens the repo's page instead. Without a desktop, as over SSH, or if the
program that opens links does not start, the view shows the address. Only repos
on github.com have links.

Set `NO_COLOR=1` to turn colors off.

## Commands

| Command | What it does | Contacts remotes |
|---|---|---|
| `outbox status` | Prints the table | Never |
| `outbox status --fetch` | Fetches, then prints the table | Yes |
| `outbox summary` | Prints one line if commits are waiting | Never |
| `outbox pull [repo...]` | Fast-forwards the named repos, or all | Yes |
| `outbox push [repo...]` | Fetches, lists commits, asks, then pushes the named repos, or all | Yes |
| `outbox completions <shell>` | Prints the completion script for `bash`, `fish` or `zsh` | Never |

`--config <path>` works with any command and uses that file instead of the usual
one.

Use the names in the table. Case only matters if two names differ by nothing
else, and a folder name alone works when just one repo has it. An unknown or
ambiguous name stops the command before it contacts a remote. A name always needs
a verb: `outbox api` does nothing but tell you to say what to do, for example
`outbox push api`.

```
$ outbox status
  Repo     push pull  State
  api         2
  website     1       1 changed
  notes            1
```

`push` counts the commits the upstream lacks, and `pull` counts the commits the
upstream has that your branch lacks. If outbox has no upstream it can push to,
`push` counts the commits on no remote branch git knows of. `State` says what
blocks a repo, or what is worth knowing about it, such as uncommitted changes or
a branch other than `main` or `master`.

`summary` for the same repos prints `2 repos, 3 commits to push`. If it prints
nothing, that does not prove everything is pushed: repos with `push = false` are
left out, only the current checkout of each repo is counted, even with no branch
checked out (a detached HEAD), and the counts are as of the last fetch.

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

`pull` fetches and then fast-forwards without asking. Local edits that do not
collide with the incoming commits stay as they are, and nothing is stashed. A
pull that fails or is interrupted may already have moved the branch or changed
files, so look at that repo before you try again.

Before the first push or pull starts, including at the push question, one Ctrl+C
stops everything. After that, the first Ctrl+C lets the current repo finish and
starts no more, and the second stops the current one too. A push stopped that way
may or may not have arrived, and is reported as `unknown`.

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Everything asked for was done, or there was nothing to do |
| 1 | Something failed, was skipped or was declined |
| 2 | Bad usage, a bad or missing config, or no terminal for `push` or for `outbox` alone |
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
- `depth`: how many folders below a root to search, from 0 to 255. The default
  is 3. With 0, only the root itself is checked.
- `repos`: single repos to add, such as one outside every root or inside another
  repo.
- `exclude`: folders to skip while searching the roots, with everything below
  them. It does not remove a repo listed in `repos`.
- `[[rule]]`: needs both `path` and `push`. With `push = false`, outbox never
  pushes the repo at or around `path`, or any repo below it, though it can still
  pull them. `push = true` does not override that. outbox reads the rules again
  right before each push, so one you save while a push waits still stops it.

Every list is empty unless you set it. Paths start with `~/` or `/`. The search
stops at each repo it finds, and skips hidden folders and symlinks. Linked
worktrees and submodules are left out. A root or listed repo that is not there
shows as `not found`. An unknown key or a bad value is an error that names the
line.

## What it will not do

- Push before you have seen the commits and answered yes.
- Force push or rebase.
- Push tags or submodules.
- Create a branch on the remote. Publish a new branch yourself with
  `git push -u origin main`, with your remote and branch names.
- Create a merge commit or rebase on pull. Pulls only fast-forward, so a
  diverged repo is left for you.
- Fetch, pull or push on a schedule, not even while the view is open.

It runs your installed `git`, so your git hooks run as usual, including
`pre-push` on a push. It also will not push a repo if git would send the branch
somewhere other than its upstream.

## Tab completion

Tab completes commands, options and repo names in bash, fish and zsh. Repo names
come from your config and folders, so Tab contacts no remote.

**fish.** Homebrew sets it up. After an install from source, run:

```fish
mkdir -p ~/.config/fish/completions
outbox completions fish > ~/.config/fish/completions/outbox.fish
```

**bash.** Add this line to `~/.bashrc`, or to `~/.bash_profile` on macOS:

```bash
eval "$(outbox completions bash)"
```

You do not need it if you installed `outbox` with Homebrew and have already set
up Homebrew's `bash-completion@2`. That package does not work with the bash 3.2
that comes with macOS, but this line does.

**zsh.** After an install from source, add this to `~/.zshrc`, below the line that
runs `compinit`:

```zsh
source <(outbox completions zsh)
```

If no line there runs `compinit`, add `autoload -Uz compinit && compinit` first.
With Homebrew you need only `compinit`, as long as Homebrew's `site-functions`
folder is on `fpath` before it runs. `eval "$(brew shellenv)"` puts it there.

## fish greeting

To see what is waiting each time you open a shell, put this in
`~/.config/fish/functions/fish_greeting.fish`, and create that folder if it is
not there:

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
2 minutes, and each git command that only reads a repo after 10 seconds. A push
and the fast-forward of a pull have no time limit, so press Ctrl+C twice to end a
stuck one.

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
- In bash and zsh, Tab reads a `--config` path as typed, except for quotes and a
  leading `~/`. With a variable in the path, it offers no repo names. Write
  `--config ~/path` with a space: in `--config=~/path` neither shell expands the
  `~`, so the file is not found. In bash, fish and zsh, Tab uses a `--config`
  only if it comes before the cursor.
- Linux distributions other than Fedora are untested, and there are no ready-built
  binaries.

## Building and testing

`scripts/check` runs the format check, clippy and the tests. The tests
skip completion in any of bash, fish and zsh that is not installed. On Fedora the
checks also need `rustfmt` and `clippy`. [AGENTS.md](AGENTS.md)
holds the rules for changes.

## Releasing

1. Set `version` in `Cargo.toml`, run `cargo check` so that `Cargo.lock` follows,
   and commit both. The tag has to match that version.
2. Push `main`. Then run the Release workflow by hand from the Actions page. It
   rehearses everything except publishing.
3. Push the tag, for example `git tag v0.1.0 && git push origin v0.1.0`. The
   workflow then runs again and creates the GitHub release.
4. Once that run has passed, copy the formula from its summary to
   `Formula/outbox.rb` in the tap, `marrusl/homebrew-tap`, then commit and push it.
   A formula builds the commit of the run it comes from, so do not take it from a
   rehearsal.

Do not move a tag once it is pushed. A tag ruleset on GitHub can prevent that.

To move from an install from source to the Homebrew one, run
`cargo uninstall outbox`, remove `~/.config/fish/completions/outbox.fish` and any
`outbox completions` line in your zsh startup file, and then `brew install` it.
Otherwise the old program or completion can still be used. The bash line can stay.

## License

[MIT](LICENSE)
