# AVC

AVC is an experimental native version control system. Its goal is to let a team work together and recover its work without needing another VCS. Today it stores exact source snapshots and keeps earlier revisions when you amend or rebase. Git interoperability lets you bring projects in, collaborate with Git users, and export representable history. Git does not store AVC’s local history or unfinished work.

[Next design question](docs/roadmap.md#next-work): how cheaply can independent contributors prepare, recover and share changes without copying the repository or interrupting an editor? The comparison includes Git and native designs. The commands below use today's native implementation.

**Keep the original project and independent backups.** AVC is still `0.0.1`, with an unreleased repository format.

## Build and start

Use a current stable Rust toolchain. Linked worktrees and Git clone are supported on Linux and macOS. Git interoperability also needs stock `git` on `PATH`.

```sh
cargo install --locked --path .
```

Start in a disposable directory. For a native project, initialize AVC and name the first files to track:

```sh
cd my-project
avc --experimental init
export AVC_AUTHOR='Your Name <you@example.com>'
avc --experimental commit README.md src -m 'Initial commit'
```

Or open a [supported Git branch](docs/git.md#clone-one-git-branch) in a new directory:

```sh
avc --experimental git clone https://example.com/team/project.git project --branch main
cd project
```

Clone opens the current branch snapshot as a native project, with an attached `main` and a bound `origin/main`. It does not convert older Git ancestry, change the remote, or create a `.git` directory. A trusted absolute bare-repository path also works. Private HTTPS requires [explicit credentials per invocation](docs/git.md#authenticated-https-publication).

## Edit, review, and commit

```sh
avc status
avc diff
avc --experimental commit -m 'Fix parser error handling'
```

`status` shows the branch you're working on, saved changes, edits on disk, and untracked paths. Use `status --verbose` for exact IDs, the selection generation, and scan details. `diff` compares saved source with tracked files on disk; `diff --saved` compares the last commit with saved source. A plain `commit` reads tracked edits and deletions from disk again, so it can record edits made after `diff`. It leaves untracked files out. Pass paths to include new files or commit only part of the working directory. Use `commit --include-untracked` to include non-ignored new paths throughout the project. After committing, `avc diff --commit` shows what the commit changed without reading working files. Commits require `--author` or `AVC_AUTHOR` and a message. Paths are relative to where you run AVC; it finds the nearest enclosing `.avc`. Use `--repository DIR` to select an exact root instead.

To save exact bytes for review, run [`avc --experimental capture PATH`](docs/ux.md#review-an-exact-capture) or `capture --tracked` with `--experimental`. Use `capture --include-untracked` to review the whole project with the same ignore rules as `commit --include-untracked`. Follow the printed review and commit commands to work from that exact capture, even if you edit the files again. A plain commit refuses to replace a saved selection. Explicit directory scopes include all descendants except administration entries, even those hidden by `.gitignore`. Name files individually if you don't intend to include everything under a directory.

To commit only part of a captured text edit, review its numbered hunks and pick the ones to record:

```sh
avc diff --capture KEY --path src/parser.rs --hunks
avc --experimental commit --capture KEY --hunk 1 -m 'Handle quoted names' src/parser.rs
```

Repeat `--hunk` to pick several. The commit leaves working files untouched and keeps the full original capture for recovery.

## Work on another branch

Create a branch at the current commit with `avc --experimental branch new NAME`. The files you're editing stay in place. To return to a branch that isn't open elsewhere, switch in the same folder:

```sh
avc branch list
avc --experimental branch switch main
```

AVC checks the files that differ between the branches before changing them. Unrelated edits stay where they are. On Linux and macOS, the switch also handles additions, removals, and replacements of files, symlinks, and directories. See the [switch and recovery guide](docs/ux.md#switch-branches-in-this-directory) for limits and what to do after an interruption.

To put unfinished tracked edits aside, run `avc --experimental shelf save`. Use `avc shelf list` and [apply the shelf](docs/ux.md#put-unfinished-tracked-edits-aside) at its original revision or after advancing the branch, if the changes still fit. Add `--include-untracked` to save non-ignored new paths too, or use `shelf save PATH...` to name the paths to save.

To work on two branches side by side, open another directory:

```sh
avc --experimental worktree add ../parser-fix
cd ../parser-fix
avc --experimental branch new parser-fix
```

Rename a detached branch with `avc --experimental branch rename OLD NEW`. After merging a topic, `avc --experimental branch delete NAME` removes its local name if the attached branch contains its exact tip. Both commands keep the history and leave your files in place.

To bring an exact native commit into the branch you're working on, use [`branch advance REVISION`](docs/ux.md#fast-forward-the-branch-youre-working-on). It keeps your folder and refuses to merge divergent history or overwrite overlapping edits.

A linked worktree starts at the current commit by default. To start from a fetched or older commit, run `avc --experimental branch create NAME REVISION`, then `avc --experimental worktree add DIR --branch NAME`. This leaves your current branch and editor untouched. It shares history and refs, but not saved edits or the undo log. Use `avc branch path NAME` to find where an attached branch is open. Use `branch detach` before retiring the directory, then `worktree add ../resume --branch parser-fix` to resume its authored tip in a new directory. [Worktrees and branches](docs/ux.md#open-a-linked-working-directory) explain attachment, loss recovery, and how to make an independent fork instead.

## Share with another native project

On Linux and macOS, `avc push PEER`, `avc clone PEER DESTINATION`, and `avc pull PEER` exchange complete history with a trusted local project. Pull fast-forwards the branch you're working on in the same folder. Use `avc fetch PEER --into incoming/main` to inspect incoming commits without moving your branch or files. `avc ref compare incoming/main` counts native revisions ahead and behind the last local observation; `avc log --ref incoming/main --exclude REVISION` lists incoming commits outside your current revision's history. To take one native change without merging the incoming branch, use [`cherry-pick REVISION -m MESSAGE`](docs/ux.md#take-one-change-without-merging-its-branch). [See the local collaboration commands and limits.](docs/sync.md#share-between-independent-local-projects)

To collaborate across machines, [serve a repository over mutual TLS](docs/sync.md#share-across-machines). Clone, fetch, pull, and push accept an `avc+https://` endpoint and explicit TLS config. Use `avc ref list --peer ENDPOINT --tls-config FILE` to find a published branch or tag before cloning. Set the current branch's default with `avc --experimental peer add ENDPOINT --tls-config FILE`, then run `avc --experimental pull` or `avc --experimental push` without repeating the endpoint. Linked worktrees can use different defaults. If a push loses its response, `push-status` checks what the server recorded without uploading again.

If the branches have diverged, copy the incoming revision from the pull receipt or `avc ref show incoming/main`, then use `avc --experimental merge REVISION -m 'Merge incoming work'`. A clean merge records both parents and updates the same editor folder, keeping unrelated edits. If there are conflicts, use `merge --prepare REVISION` to save the typed alternatives without writing files. Resolve them, then `merge --finish PREPARATION -m MESSAGE` to record both parents and update the folder. See [native merge and conflict resolution](docs/ux.md#merge-in-the-current-directory).

## Share with a Git team

```sh
avc --experimental git push
avc --experimental git pull
```

`git clone` sets the attached branch's default upstream. Use `git upstream current` to inspect it, `git upstream use NAME` to choose a bound upstream for another branch, or `--upstream NAME` to override it for one command. Push sends the current commit, not later edits on disk or in the saved selection. It fast-forwards the bound branch and refuses if the last accepted Git tip is stale. To [publish a new branch for review](docs/git.md#publish-a-new-branch-for-review), add `--create refs/heads/NAME`. Pull fetches a verified snapshot and fast-forwards in the same editor folder. If a teammate advanced a commit you published, AVC keeps your native history and the teammate's exact Git commits along a supported linear advance. Unrelated edits stay in place; if an edit blocks the update, AVC keeps the fetch for review.

To inspect changes before moving any files, use `git fetch --upstream origin/main`, then `git update --upstream origin/main` when ready. Add `--rebase` to `git update` to replay unpublished linear commits; if it stops on a conflict, [prepare and resolve each step](docs/git.md#resolve-a-replay-without-leaving-the-editor). For a nonlinear Git advance that already contains your exact published head, [`git pull --merge`](docs/git.md#keep-native-history-after-a-teammate-advances-git) fetches and retains that head in an explicit merge in the current folder. [`git pull --merge --rebase`](docs/git.md#keep-the-shared-prefix-and-replay-unpublished-commits) also replays unpublished linear commits above a shared native prefix without leaving the editor folder. A Git branch enforcing linear history may reject either merge. See [Git collaboration and push recovery](docs/git.md#fetch-and-push-a-bound-branch) for scripting and lost replies.

To back out a published commit without rewriting the branch, run `avc --experimental revert REVISION -m 'Back out the change'` and push the new commit. This updates your working files in place, keeping unrelated edits. To prepare and review only the saved inverse, use `source revert` instead. [Reverting a change](docs/ux.md#revert-an-authored-change) covers conflicts and limits.

## Recover work

- [`avc --experimental restore --here PATH`](docs/ux.md#restore-one-file-in-the-editor-folder) restores one regular file in the current folder, even if you deleted it. It uses saved source unless you pass an exact `--revision`. If the file was present, the original bytes are available with `avc recover before-restore KEY`.
- [`avc --experimental recover displaced KEY PATH --to NEW_DIR`](docs/ux.md#switch-branches-in-this-directory) copies one regular file that a workspace move displaced, including later saves to its old inode. It does not replace the file in your editor folder.
- `avc history operations` lists recent local changes. `avc --experimental history undo` restores the most recent saved source and commit without rewriting files or remotes.
- [`avc recover list` and `recover capture`](docs/ux.md#recover-captured-work-into-a-fresh-directory) recover saved files after later edits or undo. From the primary worktree, add `--linked` to recover a capture even if its linked directory was lost. Use `history fork --capture KEY --to NEW_DIR` to open one of the current worktree’s captures as a separate writable project.
- Use [`avc backup create --output FILE`](docs/ux.md#back-up-the-local-repository) for a checked database snapshot and `avc --experimental backup restore --input FILE --to NEW_DIR` to recover it. Back up live files separately. Do not copy `store.sqlite` alone while the store is active: committed data can still be in the WAL.

## Limits and compatibility

AVC refuses older [database schemas](docs/storage.md#1-chosen-engine-and-store-ownership) unchanged. Keep the build that created your backups. [Selected-history export](docs/ux.md#resume-a-capture-in-an-independent-repository) can carry the selected source, authored ancestry, and Git origins into a fresh store. Git histories exported with the earlier experimental `AVCHIS02` framing are refused. It is not a full backup and does not carry branches, upstream bindings, receipts, worktree registrations, or live files. Plain `export` transfers source, not history.

AVC is for bounded repositories today: 16 MiB per object and 100,000 objects per closure. Buffered operations cap encoded payloads at 256 MiB. Revision verification and selected-history export and import do not have that aggregate byte limit, including when history carries Git-origin evidence. Native-only history receive reads payloads on demand, and direct Git export and push project long history using private scratch. SQLite WAL with full synchronization is the durability boundary, not a hardware or power-loss guarantee. See [storage limits and recovery](docs/storage.md) and the [supported Git subset](docs/git.md#available-local-round-trip). The native TLS service serves one configured repository; AVC does not provide managed hosting.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
uv run reference/check.py --vectors
AVC_REFERENCE_CHECK=1 cargo test --workspace --locked --offline
cargo test --release --workspace --locked --offline
```

The Python reference checks canonical objects and history exchange independently. Git tests use disposable local bare repositories and a loopback TLS fixture (`python3`, `openssl`, and stock Git), not hosted repos.

- [User workflows and command contracts](docs/ux.md)
- [Implementation status and release gates](docs/roadmap.md)
- [Architecture](docs/design.md), [canonical format](docs/format.md), [storage](docs/storage.md), [native sync](docs/sync.md), and [Git compatibility](docs/git.md)
- [Research and rejected alternatives](docs/research.md). The superseded prototype remains in [Git history](https://github.com/nijaru/avc/tree/af66a63898f383b596e4828199dc625a80e28a72), not a supported format.

MIT. See [LICENSE](LICENSE).
