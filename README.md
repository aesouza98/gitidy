# gitidy

gitidy finds and removes stale git worktrees, local branches and clone dirs. It is a TUI. It lists them on this machine. It deletes them after confirmation.

## Install

(a) Download a release. Each release has 4 assets:

- macOS arm64: `gitidy-aarch64-apple-darwin.tar.gz`
- macOS x86_64: `gitidy-x86_64-apple-darwin.tar.gz`
- Linux x86_64 (musl): `gitidy-x86_64-unknown-linux-musl.tar.gz`
- Linux arm64 (musl): `gitidy-aarch64-unknown-linux-musl.tar.gz`

Each asset has a `.sha256` file. Example for macOS arm64:

    curl -L https://github.com/aesouza98/gitidy/releases/latest/download/gitidy-aarch64-apple-darwin.tar.gz | tar -xz
    mv gitidy-aarch64-apple-darwin/gitidy ~/.local/bin/

Use a dir on your `PATH`.

(b) Build from source:

    cargo install --git https://github.com/aesouza98/gitidy

Requirements:

- `git`. Required.
- `gh`. Optional. Used for pull request facts.

Windows is not supported.

## Usage

    gitidy [ROOT]... [--list] [--list-branches] [--list-repos] [--no-github]
           [--depth N] [--config FILE] [--show-config] [--init-config]

- No ROOT: scans the dirs from the config file, and the default dirs (see Configuration). ROOT arguments replace all configured dirs.
- `--depth N`: max scan depth below each dir (default 6). Overrides the config file.
- `--list`: print the worktree table and exit. Read only. Columns: `SAFE` (`yes` when the row is cleanable), `NAME`, `REPO`, `PATH`, `SIZE`, `STATUS`, `PR`, `UPDATED`. Waits for GitHub unless `--no-github`.
- `--list-branches`: print the branch table and exit. Read only. Waits for GitHub. The first column `SAFE` is `yes` or `-`.
- `--list-repos`: print the repo table and exit. Read only. Columns: `SAFE`, `NAME`, `PATH`, `SIZE`, `STATUS`, `UPDATED`. Sorted by UPDATED, oldest first. Calls `gh` read only, unless `--no-github`.
- `--no-github`: skip all `gh` calls (TUI and lists). Overrides the config file.
- `--config FILE`: use this config file. The file must exist.
- `--show-config`: print the config path, the settings, and the scan dirs. Read only.
- `--init-config`: write a config file with the clone dirs that gitidy finds. Never overwrites a file.
- `-h`, `--help`, `-V`, `--version`.

## Configuration

The config file is `$XDG_CONFIG_HOME/gitidy/config.toml`. When `XDG_CONFIG_HOME` is not set, the path is `~/.config/gitidy/config.toml`. This is also the path on macOS.

Every key is optional. Unknown keys are an error.

| Key | Default | Meaning |
| --- | --- | --- |
| `clone_dirs` | see below | dirs that hold git clones |
| `worktree_dirs` | `[]` | extra dirs that hold worktrees |
| `depth` | `6` | max scan depth below each dir |
| `github` | `true` | `false` is the same as `--no-github` |
| `detect` | `true` | add known tool worktree dirs (see below) |

Path rule: a path is `~`, starts with `~/`, or is absolute. Any other path is an error.

Example:

    clone_dirs = ["~/Git", "~/Projects"]   # dirs that hold git clones
    worktree_dirs = ["~/somewhere/wt"]     # extra dirs that hold worktrees
    depth = 6                              # max scan depth below each dir
    github = true                          # false = same as --no-github
    detect = true                          # add known tool worktree dirs

Commands:

- `gitidy --init-config`: write a config file with the clone dirs that gitidy finds. Edit the file after.
- `gitidy --show-config`: show the config path, the settings, and each scan dir with its source and whether it exists.
- `gitidy --config FILE --show-config`: the same, for another file.

Precedence:

- ROOT arguments replace all dirs. Detection is off when you pass ROOT arguments.
- `--depth` and `--no-github` win over the config file.

With no config file, gitidy uses these clone dirs, relative to `~`, in this order: `Git`, `git`, `Projects`, `projects`, `src`, `code`, `Code`, `dev`, `Developer`, `repos`, `workspace`, `work`, `Documents/GitHub`, `ghq`. gitidy lists only the dirs that exist.

If a configured dir does not exist, the list modes print a warning. The TUI shows a notice. Run `gitidy --show-config` to see which dirs are missing.

## Detected worktree dirs

| Tool | Location | How gitidy handles it |
| --- | --- | --- |
| Zed | `git.worktree_directory`, default `../worktrees` next to the repo | Found through the repo. gitidy reads the value from the Zed settings file to clean empty parent dirs. |
| Claude Code | `<repo>/.claude/worktrees/` | Found through the repo. |
| herdr | `~/.herdr/worktrees` | Added as a scan dir when it exists. |
| Codex | `$CODEX_HOME/worktrees` (default `~/.codex/worktrees`) | Added as a scan dir when it exists. |
| Windsurf | `~/.windsurf/worktrees` | Added as a scan dir when it exists. |
| Cursor | `~/.cursor/worktrees` | Added as a scan dir when it exists. |
| Conductor | `~/conductor/workspaces` | Added as a scan dir when it exists. |

How it works:

gitidy finds the main repos under the scan dirs. Then it asks git for the worktrees of each repo. A worktree is found wherever it is, when its main repo is found. A worktree dir is needed only when the main repo is outside all clone dirs. Set `detect = false` to turn detection off.

## Releases

1. Set the version in `Cargo.toml`.
2. Push a tag `vX.Y.Z` that matches the version.

The release workflow builds the 4 targets and publishes the release with the tar.gz and sha256 files.

## Tabs

- `1`, `2`, `3`: Worktrees, Branches, Repos. `Tab` cycles the tabs, `Shift-Tab` goes back.
- The Repos tab scans the first time you open it. `r` rescans.
- The branch scan starts the first time you open the Branches tab. `r` rescans.

## Worktree keys

- `↑/↓` or `j/k`: move. `g/G`, `PageUp/PageDown`: jump.
- `enter`: delete the selected worktree (opens a confirmation).
- `D`: remove all cleanable worktrees. Pop-up with a count, then `A` or `Enter` on `[ Remove all ]` removes them one after the other (never forced). Failures are shown in one error pop-up.
- `s`: change sort (updated, size, repo, name, status).
- `r`: rescan. `f`: fetch all repos with `origin`, then rescan.
- `q`, `Esc`: quit. A running delete finishes first. A running gc does not block quit. `Ctrl-C`: quit at once.
- In the confirmation: `←/→`, `Tab`, `h/l` switch the button. `enter` runs it. `n` or `Esc` cancels. `y` deletes a clean worktree. `Y` force-deletes a dirty or locked one.

The branch of a worktree is never deleted.

A worktree is cleanable (`✓`) when it has no uncommitted changes, is not locked or broken, and:
- it is missing (directory gone), or
- its branch is merged, squashed, pr merged, or pushed with GitHub confirmation (the same rule as the Branches tab).

A fresh worktree with no commits (`new`) is never cleanable. A worktree whose GitHub facts are still loading is not cleanable. Bulk removal never forces: git refuses a worktree that became dirty after the scan.

## Branch keys

- `↑/↓` or `j/k`, `g/G`, `PageUp/PageDown`: move.
- `enter`: delete the selected branch (opens a confirmation). A linked-worktree branch shows a notice instead. The current branch of the main checkout opens the confirmation only when the checkout is clean and the repo has a default branch. Then the delete first switches the checkout to the default branch.
- `D`: clean all safe branches, including the clean current branch of each main checkout (it switches to the default branch first). Pop-up with two bulk buttons.
- `s`: change sort (repo and name, status with safe first, updated, name).
- `a`: show only safe branches.
- `r`: rescan. `f`: fetch the repos, then rescan.
- `q`, `Esc`: quit. `Ctrl-C`: quit at once.
- Single confirmation: `y` deletes a safe branch. `Y` force-deletes an unsafe one. `n` or `Esc` cancels.
- Bulk pop-up: `M` deletes merged branches only. `A` deletes all safe branches. `n` or `Esc` cancels.

Deleting a branch runs `git branch -D`. Git refuses checked-out branches, so the switch to the default branch runs first. A switch is refused when tracked files have changes; untracked files do not block it.

After a delete batch, the app runs `git gc --quiet` in each repo that had a successful delete. It is a plain gc: no `--prune=now`, no reflog expiry. Quit still waits for the deletes, but it does not wait for gc. The gc process keeps running after the app exits.

Each deleted branch is logged (see below).

## Status meanings

Worktrees:

- `merged`: no commits ahead of the base branch.
- `squashed`: commits ahead, but the base already has the same content for every changed file.
- `new`: branch with no commits yet.
- `remote gone`: upstream branch was deleted.
- `<n> ahead`: unmerged commits.
- `broken`: the directory exists, but git lost its link (`.git` file gone). Delete removes all files in it. Force is required.
- `missing`: the worktree directory does not exist.
- `no base`: no `origin/HEAD`, `origin/main`, `origin/master`, `main` or `master`.
- `+n dirty`: uncommitted changes. `locked`: the worktree is locked.

Branches. `safe` (column `SAFE` = `yes` in `--list-branches`) means: not checked out, and the state is merged, squashed, pr merged, or pushed with GitHub confirmation.

- `merged`: no commits ahead of the base branch.
- `squashed`: the base already has the content of every file the branch touched (squash merge).
- `pr merged`: a merged GitHub pull request has this tip (its commit list contains the tip).
- `pushed`: the tip is on the remote. Green when GitHub confirmed it. Yellow when not: such a branch is not safe, and its delete needs `Y`.
- `<n> unpushed`: n commits of the tip are not on any remote ref.
- `remote differs`: the remote branch exists, but its tip is not this tip, and no local commit is missing from the remotes.
- `remote gone`: the upstream branch was deleted, and the branch is not merged.
- `local only`: never pushed.
- `current`: checked out in the main checkout. `worktree`: checked out in a linked worktree. Both are never deleted.
- PR column: `#524 merged`, `#12 open`, `#9 closed`, `…` while loading, `-` when unknown.

GitHub facts come from `gh api graphql`, in chunks of 40 branches per repo. Without `gh`, or with `--no-github`, the PR column shows `-`, and a `pushed` branch is not safe.

The delete pop-up shows red warnings for every branch that is not safe. The bulk pop-up counts only safe branches.

Branch status `current dirty` means the main checkout has tracked changes. Such a branch is not deleted.

## Repo keys

- `↑/↓` or `j/k`, `g/G`, `PageUp/PageDown`: move.
- `space`: mark or unmark the selected repo, then move down.
- `enter`: delete the selected repo (opens a confirmation). A repo with linked worktrees shows a notice instead.
- `D`: delete the marked repos. Only the safe marked repos are deleted. Unsafe marked repos are skipped, never forced.
- `s`: change sort (updated, size, name, status). Updated shows the oldest first.
- `a`: show only safe repos. `r`: rescan. `f`: fetch the repos with `origin`, then rescan.
- `q`, `Esc`: quit. A running delete finishes first. `Ctrl-C`: quit at once.
- In the confirmation: `y` deletes a safe repo. `Y` force-deletes an unsafe repo. Enter on the focused Delete button deletes a safe repo only; for an unsafe repo it does nothing. `n` or `Esc` cancels.

The repo delete is permanent. It is not moved to the Trash. It deletes the whole directory, including ignored files. GitHub is never changed.

## Repo status

A repo is safe (`on github`) only when every check below passes:

- It has an `origin` on GitHub, and GitHub answered.
- gitidy could read the repo state: the git calls for status, stashes, worktrees, branches and HEAD all worked.
- Every local branch is on GitHub. This includes the default branch. A branch counts as on GitHub when one of these is true:
  - Its content is in a merged or squashed branch, or a merged pull request.
  - A pull request in any state (open, closed or merged) has its tip.
  - Another branch on GitHub contains its tip. gitidy checks this for branches that the first checks did not prove.
  - It is pushed, and GitHub confirmed the remote tip.
- HEAD has no commit that is on no branch and no remote (detached HEAD).
- There are no uncommitted or untracked files, and no stash.
- No linked worktree uses the repo.

Ignored files are not part of this rule. They are deleted with the repo. The pop-up lists them.

The status column shows the first problems. Examples: `scan failed`, `2 unpushed`, `+3 dirty`, `1 stash`, `2 worktrees`, `no remote`, `not github`, `unverified`, `checking`.

If gitidy cannot read the repo state, the repo is never safe. A delete of such a repo is refused, even with `Y`.

UPDATED is the time of the last reflog entry of HEAD (commit, checkout, pull, merge, clone), or the newest uncommitted file. When the reflog is empty, it is the date of the HEAD commit.

## Deleted-repo log

Each deleted repo appends one line to `$XDG_STATE_HOME/gitidy/deleted-repos.log` (same state dir as the branch log). Without `XDG_STATE_HOME`, the path is `~/.local/state/gitidy/deleted-repos.log`. Line format: unix time, repo path, origin url or `-`, HEAD sha. To restore, run `git clone <url> <path>`.

## Deleted-branch log

Each deleted branch appends one line to `$XDG_STATE_HOME/gitidy/deleted-branches.log`. Without `XDG_STATE_HOME`, the path is `~/.local/state/gitidy/deleted-branches.log`. Line format: unix time, repo path, branch, full sha. Use the sha to restore: `git branch <name> <sha>`.

## Files

- `src/main.rs`: arguments, config commands, terminal setup and restore, event loop, list modes.
- `src/config.rs`: config file, path rules, scan dirs, detected tool dirs, Zed setting read.
- `src/lib.rs`: loads worktree rows, computes sizes, bounded `parallel_map`.
- `src/model.rs`: worktree and state types.
- `src/scan.rs`: finds main repos under the scan dirs.
- `src/git.rs`: git commands, status, size, remove and fetch.
- `src/app.rs`: TUI state, tabs, keys, messages and worktree workers.
- `src/ui.rs`: rendering of the worktree tab, shared pop-up helpers, plain worktree table.
- `src/fmt.rs`: size, age, time and text truncation.
- `src/branch.rs`: branch model, `classify`, local branch scan, guarded branch delete, deleted-branch log.
- `src/github.rs`: origin URL parse, GraphQL query, TSV parse, per-repo GitHub facts.
- `src/branch_tab.rs`: state, keys and messages of the Branches tab, branch scan and delete workers.
- `src/repo.rs`: repo model, local repo scan, safety rule, guarded repo delete, deleted-repo log.
- `src/repo_tab.rs`: state, keys and messages of the Repos tab, repo scan and delete workers.
- `src/ui_repos.rs`: rendering of the Repos tab and the plain `--list-repos` table.
- `src/ui_branches.rs`: rendering of the Branches tab and the plain `--list-branches` table.
- `tests/flow.rs`: worktree integration tests with real git repos in temp dirs.
- `tests/branches.rs`: branch integration tests with real git repos in temp dirs.
- `tests/cli.rs`: runs the binary with a temp home: config commands, `--list-repos` and exit codes.
- `tests/repos.rs`: repo scan facts and guarded repo delete, with real git repos in temp dirs.
- `.github/workflows/release.yml`: builds the 4 targets on a `v*` tag and publishes the release.
- `LICENSE`: MIT license.
- `AGENTS.md`: notes for coding agents: checks, release steps, local test copy.
