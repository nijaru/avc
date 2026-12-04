# AVC user workflows and command/API contract

Run `avc --help` for current experimental commands. The ordinary workflows below distinguish available behavior from target behavior. [Architecture](design.md) owns invariants, [format](format.md) owns immutable data and merge rules, [storage](storage.md) owns recovery, [sync](sync.md) owns native remotes, and [Git interoperability](git.md) owns the Git adapter.

## 1. User mental model

AVC has **source**, **changes**, **unfinished work**, and **sharing**.

- A **source root** is an exact immutable snapshot, with typed unresolved conflicts when necessary.
- A **change** is an authored unit (stable ChangeId) with an exact immutable RevisionId; changed source, parents or metadata produce a different ID, while a no-op rebase retains it. A stack is an ordered group of specific change versions.
- A **work** is one resumable local effort, including pre-first-commit edits, with a base, a current selection and protected checkpoints. Naming is optional; distinct unfinished work cannot be identified solely by equal file bytes.
- A **checkpoint** protects captured bytes and exact scope privately; it neither tracks/publishes new files nor creates an authored revision. Explicitly protected unfinished work survives ordinary checkpoint expiry.
- A **remote ref** points to an exact authored revision. A push conditionally changes it after required object transfer. Tests and reviews bind exact candidate versions, not floating labels.
- The **filesystem** is mutable by other tools and cannot be assumed to be the same as last captured source; editor unsaved buffers, processes, dependencies and ignored environments are outside this guarantee.

By default, `status`/`log` operate locally; `show`/`diff` can read-through-fetch promised immutable data under configured online policy. None of these read-only commands creates commits, checkpoints, moves refs, runs hooks or discloses private source. Use `--offline` to forbid fetches.

### Release candidate: ordinary project work

AVC owns the project’s local history. Git is the path to an existing Git team, not a requirement for local edits or recovery. The release candidate must cover starting or cloning a project, selective commit, amend/rebase and conflict resolution, branch switching, fetch/update/push, and recovery from a mistaken local operation.

- Keep live files, saved source, and the last commit distinct. `status` shows both comparisons. The routine commit path records tracked edits or explicitly chosen paths without a capture step. It refuses to replace an outstanding saved selection. An explicitly captured selection can still be reviewed and committed by key without reading disk again. New files require explicit inclusion; ignore rules make discovery manageable, not secret-safe.
- Without `--repository`, commands use the nearest enclosing `.avc`. An invalid marker stops discovery rather than falling back to an outer project. `init` uses only the specified or current directory. Explicit path scopes for capture, status, diff, and worktree commit are relative to the current directory when AVC discovers the project; `--from` or `--repository` makes them relative to the specified directory. Whole-project defaults and stored-source paths such as `show PATH` remain rooted at the project. Scope paths cannot use `..`.
- Read the current generation at the start of a human command and still check it at publication. Keep explicit pins and retry keys for automation. Use the existing journal to identify and undo local operations; undo never reverts newer editor writes or remote publication.
- Switch branches in the directory your editor already has open. Use linked directories for simultaneous editing, and a fork for an independent copy. [Same-folder Git update](git.md#fast-forward-in-your-current-working-directory) can continue a supported linear advance after you publish native commits, without moving the editor or adding a merge. Use `recover workspace` to check the paths of a pending move and `recover displaced` to copy a displaced file. Stopping a workspace operation is not undo. Composed workspaces and native hosting are not local release requirements.

### Switch branches in this directory

Run `avc --experimental branch switch NAME` in your project. The target must not be open in another worktree. The current branch keeps its previous commit; the target's tip becomes the branch you commit to. Save your editor buffers and review `avc status` first. AVC refuses edits that overlap files it needs to change, untracked paths in the way, and saved changes you haven't committed. Unrelated live edits stay in place. AVC cannot see unsaved editor buffers.

On Linux and macOS, a switch can change executable bits, update symlinks without following them, and add, remove or replace files, symlinks and whole directories. When the recorded type changes, AVC moves both entries with one exchange. Before moving a directory aside, AVC checks all of its contents, including ignored files; move any extra files somewhere safe before trying again. It refuses to move hardlinked files or create names it cannot distinguish safely. Use `avc --experimental worktree add NEW_DIR --branch NAME` if a branch needs an unsupported change, or `avc branch path NAME` to find a branch that's already open elsewhere.

Switches move one file, symlink, or subtree at a time. After an interruption, `avc status` identifies the pending switch and its path map. Run `avc recover workspace` to check each planned path. It says `ready` when the path and staged replacement still match the before-state, `applied` when both sides match the intended result, and `blocked` otherwise. It also marks displaced regular files found in escrow, even if a late edit blocks resume. It counts each state and offers resume only if no path was blocked. These checks do not move files and are not one filesystem snapshot. Resume checks the paths again.

- `avc --experimental branch resume` finishes if each file still matches one of the recorded states.
- If a file changed since the switch started, inspect the files and use `avc --experimental branch abort` to stop. Abort keeps the old branch selected and doesn't undo any file changes or write over later edits. Review the resulting edits with `avc status` and `avc diff`.
- To recover a displaced regular file by its original path, run `avc --experimental recover displaced KEY src/main.rs --to ../recovered`. The destination must not exist, and none of its parent directories may be symlinks. The example copies the observed escrow bytes to `../recovered/main.rs` without replacing any existing files or changing the branch, lease, or escrow.
- The map in `.avc/switch-KEY/paths.txt` helps identify staged and displaced entries, including symlinks and directories. `recover displaced` uses the recorded move rather than that text file. It works after a completed, interrupted, or aborted move, but refuses an entry that was not displaced or is not an original regular file. An editor that still has the old inode open can write to it; save and close that buffer before recovering to capture its last save. AVC checks that the file stays stable during the read. AVC doesn't delete escrow automatically, and a database backup does not include it.

Use another switch to return to the previous branch after a successful switch. `history undo` cannot reverse a file switch. Use the AVC build that prepared a pending switch, or a newer compatible build, to recover it. An older build may refuse a move it could not have prepared.

A retained branch switch checks both complete source roots but keeps blob payloads only for entries it will move. Each root must fit within 256 MiB of canonical objects, even if it shares most of them with the other root. The two roots together can exceed 256 MiB; the changed entries must still fit within the 256 MiB closure and expanded file limits. A Git-free test switched between two 248 MiB branches with 48 MiB of combined changed entries, then resumed the return switch after an interruption. A separate test with 312 MiB of changed entries refused before moving files. The default build refuses moves over 512 changed paths; the fresh-store test build can move up to 1,024, with the same expanded-entry and byte limits. Opening the other branch with `worktree add --branch` puts its exact tip in a fresh directory and leaves the original editor alone.

In seven paired warm release runs on an M3 Max with 64 MiB of unchanged tracked files and one small changed file, median peak RSS for switching out and back fell from about 79 MiB per command on `cd036c8` to 15 MiB. When one 8 MiB file also changed, peak RSS fell from about 87 MiB to 31 MiB in five pairs. Both builds checked the same files and left an unrelated edit and an untracked draft in place. The timing ranges overlapped under concurrent host load; these runs establish a memory reduction, not a latency improvement.

### Put unfinished tracked edits aside

Save your editor buffers first. On an attached branch with no saved draft:

```sh
avc --experimental shelf save
avc --experimental branch switch another-branch
# Later, return to the original branch.
avc --experimental branch switch main
avc shelf list
avc --experimental shelf apply SHELF_KEY
```

With no paths, `shelf save` saves modified tracked paths and tracked deletions. To put non-ignored new files aside as well, run `avc --experimental shelf save --include-untracked`. This scans the whole project even from a subdirectory, follows the same project `.gitignore` rules as capture, and leaves ignored untracked files in place. If an excluded file would be moved along with a whole directory, the save refuses before any changes. Move the excluded file somewhere safe first, or select just the affected paths.

To shelve only a few paths, name them: `avc --experimental shelf save src/new.rs docs/draft.md`. A named directory includes its descendants, even ignored files, so check what it contains before selecting it. The project root and overlapping paths are refused. Paths are relative to the invoking directory. Only the selected changes are reset to their authored state; selected new files are moved out of the way. The shelf leaves the authored revision, saved source and branch attachment unchanged. The authored and shelved sources must each fit the 256 MiB source limit; they need not fit that limit together. The affected entries still have to fit the workspace move limits.

Use `avc diff --shelf SHELF_KEY --text` to see what was saved, including new paths and deletions. Add `--path PATH` to review one file or subtree. The comparison checks the shelf and its original authored source, even if you have switched branches. It does not read or change working files, predict how the shelf would apply, or show which files an interrupted save already moved.

Apply at the original revision or a descendant. At the original revision, AVC checks both retained sources and loads file contents for the move only where entries differ. After a pull or another advance, apply verifies the original source, the current authored source, and the shelf before merging them. Each input and the result must fit the 256 MiB source limit; they need not fit it together. Apply keeps blob payloads only for overlapping content merges and affected entries. Workspace move limits still apply. If the shelf conflicts with intervening changes or is already included, ordinary apply stops before writing. It also checks affected live paths for newer local edits. An identical tree on an unrelated revision isn't enough. Applying doesn't consume the shelf, commit the edits, or change the saved source. Review the restored live edits with `avc diff`.

For a conflict, run `avc --experimental shelf apply SHELF_KEY --prepare`. This saves the proposed application for review without writing live files. Preparation and finish check each retained source against the same per-source limit; finish also checks the saved resolution and the workspace move limits. Inspect `diff --saved` or `show PATH`, then [resolve the saved conflicts](#resolve-one-exact-conflict). Run `avc --experimental shelf finish PREPARATION_KEY` to write the resolved changes into this folder. The affected live paths must still match the authored source; unrelated live work stays in place. Finish restores the saved selection to the same authored revision and leaves the resolution as uncommitted edits on disk. To abandon the preparation or a resolution that makes no changes, use `avc --experimental shelf cancel PREPARATION_KEY`. Cancel doesn't write live files or drop the original shelf.

If a save or application is interrupted, use `avc status`, then `avc --experimental branch resume` or `avc --experimental branch abort`. Abort does not roll back file effects. A save that reached its lease appears in `shelf list` even if interrupted or aborted. To inspect or recover the exact shelved snapshot in another folder, use `avc --experimental restore --root ROOT_FROM_LIST --to UNUSED_DIR`. Use the printed request key with `avc receipt KEY` to check a lost reply. Exact retries do not touch files again. When retrying a save, repeat the same scope: `--include-untracked`, the same project-relative paths, or tracked-only. Changing the scope with the same request key is refused. Same-schema database backups retain the snapshot but not later writes to displaced inodes in escrow.

#### Local editor round-trip measurement

A separate round trip used a modified file, a deletion, and a non-ignored new file whose name also existed on the other branch. AVC (`38341de`) used `shelf save --include-untracked` and `shelf apply`; Git 2.56.1 used `stash push -u` and `stash apply`. Both switched branches twice. Jujutsu 0.47.1 used `jj edit` twice with independent working-copy changes above the two bookmarked commits. Each run verified the restored draft, original branch commits, unchanged assets and ignored editor file. AVC ran without Git in its path.

On the same M3 Max, five rotated warm runs with 64 MiB of unchanged assets took 421 ms (412–514) for AVC, 81 ms (78–83) for Git, and 124 ms (110–132) for Jujutsu. At 64 KiB the medians were 223, 82, and 116 ms respectively. Setup and final checks were excluded. Jujutsu retains a working-copy change, not a separately applied shelf; these are comparable editor outcomes, not identical recovery or retention guarantees.

A release CLI benchmark timed four commands in one directory: save tracked edits, switch to another branch, switch back, then apply without dropping the shelf. Git 2.56.1 used `stash push`, two `switch` commands, and `stash apply`. The fixture changed a small file and deleted another. Only a third small file changed between branches. Each run verified the restored edits, the retained shelf, the unchanged authored tip and directory, and the unrelated files, including an untracked note.

Median elapsed time in milliseconds, with min–max in parentheses. Nine warm trials per implementation in rotated order, on an Apple M3 Max, with independently initialized local projects and no Git in AVC's `PATH`. Setup and final verification were untimed.

| Unchanged tracked assets | AVC before single-pass shelf verification (`616d85d`) | AVC with single-pass shelf verification | Git 2.56.1 |
| --- | ---: | ---: | ---: |
| 16 × 4 KiB | 204 (180–234) | 196 (191–244) | 50 (48–53) |
| 16 × 4 MiB | 576 (571–579) | 537 (529–561) | 47 (47–55) |

In the larger fixture, removing a redundant closure verification pass reduced the median save from 222 to 189 ms. A second run with the same method compared `96e3f8f` against a build that verifies each stored record's identity during decoding, then checks its place in the source graph without hashing it again:

| Unchanged tracked assets | AVC `96e3f8f` | AVC with checked decoding | Git 2.56.1 |
| --- | ---: | ---: | ---: |
| 16 × 4 KiB | 196 (156–227) | 197 (159–216) | 49 (49–60) |
| 16 × 4 MiB | 544 (537–552) | 415 (406–428) | 47 (46–54) |

The smaller runs do not show a clear improvement. Git was substantially faster in both workloads. These commands produce the same checked working files, not the same recovery guarantees: AVC checks the owning source closure and retains a resumable lease and displaced files. These benchmarks do not test concurrent edits, crash recovery, or remote operations.

A separate seven-pair warm release test on an M3 Max timed only apply at the original revision (`fd3aab9` versus `1470ae6`). With eight unchanged 8 MiB assets, median peak RSS fell from 79.0 to 14.9 MiB. Elapsed ranges overlapped: 108.5 (98.9–147.3) versus 94.0 (90.7–102.8) ms. The 32 KiB fixture did not show a clear timing difference. Both builds restored the same edits and deletion without replacing the editor directory or changing unrelated files or the authored tip.

### Open a linked working directory

After the first commit, run `avc --experimental worktree add ../task` on Linux or macOS. The destination must be unused, with an existing parent outside any AVC project. It starts at the current authored revision, or the one specified by `--revision ID`. Saved changes and live edits in the original stay there.

Run `status`, `diff`, `commit` and `history undo` in the new directory as usual. A linked directory has its own selection and operation journal; keys still cannot be reused across the shared store. Commits and named refs are available from either directory, but commits do not move the other directory's head or a `ref set` alias. New worktrees start detached.

When opening a retained revision, AVC verifies the full source before creating the files, then reads each body from the same SQLite snapshot as needed. This does not raise the source or expanded-output limits. In five alternating warm release trials on an M3 Max, opening the same 240 MiB revision took 1.09 s median (1.06–1.13 s), down from 1.32 s (1.28–1.77 s); median peak RSS fell from 262 to 22 MiB. The original worktree's later edits stayed in place.

Keep both directories at their original locations. An interrupted add may leave the complete worktree without a reply; inspect the destination instead of deleting or overwriting it. [Database backup](#back-up-the-local-repository) includes the shared database but not working files. A restored copy does not take over links to the original. Use [a fork](#resume-a-capture-in-an-independent-repository) for a project you need to move or keep independently.

### Name a local branch

Run `avc --experimental branch new NAME` after the first commit. It starts the new branch at your current commit and leaves your files and saved edits in place. If you were on another branch, that branch keeps its last commit. The new branch follows this worktree's authored head when you commit, amend, rebase or undo. `avc status` shows its name; `avc branch list` shows the exact tips and which branches are attached. `avc branch path NAME` prints the directory where a branch is open after checking that the registration still matches. For example:

```sh
dir=$(avc branch path feature) && cd -- "$dir"
```

Use `--print0` for paths that cannot be printed as one plain text line. A detached branch has no directory to return; use `worktree add --branch` to open it. Branches are separate from `ref set` aliases and Git upstream bindings.

Run `avc --experimental branch detach` before giving up a worktree. It keeps the branch's last tip and leaves saved and live edits where they are. To resume in a new directory, run `avc --experimental worktree add ../task --branch NAME`. It publishes the directory before attaching; if attachment loses a race or isn't acknowledged, inspect the new directory with `status`. To attach in an existing detached worktree, run `avc --experimental branch attach NAME`. Attach refuses a different authored revision or a branch held by another worktree. Attach and detach never update files. `history select` requires a detached worktree, and `history undo` does not reverse attachments.

Detach before retiring a linked directory. If the directory is lost, or you restored its database backup, run `avc --experimental branch release NAME` from the primary project. It freezes the lost worktree's authored tip without changing either selection's source or any files. It refuses an intact original worktree. Use `worktree add --branch` to reopen the authored tip; this does not recover live edits or rebind the old directory.

### Start a branch from another revision

After fetching a revision, you can give it a local branch without switching away from your work:

```sh
avc --experimental branch create feature REVISION
avc --experimental worktree add ../feature --branch feature
```

Use the exact revision ID from `avc ref show NAME` or `avc log`. Creation doesn't attach the branch, move any files, or change what you've saved. Open it in a linked directory as above or use `branch switch feature` when you're ready to work on it here. If creation was interrupted, check `avc branch receipt KEY` or retry the same command with its printed `--request-key`.

### Rename or remove a local branch

Switch away from a branch (or detach it) before renaming it. From a branch that already contains a finished topic, you can remove the topic name:

```sh
avc --experimental branch rename old-name new-name
avc --experimental branch delete finished-topic
```

Delete verifies the detached branch's exact tip is in the attached branch's authored history, including either parent of a merge. A squash or rebase that replaced the tip does not count as merging that exact revision. Neither command touches files, published refs, or saved edits, and neither can take a branch reserved by an interrupted switch. To check an uncertain result, use `avc branch receipt KEY` with the printed key. The receipt keeps the old tip; to reopen it, run `avc --experimental worktree add NEW_DIR --revision ID`. You can reuse the old branch name. Replaying the original command with its request key does not change a new branch at that name.

## 2. Starting and cloning

**Available Git clone (Linux or macOS):** [`avc --experimental git clone URL PATH --branch NAME`](git.md#clone-one-git-branch) opens a fresh native project at a branch's current source. It starts a local branch and records `origin/NAME` for later fetch and push. The older Git ancestry remains a foreign boundary. Use `--commit` to require a particular fetched tip. [Fetch and push](git.md#fetch-and-push-a-bound-branch) use the named binding; fetch updates the recorded upstream snapshot, and push publishes the current commit under the last accepted Git tip. Neither touches working files.

**Available native clone (Linux or macOS):** [`avc --experimental clone PEER PATH`](sync.md) verifies the complete owning history of one named ref and opens an attached branch in a fresh directory. `PEER` can be a separate local project or an `avc+https://HOST:PORT` endpoint with `--tls-config FILE`. Native clone does not need Git.

**Available local Git subset:** `git import --git-dir DIR --commit OID --request-key KEY` imports one exact SHA-1 tip into an untouched store; `git export --git-dir DIR [--revision ID]` writes candidate objects, not refs. Both require `--experimental`. Native-born parentless history exports as Git roots without a prior import; known foreign anchors still require exact retained origins. Without an exact `--revision`, export requires selected source equal to the authored head. `git origins` reports retained foreign boundaries without contacting Git. The sparse-clone examples below are design targets, not available commands. See [Git](git.md#available-local-round-trip) for examples, metadata projection and portable Git-origin history. Selected-history restore needs neither Git nor network; subsequent export can reconstruct exact original current-source objects in an empty Git target without fetching foreign ancestors.

```sh
avc clone avc+https://source.example/org/mono --paths src/api/,Cargo.toml
avc clone avc+https://source.example/org/repo --no-checkout
avc clone URL --full
avc hydrate src/api/
avc hydrate --history=all
avc hydrate --all
```

`init` refuses an occupied or incompatible `.avc` directory; never silently migrate old recovery data. Existing unrelated project files remain untouched and untracked until selected. No fake initial authored commit.

`clone` pins the selected branch/ref's exact current version. **Native default:** current source fully materialized for normal repos, up to 64 first-parent revision metadata records, older history/blobs fetched when needed. `--paths` and `--no-checkout` use native authenticated sparse promises; missing promised objects are not deletions. `--full` obtains independently verified native closure for the explicitly selected refs, not every remote ref in existence.

**Git modes are distinct.** A normal Git URL converts *all current selected-tip source bytes* to native, with a clearly labeled **foreign ancestry frontier** where older Git history is not yet imported. A huge filtered Git checkout uses `avc clone --foreign URL --paths ...` to stay explicitly in **Foreign Git view** and permit Git-relative source operations. It does *not* claim an AVC BLAKE3 root; `avc convert-to-native` requires full selected current-source hydration, warns about scope and may refuse. `--full` on Git must resolve and retain the requested complete supported Git ancestry and native source or report an explicitly incomplete import; it cannot falsely claim full native history. A failed selective fetch never silently becomes a full monorepo download.

Default status includes mode, current work/base, modified/new/deleted count and coverage, checkpoint protection, missing/promised objects, and remote sharing *as last known*:

```text
Mode: Native (Git ancestry frontier at abc1234)
Work: parser-cleanup   Base: change:7bc, rev:2af
Files: 3 modified, 1 new (not selected)
Recovery: none; no background checkpoint policy enabled
Availability: current source complete, earlier history foreign/pending
Remote: origin/main last seen at abc1234 (not checked now)
```

An unknown remote/recovery state is shown as unknown, never as safely synchronized. Unreadable source/changed-during-scan is shown as incomplete, never clean.

### Inspect live paths

```sh
avc status
avc status --no-worktree
avc status --worktree src README.md
avc status --worktree --from ../editor-copy src/deleted.rs
avc status --tracked
```

`status` starts with the branch you're working on (or says when no branch is attached). **Saved changes** compares the last commit, or empty source before the first commit, with the saved source. **Changes on disk** compares saved source with live files. A path can appear in both sections: restoring the last committed bytes on disk does not un-save a capture. `--no-worktree` skips the disk comparison. Add `--verbose` to show the exact source and revision IDs, selection generation, and scan details. AVC verifies both retained roots, each within the [source limit](storage.md#fresh-store-large-blob-experiment), with a shared bound on metadata. Status checks stored and in-scope live file bytes but keeps only their content IDs and lengths for comparison. A live scan also checks the whole resulting source against its own limits, including paths outside an explicit scope. During integration preparation the live basis is the authored source, not the saved draft.

In seven paired warm release runs on an M3 Max, with 64 MiB of unchanged tracked files and one path with both saved and later edits, `status --no-worktree` reported the same changes while median peak RSS fell from 78.0 to 13.9 MiB (`b1da683` to `38341de`). The 32 KiB fixture showed little difference, and ordinary `status` memory use was unchanged. Host load varied substantially, so these runs do not establish a latency improvement.

After removing payload retention from the live scan as well, five alternating warm release runs on the same 64 MiB workload gave ordinary `status` the same output with median peak RSS of 14.0 MiB, down from 78.5 MiB on `34de319`. Median elapsed time was 314 ms (275–328), versus 329 ms (296–353); the ranges overlap. The 32 KiB fixture showed a much smaller memory difference. These runs show less retained memory, not a clear latency improvement.

In 24 alternating warm release pairs on the same machine, the large-blob test build used up to four workers to hash each blob of 4 MiB or more. On a 64 MiB fixture with one small edited file, median `status --tracked` fell from 97 to 49 ms, live `diff` from 120 to 71 ms, and an explicit one-file commit from 80 to 56 ms. The 4 MiB fixture, split across smaller blobs, showed no clear change. In 12 pairs at 288 MiB, tracked status went from 449 to 229 ms and live diff from 541 to 326 ms. Both builds checked the same bytes, produced the same comparisons and rejected an unrelated damaged blob. The default build now uses the same bounded hashing without changing its file or source limits. In 24 paired runs on the 64 MiB fixture, default-build tracked status went from 87 to 40 ms median, live diff from 100 to 53 ms, and one-file commit from 69 to 45 ms. These are local fixture timings, not a comparison with Git.

**Untracked** lists new names under tracked directories. A new directory is listed as one name; AVC doesn't descend into it or open other untracked contents. Status uses UTF-8 `.gitignore` files in the scanned tree, with nested rules overriding outer rules and no reinclusion under an ignored parent. It doesn't follow symlinked rule files or load global or Git-local excludes. Rules are bounded to 256 KiB and 4,096 lines per scan. `--tracked` omits discovery and skips reading ignore rules as policy. Tracked changes are shown regardless of ignore rules.

`--worktree PATH` inspects an explicit addition or a change between a directory and a file or symlink; without paths, `--worktree` scans the entire directory including new files. These explicit scopes do not apply ignore rules. Paths are relative to `--from`, which defaults to the project directory. A path scope limits the live comparison, not the saved section.

Status identifies unresolved conflicts in the authored revision and the saved source separately. If the source used for a live comparison contains conflicts and the scan fails, status still prints the verified saved comparison, reports that there are no live results, and exits with the scan error. Use `status --no-worktree` to inspect just the saved state or `show PATH` to inspect an exact conflict.

Status never captures or writes live files. Use `--verbose` or `--worktree` to see skipped administration paths such as `.avc` and `.git`. Status refuses unreadable, unsupported, or detectably changing input instead of reporting it as clean. It is not an atomic snapshot. A later capture reads live bytes anew; use `diff --text --capture KEY` to review the exact proposed commit.

## 3. Exact authoring and change editing

With `AVC_AUTHOR` set, use `avc --experimental commit -m MESSAGE` for tracked edits and deletions, or append relative paths to commit only those paths. New files require a named path or `--include-untracked`. A named directory includes all its descendants except administration paths, even if ignored. If you replaced a tracked directory with a file or symlink, name that exact path in `commit`. Naming just its parent won't drop the old descendants. A worktree commit refuses an unchanged candidate, unresolved conflicts, and outstanding saved changes. It observes files once for the commit, checks the selection generation, and publishes source and revision together. A preceding `diff` does not pin the bytes for a later commit.

Use `avc --experimental commit --include-untracked -m MESSAGE` to include tracked edits and deletions plus non-ignored new paths, including new directory contents. AVC reads only project `.gitignore` rules, without Git. An ignored directory can still contain tracked files: their edits and deletions are included. The flag scans the whole project and takes no paths; type changes that require an explicit path still refuse. To check the exact candidate before authoring, use `avc --experimental capture --include-untracked`, review the printed capture key, then commit that capture. These commands cannot see unsaved editor buffers.

To record an already-saved selection, use `avc diff --saved` and then `avc --experimental commit --saved -m MESSAGE`. Neither reads live files. If other processes also change the selection between commands, use a capture key to pin what you reviewed. After an interrupted human command, check `avc history operations` for the outcome before running another command.

**Exact saved authoring for automation:** `avc --experimental commit --author 'Name <email>' -m MESSAGE --expected-generation N --request-key KEY` authors the already-selected source, without scanning or changing files. `AVC_AUTHOR` can supply author identity. Init authors nothing; explicit empty/unchanged-source commits are allowed. Source edits preserve the last authored head, while commit advances it under the same generation. Identical retries return the original Revision/ChangeId/time; changed identity or cross-operation key reuse refuses. `avc log [--revision ID] [--limit N]` shows newest-first first-parent metadata (default 20); `status --verbose --no-worktree` shows the root, authored head (or `unborn`), and generation without reading working files. Metadata output escapes terminal controls. Default source `export`/`import` does not transfer this history. Explicit `export --history --output FILE` and `--experimental import --history --input FILE --request-key KEY` preserve the selected source and optional authored head with all native owning ancestry. Import requires an untouched initialized store. Reachable retained Git origins transfer with history; named refs, local generations, old receipts, instance identity, workspaces and derived Git maps do not. Selected-but-uncommitted source is preserved separately, not silently authored. See [storage §8](storage.md#8-export-backup-and-disaster-recovery) for wire scope and limits.

**Review and author a saved capture:** `avc diff --text --capture CAPTURE_KEY` compares the capture's exact source to its recorded authored parent (or empty source before the first commit), even after the selection changes. It shows the whole proposed commit, including work saved by earlier captures. To compare only what one capture changed, pass its two receipt roots explicitly. To review the current saved selection without a key, use `diff --saved`. `avc --experimental commit --capture CAPTURE_KEY --author AUTHOR -m MESSAGE` authors that capture only if its selection generation is still current. It does not reselect the capture or reread files. Even a later operation selecting identical bytes makes a new commit request stale. For an exact, retryable invocation, include `--request-key NEW_KEY` and reuse it only for that invocation. Use either `--capture` or `--expected-generation`, not both. For diff, use either `--capture` or two explicit roots.

**Commit selected text hunks:** capture the file, run `avc diff --capture KEY --path FILE --hunks`, then run `avc --experimental commit --capture KEY --hunk N -m MESSAGE FILE` with the numbers you want. Repeat `--hunk` to include more hunks from the same file. This works on one existing regular UTF-8 file with the same executable bit in the capture and the parent, under the text review limits. It refuses duplicate or unknown numbers, and a capture that no longer owns the selection. Numbers refer to that file and capture only; review again after making a new capture. The commit records only the chosen changes relative to the capture's authored parent, not other saved changes. Live files stay untouched, the full capture remains recoverable, and undo restores the pre-commit selection. Supply `--request-key` if you need to repeat the exact commit after an interruption.

**Available explicit merge parent:** add `--merge-parent REVISION_ID` to a saved commit (`--saved`, `--capture`, or an explicit generation) to author the selected candidate with ordered parents `[current head, explicit parent]`. Both must be distinct stored native revisions; unborn selection refuses. Compose/review source separately with explicit-base `source merge`, or select any other candidate. The flag records ancestry intent, not proof of successful composition: no base is inferred, and a candidate may omit the other parent's changes. Dirty, unchanged and conflicted source are allowed. Files and named refs stay unchanged. The receipt prints `merge-parent=ID`; kind, parent, expected generation and author/message bind retries. Undo restores that same pre-commit candidate and old head, not the source before composition. `amend` does not accept the flag; amending a merge preserves its exact ordered parents and ChangeId.

**Amend a saved change:** `avc --experimental amend` replaces the current commit with its saved source. It does not read or update working files. It retains the ChangeId, parents, author and message unless you override author or message. For a message-only edit, use `amend -m MESSAGE` without capturing files. The timestamp is new, and the predecessor remains available for undo. For an exact retry, specify `--author AUTHOR -m MESSAGE --expected-generation N --request-key KEY` (the pinned form also accepts `AVC_AUTHOR`).

**Undo a local operation:** `avc history operations` lists recorded selection changes in this worktree, newest first. It shows the request key, generation, and saved source and authored revision before and after each operation. Use `--before GENERATION` with the last generation shown for the next page; `--limit N` defaults to 20 and accepts 1–100. It does not show pending operations, independent reference updates or remote publications. `avc --experimental history undo` restores the most recent operation's prior source and head if that operation still owns the current selection. It leaves live files and remotes alone. Running it again immediately refuses rather than silently undoing the undo.

For automation or to reverse an undo deliberately, use `avc --experimental history undo OPERATION_KEY --expected-generation N --request-key KEY`. This form requires the operation and generation to match, and an exact retry returns its original receipt. Undo retains objects and advances the generation. Selected-history export does not transfer private undo receipts or superseded revisions outside its owning graph.

A write error on command output, such as a closed pipe, does not roll back an operation that already committed. Check `avc receipt KEY` when you know the request key. For local selection changes with a generated key, use `avc history operations` to check what happened before retrying.

**Single-change rebase:** `avc --experimental rebase --onto REVISION_ID` replays a clean selected change onto an exact known native revision, preserving its ChangeId, author/message, authored time and timezone. Its comparison source is the exact original parent's source, or empty source if parentless; the target becomes its sole parent. The original revision may have at most one parent. Selected source must equal the authored head's source; otherwise refuse without changing either selection. Do not silently drop selected-but-uncommitted source, auto-stash it or include it in a replay. Target ancestry containing the same ChangeId refuses, including self/descendant targets. No-op rebase onto the existing parent retains the exact RevisionId but advances generation and records a receipt. Both input owning history graphs and the result have explicit aggregate bounds; this is not incremental history traversal. Add `--expected-generation N --request-key KEY` together for an exact retry. Rebase does not change working files; start a new worktree at the rewritten commit before resuming live edits.

Amend and single-change rebase report unchanged/empty results explicitly; restack retains and prints every pair, including unchanged revisions. A differing conflicted comparison base may return `UnresolvedBase` without publishing an output; do not imply that arbitrary conflicted histories can already be rebased. Scoped history undo restores recorded selection values under a new generation, not old generation counters, filesystem bytes or remote refs ([storage §7](storage.md#7-operation-journal-and-retryundo)).

**Explicit capture:** `avc --experimental capture [--from DIRECTORY] PATH...` observes existing regular files or symlink leaves and atomically selects their pinned bytes, preserving unselected source and the authored head. Paths are relative to `--from` (default project directory), explicit and raw-byte-preserving on Linux and macOS. Add `--recursive` to include directory descendants, including new files and empty directories; `.` then selects the whole root. Symlinks remain leaves and are never followed. Review with `diff --text --capture CAPTURE_KEY`, then use `commit --capture CAPTURE_KEY` to author without rescanning. Cancel with scoped `history undo CAPTURE_KEY` before a later operation takes ownership. Cancellation authors nothing and leaves all live edits untouched. For exact retries, specify `--expected-generation N --request-key KEY` together. Those retries recover the original capture even after live files disappear. Receipts list the exact requested scope and inclusion/removal policy; capture reports observed counts, removed bindings and unobserved administration paths. The library exposes retained versioned observation witnesses separately. A damaged optional report warns without hiding a committed/recovered receipt.

Capture and live commit check the full saved source and the complete candidate. They hold small edits in memory and use private temporary disk space for larger edits. The commit uses those captured bytes without reopening the live files. For large changes, keep space in your system temporary directory or set `TMPDIR` outside the scanned directory. Source and observation limits are unchanged.

On an M3 Max with 64 MiB of unchanged assets and one small text edit, five alternating warm release trials reduced median peak RSS for named-file capture and commit from about 87 to 23 MiB. In a later comparison of whole tracked scans with 240 MiB of unchanged assets, peak RSS fell from about 263 to 39 MiB for both commands. Median elapsed times rose from 1.02 to 1.21 s for capture and from 1.06 to 1.12 s for commit. The commit timing ranges overlapped.

With 240 MiB of changed assets, median peak RSS fell from about 282 to 58 MiB for each command in three alternating warm release trials against `06e0b38`. The median elapsed time rose from 3.21 to 3.69 s for capture and from 3.29 to 3.51 s for commit. This trades temporary disk space and extra I/O for lower process memory; all trials checked the selected file bytes and left the live files untouched.

**Capture tracked changes:** `avc --experimental capture --tracked` rereads the same scope as `status --worktree --tracked`, including proven deletions. It takes no paths and does not combine with `--recursive` or `--remove-missing`. “Tracked” means present in the selected source, including previously captured but uncommitted files. To include both tracked changes and a new file, capture tracked changes first. Then capture the new file explicitly with the new selection generation and a fresh request key. Review and commit using the second key: that capture retains the earlier tracked edits too. A case-only rename needs an explicit addition of the new name; the old name is a deletion. For a tracked file replaced by a directory, use explicit recursive capture of that path instead.

To capture deletions with explicit paths, add **`--recursive --remove-missing`**. You may name a tracked missing path directly, for example `capture --recursive --remove-missing --expected-generation N --request-key KEY src/deleted.rs`: its existing parent's complete name listing proves absence without capturing modified or new siblings. An existing directory scope such as `src` still includes its full descendants. Each removal is reported, including that removing a directory binding drops its selected descendants. Ordinary `--recursive` still refuses missing selected bindings. Removal policy is part of retry identity, even if a particular capture removes nothing. A later file recreation cannot silently enter a commit of the pinned result. Scoped undo restores the old selected source, not deleted live files.

Explicit capture requires 1–1024 scopes and at most 64 KiB of requested path bytes. In leaf mode, directories refuse. Untracked missing requested paths, missing filesystem parents, unreadable selected paths, hardlinked regular files, unsupported selected types, detected races, explicit administration paths and symlink parents refuse without selecting partial results. With `--remove-missing`, a missing tracked file, symlink or directory requires an existing parent that can be fully enumerated; if that parent is also missing, select the tracked missing ancestor whose parent exists. Unselected sibling payloads and types do not enter a direct absence capture. To capture a file or symlink in place of a selected directory, name that exact path with `--recursive --remove-missing`. AVC checks that the exact basename is present, reads the new entry, and drops the old subtree from the selection. The report counts the new entry as an observation, not an absence; `diff --saved` shows the type change. Recursive scans preserve excluded administration source bindings, even if absent live. Deleting or replacing a subtree that contains such protected bindings or unresolved conflicts is refused. Explicit path scopes do not consult ignore rules. File permissions project to the owner executable bit; symlink targets remain raw leaf bytes. Witness checks are race indicators, not a claim that all files coexisted at one instant.

**Later interactive workflow (not implemented):**

```sh
avc commit --interactive -m "Split validation"
avc amend --interactive
avc rebase --onto main
```

To read a file from an exact commit without checking it out, run `avc show PATH --revision REVISION`. Add `--path-only` to check only the map nodes along that path and the file bytes. For a symlink this prints the saved link target, not the contents it points to. This mode won't list directories, inspect conflicts, or diagnose damage elsewhere in the source. Plain `show` still checks the complete source it reads, and `verify` checks the requested closure. Neither form of `show` reads live file contents.

In a local M3 Max test with a live edit and 64 MiB of unrelated tracked assets, reading one small file from a commit took 55.7 ms (53.5–57.8) with full-source `show`, 4.5 ms (4.2–4.7) with `--path-only`, and 6.2 ms (5.5–6.6) with Git 2.56.1 `show HEAD:PATH`. With 64 KiB of assets the figures were 9.5, 4.2, and 5.9 ms. Each result is the median of seven warm, rotated trials. All commands returned the same committed bytes and left the live edit in place. This compares one file read, not full-source verification or repository performance.

In the broader target workflow, default `commit` selects changed **tracked** files and proven deletions, but requires explicit path/interactive inclusion for **new** files; ignore rules are selection aids, not secret detection. Recursive directory deletion is conspicuously previewed and requires explicit selection. An unreadable path is not proof of deletion. Interactive file/hunk selection constructs and **pins an exact candidate** from captured bytes and recorded expected base; confirmation never rereads the working directory to silently include later edits. Cancellation authors nothing. Unselected edits remain live; unselected observed data may be privately checkpointed under explicit policy but isn't an unbounded permanent commit.

History rewrites create immutable new revisions; a no-op rebase can retain the existing one. Amend/rebase preserves the logical ChangeId while `revision` references remain exact. A change may become **empty** when its result is already present on the new base: report this explicitly, retain the old immutable revision under scoped undo protection, and do not promise that a later rebase will automatically reconstruct latent edit intent from an empty source diff. Split/fold creates explicit new identities and mappings. Shared refs never automatically follow a local rewrite. `history undo` conditionally returns the scoped *local history selection*; it does not claim to revert current filesystem files or remote publication.

### Review changes

`avc diff` compares saved source with tracked files on disk, not unsaved editor buffers. During integration preparation, it compares the pre-operation source with disk instead of comparing the draft with disk. `avc diff --path PATH` reads only that live scope and can show a new file; `--path .` explicitly scans the whole directory, including new files. Live review checks the full retained source and live candidate. It holds small edits in memory and uses a private temporary file for larger edits, so rendering never rereads the live paths. For a large review, leave space in your system temporary directory or set `TMPDIR` to a directory outside the workspace. `avc diff --saved` compares the last commit (or empty source before the first commit) with the current saved source without reading live files. Both human review forms label the comparison and leave the selection unchanged. Explicit source pairs, `--capture`, and `--shelf` keep their typed output.

After authoring, run `avc diff --commit` to review the current commit, or `avc diff --commit REVISION` for an exact revision from `log` or a receipt. The comparison uses the first parent, including for a merge, or empty source for an initial native commit. It ignores both the saved selection and files on disk. An imported Git snapshot with no retained native parent is a boundary: review its patch in the original Git repository. Add `--path PATH` to narrow the display; both complete source roots are still verified.

In five alternating warm release runs on an M3 Max with one small edit and 64 MiB of unchanged assets, named `diff --path FILE` had the same output and median peak RSS fell from 85.7 to 21.9 MiB. Elapsed ranges overlapped. A later paired comparison of plain `diff` reduced median peak RSS from 86.0 to 38.0 MiB, with a higher elapsed median: 303 ms (273–304) to 334 ms (314–365). At 240 MiB the memory medians were 262.2 and 38.1 MiB; elapsed medians were 1.15 and 1.25 s with overlapping ranges. Both builds printed the same changes. The whole scan still reads and compares unchanged files; named review avoids walking unrelated live paths.

With 240 MiB of changed assets and one small text edit, plain live `diff` and `diff --path .` returned identical output to `63e9969` in five alternating warm release trials. Median peak RSS fell from about 246 MiB to 23 MiB for each command by using temporary disk space. For plain `diff`, elapsed medians were 1.100 s (1.068–1.492) and 1.118 s (1.082–1.265). The 64 MiB unchanged-assets fixture with one small edit still used about 38 MiB for the whole scan and 22 MiB for the named file.

On a local M3 Max, a small text edit followed by `status`, `diff --path FILE`, and `commit … FILE` took 207 ms (205–209) with 64 MiB of unchanged tracked assets, down from 302 ms (299–304) on `08ef625`. The commands still check every retained source object they use and verify the candidate's complete owning graph. The candidate check no longer rehashes immutable bytes already checked in the same command. At 64 KiB of assets the medians were 34.7 and 35.1 ms, with overlapping ranges. These are seven alternating warm trials per build. Each trial checked the review output, committed bytes, unrelated live note and editor directory. Final verification checked the history and unchanged assets. The test did not include a network or compare against Git.

In a separate local drill, [AVC `e9b8201`](https://github.com/nijaru/avc/commit/e9b8201ade21da4e2f0a2ed92a3e9c50b0969a38) took a median **91.7 ms (89.9–94.3)** for edit → capture → text review → commit, versus **57.0 ms (33.9–61.6)** for Git 2.56.1 using `add -A` and `diff --cached`. The M3 Max fixture started with 156 AVC source files (3.79 MB), an ignored 8 MiB cache and no Git on the native command path. Each of seven interleaved warm trials modified a tracked file, deleted another, and added a file in a new directory. Both reviews showed the new text, and both commits excluded ignored outputs and a later editor save. Setup and independent verification were untimed. Capture and review accounted for most of the gap. This is one local comparison, not a claim of Git performance parity.

An earlier review change shared immutable payloads between the two complete source checks. On the same editor loop, compared with AVC `067f3f0`, the median fell from **89.8 to 82.7 ms** without extra assets and from **369.5 to 274.8 ms** with 64 MiB of unchanged tracked assets. The 64 MiB text review itself fell from 155.2 to 63.4 ms. These were seven alternating warm trials per build and size with the same capture, line output, authored bytes and later live edit; this comparison is between AVC builds, not against Git.

On a 64 MiB fixture with one small text edit, retained review (`--saved`, `--capture`, `--shelf`, and explicit roots) reduced median peak RSS from 85–86 MiB on `182096c` to about 22 MiB in five alternating warm release trials. Output matched exactly. The timing ranges overlapped, and the test did not measure live `diff`.

### Review incoming history before merging

`avc log` starts at the current authored head and follows first parents. To see all native revisions brought in by a merge, use `avc log --all-parents`. To inspect an incoming ref without switching branches, exclude your current revision and its ancestors:

```sh
avc log --ref incoming/main --exclude YOUR_REVISION
avc log --branch review --all-parents --limit 10
```

`--exclude` follows both parents even without `--all-parents`. You can start from an exact `--revision`, a local `--branch` (even one open in another worktree), or a native `--ref`. The graph view lists descendants before ancestors, shows shared revisions once, and stops at the native side of a Git import. The limit controls display; the graph view checks all reachable revision metadata for both tips within the history budget. It reads no file bodies and is not a substitute for `verify`.

For a quick summary, run `avc ref compare incoming/main`. It reports the exact local ref generation and authored head, and counts revisions reachable only from the head (`ahead`) or only from the ref (`behind`). It follows both parents and counts shared ancestors once. This is a comparison of the last locally recorded tips, not a network query. It does not inspect saved or live changes, verify file bodies, or infer ancestry across opaque Git snapshots. Distinct Git snapshots can show `state=diverged ancestry=native` even if stock Git proves a fast-forward.

### Find when a path changed

Run `avc log --path src/parser.rs` to see revisions that changed that exact path. You can use the same `--revision`, `--branch`, `--ref`, and `--exclude` filters. For each revision, including a merge, AVC compares its binding with its first parent. Mode changes count; a directory matches when any binding in it changes. Renames appear as separate removal and addition paths, not as a followed file identity. An imported Git snapshot marks the boundary of native history, even if the path is absent there.

This reads authored metadata and the checked map routes, not working files or file bodies. It cannot verify that the referenced file bytes are available. A conflict above the path leaves the binding unknown, so the command stops rather than claiming an absence. `--limit` counts matching revisions, within fixed scan and map-read limits.

### Find where a line came from

Run `avc blame src/parser.rs` to annotate the file at the selected authored revision, or pass `--revision REVISION` to inspect an older version. Each row lists the current line number, the revision and original line number, the recorded author, and the quoted line. Saved edits and working files are not read.

AVC compares the same path with each first parent using the line matcher from `avc diff`. Lines brought in by a merge are attributed to the merge if they did not match its first parent. Renames are not followed; a file recreated at the same path starts a new history. `[Git boundary]` marks lines already present in an imported snapshot. It does not identify their original author. A required corrupt, conflicted, binary, or over-budget input causes the command to refuse without printing partial results.

### Take one change without merging its branch

```sh
avc log --ref incoming/main --exclude YOUR_REVISION
avc --experimental cherry-pick REVISION -m 'Backport the parser fix'
```

Use an exact native revision with one parent. AVC applies the source difference from that parent to the chosen revision, against the branch you're working on. The result has a new ChangeId and only your previous head as parent. Earlier commits on the incoming branch aren't brought in. Use `--author` or set `AVC_AUTHOR`.

The command keeps the editor folder and unrelated live edits. Like editor `revert`, it gives each source its own 256 MiB budget and separately bounds the files it will move. It refuses pending saved edits, overlapping live edits, and a no-op. On a conflict, it leaves the branch and files alone. To save and resolve the candidate:

```sh
avc --experimental cherry-pick --prepare REVISION
avc diff --saved
avc show PATH
avc --experimental source resolve PATH --expect CONFLICT --file SEPARATE_FILE
avc --experimental cherry-pick --finish PREPARATION -m 'Backport the parser fix'
```

Use the preparation key printed by the command or shown by `avc status`. While resolving, live files are compared with the prior authored source, not the saved conflict. If you want to discard the candidate, run `avc --experimental cherry-pick --cancel PREPARATION`; this also leaves live files alone. If your resolutions leave the source unchanged, cancel rather than finish.

After an interruption during file application, use `branch resume` to finish the exact move or `branch abort` to release the lease without reversing any file moves. To recover a lost reply, use `avc receipt KEY` or retry the same subcommand and arguments with the printed `--request-key KEY`.

### Revert an authored change

Use this when you want a new commit that backs out an earlier one, rather than moving the branch back or rewriting history:

```sh
avc --experimental revert REVISION -m 'Back out the parser regression'
```

The target must be an exact single-parent native ancestor of the attached branch. Either parent of a later merge can lead to that ancestor. AVC reverses the change, not the entire snapshot, and makes a new commit with the previous head as its sole parent. The working directory stays open and unrelated edits stay in place. The remote is unchanged until you push.

An outstanding saved selection, an unchanged result, or an edit that would be overwritten stops the operation before it changes files. If file application is interrupted, use `branch resume` or `branch abort`; abort does not reverse any moves already made. To recover a lost reply, use `avc receipt KEY` or retry with the printed `--request-key KEY` and the same revision, author and message. To undo a completed revert with another commit, revert the new revision.

If later changes conflict with the inverse, nothing moves. To resolve the inverse and still finish in this folder:

```sh
avc --experimental revert --prepare REVISION
avc diff --saved
avc show PATH
# Resolve each conflict using its exact ID; the resolution file is separate.
avc --experimental source resolve PATH --expect CONFLICT --file RESOLVED_FILE
avc --experimental revert --finish PREPARATION -m 'Back out the parser regression'
```

Use the preparation key from the command or from `avc status`. Preparing and resolving do not move the branch or write working files. Use `revert --cancel PREPARATION` to discard the saved inverse without touching live files. If you resolve it back to the current authored source, cancel rather than finish.

For review without reserving a preparation or applying any live changes, use the saved-source command:

```sh
avc --experimental source revert REVISION
avc diff --saved
avc --experimental commit --saved -m 'Revert the parser regression'
```

`source revert` reverses the change from the named revision's parent to that revision, keeping unrelated later changes. The target must be a native ancestor of the current head with exactly one parent. Merge commits, roots and foreign import snapshots are not accepted. It refuses an outstanding saved selection and a revert that changes nothing.

The command only saves source. Working files, the current commit and the remote are unchanged. If later changes overlap the inverse, [resolve the saved conflicts](#resolve-one-exact-conflict) before committing. This form never updates the working files. Cancel a just-saved revert with `avc --experimental history undo`. Supply both `--expected-generation` and `--request-key` for an exact retry, or omit both.

### Review an exact capture

```sh
avc diff --text --capture CAPTURE_KEY
avc diff --text --capture CAPTURE_KEY --path src/parser.rs
avc diff --text BEFORE_ROOT AFTER_ROOT
```

Use the capture key to review the whole change from the authored parent to the saved source. Use the two receipt roots instead to inspect just that capture's effect on the selection. Without `--text`, these commands show typed entries and object IDs. `--text` adds changed lines for regular UTF-8 files and labels skipped content, such as binary files or comparisons over the work or output budget. Tabs, controls and non-LF endings are escaped; this is for review, not for applying a patch. The typed diff shows a whole added or removed directory as one binding. Text review also walks its entries, up to 4,096 expanded bindings per command. It reports when it skips a subtree at that limit. Narrow the review to a descendant with `--path`; both complete sources still have to verify. Exact roots, captures, shelves, and `diff --saved` each use a separate closure budget for each side. They verify unchanged files without retaining their contents, and load file bodies as needed for text review. If an ancestor is a file or conflict, review that ancestor rather than trying to look through it.

### Atomic linear restacking

**Available:** `avc --experimental restack --base OLD_REVISION --onto NEW_PARENT` replays the selected head's nonempty linear descendants of the exact old revision, excluding that base. Selected source must equal the authored head's source. Each included revision must have exactly one original parent; a merge or imported Git anchor is allowed as the excluded base or new parent, not as a change to flatten. An unrelated base, empty range, repeated ChangeId within the range, or any range ChangeId already in the new parent's native ancestry refuses. Foreign Git ancestry is not expanded or certified.

Replay uses each revision's **original** comparison-parent source, the previous rewritten result and its original source. It preserves ChangeId, author/message, timestamp and timezone, retains empty changes, and never reconstructs intent lost from an earlier snapshot diff. Genuine typed conflicts may survive; a late `UnresolvedBase`, missing object or resource refusal publishes nothing. Each of the three inputs and the result has its own source budget: 256 MiB by default, 512 MiB in the experimental large-blob build. Metadata, objects and graph work are also bounded ([storage §2](storage.md#2-sqlite-authority-and-local-record-model)). For `--here`, AVC separately checks the file delta and loads file contents only for entries it will move.

The entire range publishes under one source/head generation and receipt. Output includes `base=ID onto=ID rewrites=N` followed by oldest-first `Rewrite: OLD -> NEW` lines, also available from `receipt KEY`. A valid no-op onto the old base keeps exact IDs but still advances generation. Kind, base, new parent and expected generation bind retry identity; an exact retry returns the original complete mapping before current-state or graph-health checks. The checksummed local mapping is accepted-operation metadata, not a new health certificate, and history export omits it. Undo restores the exact whole before-selection under a new generation. No files or named refs move, and independent ref updates do not stale this source-generation operation.

To put the replayed changes into the folder already open in your editor, add `--here`:

```sh
avc --experimental restack --here --base OLD_REVISION --onto NEW_PARENT
```

Use this to replay unpublished work after a divergent pull. Choose the exact common revision to exclude and the exact incoming revision to replay onto. It requires an attached branch and accepts up to 64 native revisions. It stops before writing if the new parent equals the old base or a changed path has an obstructing live edit. Paths outside the resulting file changes stay untouched. The branch moves only when the workspace update completes, and nothing is pushed.

If you want to fetch and replay in one command, use `avc --experimental pull --rebase`. It finds the unique common ancestor of the exact fetched and local tips. It does not replay anything if the local branch can fast-forward or already contains the incoming revision. Use it only for unpublished work; AVC cannot check copies on other peers.

If the replay reports a conflict, save the first unresolved step without touching live files:

```sh
avc --experimental restack --here --base OLD_REVISION --onto NEW_PARENT --prepare
avc diff --saved
avc show PATH
avc --experimental source resolve PATH --expect CONFLICT --file SEPARATE_FILE
avc --experimental restack --here --continue PREPARATION
```

Use the preparation key printed by the command or shown in `avc status`. Continue takes the saved resolution for this exact commit. If it finds another conflict, use the new preparation key. The authored tip and working files don't change until AVC can apply the complete replay. Cancel with `avc --experimental restack --here --cancel PREPARATION` to restore the saved source without touching working files. None of this requires Git.

If the final workspace update is interrupted, use `avc --experimental branch resume` or `avc --experimental branch abort` in the same folder first. Abort doesn't undo file effects already applied. The receipt retains the old and new revisions, but `history undo` does not reverse this workspace update. Use `avc receipt KEY` or retry with the exact arguments and request key after a lost reply.

### Pin a release or rollback point

Use the exact authored revision you want to keep. A tag does not move the branch or write files:

```sh
avc --experimental ref tag v1.2 --revision REVISION
avc ref show tags/v1.2
```

Tags in the `tags/` namespace cannot be moved or deleted, including by push. Use a new name if you chose the wrong revision. A tag records the revision, not a build, signature, or release announcement. For an explicit lightweight tag exchange with a local bare Git repository, see [Git tags](git.md#exchange-lightweight-tags).

### Local named revision references

**Available:** `avc ref show NAME`, `avc ref list [--after NAME] [--limit N]` and `avc --experimental ref set NAME --revision ID --expected-generation N --request-key KEY`. A name aliases an already-stored NativeRevision, including an imported Git anchor; a source-root ID is not a revision target.

Use expected generation **0** to create a name. Each accepted set advances that name's generation by one, even when the target is unchanged under a new request key. Its generation is independent of selected source/head and every other name. Ref set never changes those selections, writes files or publishes a Git ref. Commit, amend, rebase, restack and undo do not advance names automatically. No name is created by init, and there is no current branch, checkout, deletion, rename or ref undo.

Names contain 1–1024 UTF-8 bytes and preserve exact case and normalization. Slash-separated segments must be nonempty and cannot be `.` or `..`; whitespace and control characters are rejected. This is a flat logical namespace, so `a` and `a/b` may coexist. Names are not filesystem paths or Git ref names. Output escapes names and request keys.

List defaults to 20 names, with a maximum of 100,000 and an empty result for limit 0. Names use exact UTF-8 byte order. `--after` is an exclusive name cursor and need not name an existing ref. Each page is one metadata snapshot, not a persistent snapshot across pages.

Request keys share the namespace used by source/history operations. Ref identity is name, target revision and expected ref generation; changing any of them or the operation kind refuses key reuse. An exact retry or `receipt KEY` returns the original before/after outcome after later moves, rather than the current `ref show` value. Fresh set checks revision metadata and direct dependency presence, not every historical file. Show/list and recovered receipts are metadata-only, not target-health certificates.

Neither source-only nor selected-history export includes these names or unrelated named tips. They remain local aliases, not a complete repository backup or synchronized branches. [Storage §2](storage.md#independent-named-revision-references) owns the journal and generation constraints.

### Checkout-free revision selection

**Available:** `avc --experimental history select --revision ID --expected-generation N --request-key KEY` replaces selected source/head with an exact already-stored revision's source and ID. Use the **selection generation** from `status`, not a named ref's generation. Obtain an exact ID from `ref show NAME` when starting from a saved tip; later movement of that name cannot change the chosen ID. There is no current-branch association or automatic ref advancement. A later commit parents the selected revision. Files, Git state and named refs remain untouched.

Current selected source must equal the checked authored head's source. An unborn selection must be the canonical empty Map. Otherwise selection refuses selected-but-uncommitted source, including a same-target request: commit it or undo its current source operation first. There is no implicit discard or stash. This guard concerns **stored selected source**, not live filesystem cleanliness. Live edits and untracked files are neither read nor changed. Clean authored conflicts remain exact conflicts, not fabricated resolutions.

Fresh selection verifies target Revision metadata, direct dependency presence and the complete bounded **current source closure**, not all historical sources or Git-origin metadata. Same-target selection under a new key still advances generation without creating objects. Identity is operation kind, exact target ID and expected selection generation in the shared request-key namespace. Identical retries and `receipt KEY` recover the original outcome after later selections, dirty source or target damage; they are not payload-health certificates.

`history undo SELECT_KEY --expected-generation AFTER_GENERATION --request-key NEW_KEY` restores the recorded before-source/head only while the select operation owns the current selection/generation. Undo itself advances generation and can be undone under the same rule. Restoration revalidates its destination: selecting away from damaged old source may succeed, but undoing back to that damaged source refuses. Existing exports keep their selected-source/history scope and omit local selection receipts and named refs.

This is not the filesystem `switch`, workspace or recovery workflow below.

## 4. Switching, checkpointing and recovering

### Back up the local repository

Run `avc verify --storage` to check the database without making a copy. It scans one committed snapshot, including records outside your current branch, and checks SQLite integrity, foreign keys, native object bytes and direct dependencies. It does not check live files, each historical root in context, or Git origin evidence. Use `avc verify --root REVISION` to check one revision's complete native ancestry and source instead.

```sh
avc backup create --output ../project-backup.sqlite
avc --experimental backup restore --input ../project-backup.sqlite --to ../project-recovered
avc --repository ../project-recovered status
```

Use unused paths for the backup and destination. The snapshot includes the database's committed selection, history, refs, receipts and private captures, even when those transactions still live in the WAL. It does not include uncaptured edits, working files, credentials or the rest of your environment. Keep it private and make a separate backup of ordinary files. To reopen stored source beside the recovered repository, use `restore --to NEW_DIR` from that repository.

This recovers the same local repository identity with the same physical schema, not an independent clone or a portable exchange format. For sharing selected history or carrying it to another schema, use `export --history`. Never substitute a raw copy of `store.sqlite`. Restore does not overwrite anything; if interrupted, inspect the new directory and retry at a different path.

Backup and restore check all stored rows and verify the saved and authored sources separately without loading either source's file bodies all at once. In five alternating warm release trials on an M3 Max with 240 MiB of assets, both commands' median peak RSS fell from 268 to 27 MiB. Timing ranges overlapped.

### Recover a superseded revision into a fresh directory

After an amend or rebase, the old revision may no longer appear in `avc log`. Run `avc history operations`, find the operation, and copy its `before-revision`. Use `avc receipt KEY` to inspect the request, then run `avc --experimental restore --revision REVISION --to ../recovered` with the old revision. To recover the saved source instead, pass `--root` with the `before-root` from the list. They can differ: before an amend, the saved source can already include edits that haven't been authored. Restore verifies the source and requires an unused destination; it does not undo the operation or change your working files.

### Recover captured work into a fresh directory

```sh
avc recover list
avc receipt "$capture_key"
avc --experimental recover capture "$capture_key" --to ../recovered
```

`recover list` lists committed capture request keys, their selected root and generation, and the authored head at capture (`unborn` if none). It returns a page in exact key byte order: default 20, maximum 1,000, with an exclusive `--after KEY` cursor. Keys are escaped for display; pass the original exact key. The list describes recorded captures, not the health of the bytes. Use `receipt` to inspect the original scope.

Recovery verifies the complete source the capture selected, including any previously selected siblings outside the capture scope. It uses the receipt's root even after undo, later edits or removal of the original directory. It cannot recover uncaptured live edits. Only an absent destination with non-symlink parents is allowed. Unresolved conflicts or damaged source refuse before creating it. If output fails partway, AVC leaves the new directory for inspection; it does not overwrite, resume or clean it up on retry. No commit, ref, current selection or workspace changes. The output is ordinary files, not a repository or history export.

Both `restore --to` and `recover capture --to` verify the whole source before creating the output directory, then read each file body from the same SQLite snapshot. The source and expanded-output limits are unchanged. In five alternating warm release trials on an M3 Max, both commands' median peak RSS fell from 262 to 22 MiB for a 240 MiB source. Revision restore took 424 ms median (417–460 ms), down from 519 ms (471–532 ms). Capture recovery took 458 ms (451–479 ms), down from 542 ms (527–682 ms).

If you can no longer open a linked worktree, run these commands from the primary worktree (or a restored backup of its store):

```sh
avc recover list --linked
avc --experimental recover capture "$capture_key" --linked --to ../recovered-task
```

`--linked` looks only at captures made in linked worktrees. It does not open or reattach the original directory, change branch ownership, or let the primary commit or undo another worktree's capture. Recovering a capture does not include edits made after it was recorded.

### Resume a capture in an independent repository

Use a committed capture key from `recover list` to open its exact selected source and the authored ancestry it had at capture:

```sh
avc --experimental history fork --capture "$capture_key" --to ../resumed
# Edit ../resumed/path/to/file.
avc --repository ../resumed status --worktree path/to/file
avc --repository ../resumed --experimental capture --from ../resumed \
  --expected-generation 1 --request-key capture-edit path/to/file
avc --repository ../resumed --experimental commit --expected-generation 2 \
  --request-key finish --author 'Example <example@example.test>' -m 'Finish saved work'
```

If the saved bytes are already ready, commit them at generation 1 without a new capture. To start a separate task from an authored snapshot instead, use `history fork --revision ID --to NEW_DIR`. Neither form reads current live files or changes the original selection, refs or live files.

A fork verifies the complete transferred history and materializes the exact source in a separate writable project. The new store has its own identity, selection at generation 1, and import receipt (`fork`). It does not inherit names, upstream bindings, or private receipts. Retained Git origins in the copied history are preserved; [native history return](#return-a-finished-native-revision) still requires native-only ancestry.

On Linux and macOS, choose an unused path outside the source project under an existing trusted local parent. AVC prepares the files and database together and publishes them by a single no-replace directory rename. Existing paths, including symlinks and empty directories, are refused. Conflicts, damaged history and top-level administration bindings (`.avc` or `.git`) refuse without publishing. If interrupted, the destination is either absent or a complete project with an uncertain acknowledgement. Check its exact selection with `status` and verify the expected root before using it; a retry never replaces it. A leftover private `.avc-fork-*` directory can be removed after confirming the command is no longer running. This is not a linked workspace or power-loss qualification.

A local fork copies verified records into a fresh store of the same schema, without a temporary history archive. A disposable [large-blob build](storage.md#fresh-store-large-blob-experiment) forked nine revisions containing 288 MiB of distinct blob payloads and verified all nine in the new store. To move the capture between machines, use `export --history --capture KEY`, then initialize a fresh store, `import --history` and `restore` separately. The portable stream limits still apply. That sequence has the usual export, import and restore failure boundaries.

### Return a finished native revision

After committing in the independent repository, check `status` there for its exact authored Revision ID and export the clean selection to a new file. In the original repository, use `ref show incoming/task` to check the name's generation if it exists:

```sh
avc --repository ../resumed export --history --output ../finished.avc
avc --experimental history receive --input ../finished.avc \
  --revision "$finished_revision" --into incoming/task \
  --expected-generation 0 --request-key receive-task
avc ref show incoming/task
```

Generation 0 creates the name; updating an existing name requires its current generation. A stale generation, corrupt input, mismatched revision, dirty bundle or Git-tracked destination refuses without changing the ref or admitting objects. The bundle must be native-only and every parentless revision must already exist here without a retained Git origin. A newly authored root from an unborn capture does not share history and will be refused.

In the [large-blob test build](storage.md#offline-large-blob-history-bundle), add `--large-blobs` to both export and receive to exchange native history with blobs up to 32 MiB. In a Git-free trial, two separate workers restored the same pinned input, changed it independently, and returned distinct revisions under separate names. The unrelated branch wasn't copied, a stale receive couldn't replace an existing result, and the original editor kept its unpublished changes.

Use the same bundle, pin, name, generation and key after an uncertain response. The bundle is verified again, but the receipt describes the original update, not the current tip or a fresh verification of stored objects. Read `receipt KEY` to inspect the recorded update or `ref show NAME` to see where the name points now.

Receiving is local and offline. It moves only the named reference, without requiring a fast-forward. It does not select, materialize or merge anything; dirty selections and live files stay as they were. The pin identifies the revision's content, not the author or sender. Review against exact revision IDs, then [compose and author a merge](#compose-a-native-merge-from-exact-revisions) separately when ready.

### Fast-forward the branch you're working on

Use the exact revision printed by `ref show incoming/task`:

```sh
avc --experimental branch advance "$finished_revision"
```

This keeps the branch and directory open in your editor. AVC verifies the received revision's complete native history and requires your current commit to be its ancestor. If the histories diverged, it stops without merging or moving the branch. Saved but uncommitted changes block the advance; on-disk edits outside the incoming changes stay put. If incoming changes overlap your on-disk edits, preserve those edits before retrying. AVC cannot see unsaved editor buffers.

The operation uses the same escrow and [resume or abort commands as branch switch](#switch-branches-in-this-directory). After an uncertain response, retry the same revision with the printed `--request-key KEY` or inspect `avc receipt KEY`. History undo cannot reverse the file moves.

### Restore one file in the editor folder

```sh
avc --experimental restore --here src/parser.rs
```

This restores one regular file from saved source, which can include uncommitted captured edits. The path is relative to the project root. The saved selection, authored head and other files stay unchanged. If the file is missing, AVC recreates it without overwriting a file that appears at the path mid-restore. This requires existing parent directories and an ASCII filename. You cannot restore directories, links or unresolved conflicts this way. AVC sees files on disk, not unsaved editor buffers; reload the restored file if your editor still shows old contents.

To restore only that file from an older commit, pass its exact revision ID:

```sh
avc --experimental restore --here src/parser.rs --revision "$revision"
```

AVC checks the revision metadata, the stored path and the file bytes. It does not scan unrelated source or verify the complete history. If the file wasn't in that revision, the command refuses rather than deleting it. To retry with the same request key, include the same revision.

If a file was present, AVC stores its original bytes before the exchange. Use the printed request key to recover them without overwriting the restored file:

```sh
(set -C; avc recover before-restore KEY > ../parser-before-restore.rs)
```

If interrupted, `avc status` identifies the request. In the same worktree, `avc --experimental restore --resume` finishes only if the file and escrow still match, and `avc --experimental restore --abort` stops without rolling back files. If an editor saves through the old file descriptor, those later bytes may be in `.avc/restore-KEY/0`; they are not part of the original before-image. Retrying the same path with the completed request's `--request-key` reports its result without restoring over any later edits.

**Measured restore and recovery.** On an Apple M3 Max, seven paired warm release-CLI runs timed restoring one historical text file and reading the exact displaced bytes with `recover before-restore`. With 64 MiB of unrelated tracked assets (16 files), the median went from 129 ms in `6b8585c` (120–139 ms range) to 47 ms in `7306e6a` (46–50 ms). With 64 KiB of unrelated assets, both medians were about 63 ms. Both builds passed the same byte checks, kept the authored head, and left the assets and an unrelated editor note untouched. These are local AVC comparisons, not timings against Git.

### Open an authored snapshot beside current work

```sh
avc ref show main
avc --experimental restore --revision "$revision" --to ../reference-tree
```

Use the exact revision ID, not its ref name. A later ref move cannot change the revision you pinned. `--revision` and `--root` are alternative inputs; with neither, `restore` uses the current selected source. Revision restore checks the revision metadata and complete target source, not all historical file bytes. It works even if the current selection contains uncommitted changes and does not read or change live edits.

This creates only a new directory of ordinary files. To open a writable AVC project instead, use [`history fork --revision`](#resume-a-capture-in-an-independent-repository). Restore does not select the revision, change a ref, or register a workspace. If interrupted, the destination may be incomplete. Keep it for inspection or use a different fresh path; retry never resumes or overwrites an existing directory.

### Future workspace and checkpoint workflow

```sh
avc checkpoint
avc work list
avc work new hotfix --from main
avc work resume hotfix
avc switch main
avc recover --list
avc recover CHECKPOINT --to ../recovered
```

Serial work may reuse one directory. `work new` creates an independent effort, not merely an alternate name for an equal base. For simultaneous ordinary filesystem writers use distinct workspaces/destinations; checkout-free agents can skip materialization. A clean `switch` selects an exact authored revision within the current work. A dirty/pending `switch` must capture and pin affected bytes **before** clearing files; refusal is mandatory if coverage, quota or obstacle handling cannot be made safe. Never silently carry dirty edits to another base or discard an untracked/ignored collision.

Explicit `checkpoint` records included tracked/nonignored-new scope, unknown/ignored omissions, exact captured bytes, and current base. Manually pinned checkpoints remain protected until explicit discard. Routine auto-protection (if separately enabled) can expire after **seven days** only with expiry disclosed at acknowledgement; unfinished work deliberately preserved for return stays protected until verified resume or explicit discard. `status` alone is never a recovery checkpoint.

`recover` defaults to a **fresh directory**; in-place restore requires exact before-image/path checks and explicit consent. A crashed or raced restore retains protected old/new values and a pending operation receipt; it does not overwrite a later editor write. Source switching doesn't restore services, dependencies, env, unsaved editor buffers, build outputs or VM state.

## 5. Merge and conflicts

### Merge in the current directory

After `pull` reports divergence, get the exact incoming revision from the ref it recorded:

```sh
avc ref show incoming/main
avc --experimental merge "$incoming_revision" -m 'Merge incoming work'
```

If you do not need to review first, `avc --experimental pull --merge -m 'Merge incoming work'` fetches and tries the same clean merge on the branch you started from. Supply `--author` or set `AVC_AUTHOR`. If a fast-forward is possible it does not create a merge commit. With `--prepare`, pull saves a conflicting candidate instead of asking you to run `merge --prepare` separately. Review and resolve it as below, using the preparation key printed by pull.

Merge finds the unique best common ancestor and composes the two authored snapshots. A clean result is a new revision with ordered parents `[current branch tip, incoming revision]`. It updates the same directory and keeps the branch attached. Saved changes and overlapping edits in the way of file moves cause a refusal. Unrelated edits stay on disk and are not part of the merge. The resulting revision can then be pushed; merge itself changes no shared ref.

If the incoming revision is already in your history, nothing moves. For a fast-forward, use `branch advance`. Unrelated histories, ambiguous ancestry and opaque Git parents refuse without changing anything. If a regular merge reports conflicts, save them explicitly:

```sh
avc --experimental merge --prepare "$incoming_revision"
avc diff --saved
avc show "$path"
avc --experimental source resolve "$path" --expect "$conflict_id" --take "$term"
avc --experimental merge --finish "$preparation_key" -m 'Merge incoming work'
```

Use the preparation key printed by `pull --merge --prepare`, `merge --prepare` or `avc status`. Preparation saves typed conflicts, not marker files, and does not move the authored tip. For a hand-edited resolution, save your result in a **separate file** and pass `--file FILE` instead of `--take`. Keep the original tracked file in place until finish; an overlapping edit there blocks the file move. Review the saved result again before finishing. `merge --cancel PREPARATION` ends the preparation and restores the original saved selection, keeping previous choices in the journal and leaving live files alone. Ordinary commits, captures and branch changes wait until you finish or cancel.

The merge base, both parent sources, and the result each have a 256 MiB budget. For a conflict, that budget applies separately to the saved candidate and the resolution. The inputs can exceed 256 MiB together; shared metadata and affected files still have separate bounds. File moves use the same [limits and recovery commands](#switch-branches-in-this-directory) as branch switch. After an interruption, `branch resume` completes the exact prepared move, or `branch abort` stops it without undoing any already-applied file effects. After aborting a finish, the saved merge is still active. To recover a lost reply, run `avc receipt KEY` or use the same invocation with its printed `--request-key KEY`.

**Measured conflict flow.** In the two-editor mutual-TLS loopback drill (158 source files, 3.85 MB), `pull --merge --prepare` replaced a failed `pull --merge` followed by `merge --prepare`. On the same release build, the median to a saved conflict fell from 152 ms (136–170) to 125 ms (113–143). The complete round, including authoring, shelving, resolving, publishing and syncing both editors, took 1.01 s (0.87–1.47) versus 0.92 s (0.86–1.01). Ten conflicts per workflow across five warm paired trials on an Apple M3 Max; the whole-round ranges overlap. Both paths kept the same editor directories and the exact ordered merge parents.

### Compose a native merge from exact revisions

```sh
avc history merge-base "$left_revision" "$right_revision"
```

This read-only query returns `base-revision=`, `base-root=`, `left-root=` and `right-root=`. It walks both revisions' ordered parents, including second parents, and returns the unique best common revision. Equal source roots do not imply shared history. If the histories are unrelated, there are several best bases, or a Git import anchor has opaque parents, it refuses rather than guessing. Missing or damaged ancestry also refuses. This checks ancestry metadata and direct dependencies, not all historical file bytes, and changes no selection, ref or file.

To author a merge with `$left_revision` first, use `status` to confirm that it is your selected head and that selected source equals `left-root`. Copy the three roots from the query and use the selection generation from `status`:

```sh
avc --experimental source merge "$base_root" "$left_root" "$right_root" \
  --expected-generation "$selection_generation" --request-key compose
avc diff "$left_root" "$candidate_root"
avc --experimental commit --merge-parent "$right_revision" \
  --author 'Example <example@example.test>' -m 'Merge the reviewed source' \
  --expected-generation "$candidate_generation" --request-key author-merge
```

Read `$candidate_root` and `$candidate_generation` from the composition receipt. Composition fully verifies the source inputs and selects the result without authoring. If you resolve a conflict, use the new root and generation for review and authoring. Commit records the selected bytes and ordered parents; it never automatically follows refs or writes live files. If a generation is stale, inspect the current selection and replan rather than changing only the generation number.

### Resolve one exact conflict

```sh
avc show "$path"
avc --experimental source resolve "$path" --expect "$conflict_id" --take "$term"
```

Copy the ConflictId and a `take=N` number from `show`. To inspect and resolve a whole-source conflict, omit the path from both commands. Numbers identify distinct positive terms in canonical order, not left/right sides or authors. Coefficients (`+N` and `-N`) describe the signed expression; negative terms are not selectable. To inspect the exact bytes of a file or symlink term on either sign, pass its listed blob ID to `avc show "$path" --variant "$blob_id"`. Use `--root` to pin an earlier conflict or inspect an original input root.

Resolution takes that exact value, preserving its type, mode and content. Taking an absent term removes only the selected binding, while taking a directory preserves its exact subtree, including any descendant conflicts. A whole-source choice selects one of its directory roots. Other conflicts remain. Nothing is written to live files, and no revision or ref is updated.

For an edited resolution, save your result in a separate file and pass `--file FILE` instead of `--take`. This replaces a path conflict with its exact bytes as a regular file; add `--executable` if needed. A whole-source conflict still requires a directory choice. No marker file is created or interpreted.

The exact conflict and selection generation must match. AVC verifies the complete before-source, including alternatives you don't take. For scripted retries, add `--expected-generation N --request-key KEY` together. A retry uses the receipt's original before-root; a file-based retry must still supply the same bytes and mode. Use `receipt KEY` to recover the recorded outcome without rereading the resolution.

### Merge limits and future conflict workflow

Only a complete, verified merge-base context permits a completed merge. With multiple maximal common ancestors, **v1 returns `AmbiguousMergeBase`** and requires an explicit verified `--base REV` selection with preview; it does not invent a recursive virtual base. See [format](format.md). An unavailable promised/foreign ancestor leads to `NeedObjects`/`Pending`, **not a fabricated root**. Different resolutions of an unresolved comparison base return `UnresolvedBase` with no new source; choose an explicit resolved base or explicit replacement rather than accepting algebraic deletion/resurrection. Recorded relocation candidates that interact with another candidate currently retain whole-source alternatives; resolving such a root is an explicit whole-source choice, not independent rename/delete path rows. Trivial equal/base cases and safe disjoint text/mode/directory edits combine; ambiguous binary/type/delete/overlap cases retain *normalized signed source conflict terms*. A future presentation may attach side/base provenance for inspection; marker text in the ordinary filesystem is a view, not the canonical conflict value. Resolution explicitly binds a selected result to the original conflict version. Git push refuses unresolved native conflicts unless deliberate conversion semantics are selected.

A failed computation due to deadline/memory/I/O is `Pending` and protects inputs, not a semantic conflict. An automatically clean merge is **not** a claim of program correctness; optional test/review evidence binds the exact candidate and environment.

## 6. Parallel changes and composed views

```sh
avc change new api
avc change new docs
avc change stack ui --on api
avc view api,docs
avc commit --change docs -m "Document token format"
avc absorb --preview
```

A stack selects exact revision versions and dependencies. A combined view is a **derived, reproducible candidate source**, not a synthetic authored merge commit or a second source history. Selected hunks belong to the explicitly chosen change when ambiguous; don't assign by timestamp or inferred rename intent. `absorb` may suggest moving a later hunk to an earlier change that unambiguously owns its original lines and previews every dependent restack; ambiguous or collided edits remain where they are.

One composed directory is convenient for humans and cooperative agents with known write scope. Other agents should use isolated mutable directories or conditional source APIs. Merely labeling changes as separate stacks does **not** isolate generated files, open descriptors, ports, databases or service state.

## 7. Native source API and agent outputs

Minimum typed library/API behavior:

```text
read(root,path,fetch_policy) -> Value | AbsentProven | Promised | Denied | Corrupt
apply(root, [Put/Remove/Move with exact expected prior value])
      -> CandidateRoot | Stale | Conflict | NeedObjects | Refused
merge(base,left,right,driver_version)
      -> CleanRoot | UnresolvedRoot | Pending
publish(ref,expected_ref_version,revision,request_id)
      -> Accepted | StaleRef | Unauthorized | NeedObjects
```

Agents can operate without Git, checkout, shell, or local file copy. An authenticated native path-proof-derived source candidate may be **conditionally valid** despite missing untouched sibling bytes; only a full holder may acknowledge publication of a complete closure. A foreign filtered Git view does **not** have native IDs for its missing blobs and must stay in the Git adapter. Explicit caller permissions and path-scoped disclosure still apply.

## 8. Fetch, push, verify, export

**Available offline Git reads:** `git foreign status/list/show --git-dir DIR --commit OID` needs no `.avc`. A directory listing retains unhydrated child Git OIDs without testing their availability. A file read reports a missing promised or unclassified object separately from a path absent in a verified tree. See [foreign Git views](git.md#b-foreign-git-partial-view).

**Available foreign candidate edits:** `git foreign edit --commit OID --expect MODE:OID|absent` takes explicit bytes and mode, or removes one witnessed leaf. It requires `--experimental` and returns an unreferenced Git commit, not a native revision or publication receipt. See [edit one Git leaf](git.md#edit-one-git-leaf).

**Available foreign publication:** `git foreign push --git-dir DIR --commit CANDIDATE --to ABSOLUTE_BARE_PATH --branch refs/heads/NAME --expected-commit OLD` requires `--experimental`. It publishes the exact one-leaf candidate to a separate local bare SHA-1 receiver without hydrating the sender. There is no durable receipt; inspect the exact branch before repeating an unconfirmed operation. See [local foreign publication](git.md#publish-a-foreign-candidate-to-a-local-bare-repository).

**Available now:** `git fetch --git-dir DIR --commit OID --into NAME --expected-generation N --request-key KEY` (with `--experimental`) copies a verified exact local Git tip into a native name. Inspect the returned anchor or use it as an explicit rebase target. Replace `--git-dir DIR` with `--remote URL --branch refs/heads/NAME` to fetch a remote branch whose staged tip must equal `--commit`. That ad hoc form does not bind a name. [`git upstream add`](git.md#keep-a-named-upstream) stores an endpoint and branch with the first pinned tip. Inspect the last accepted snapshot with `git upstream show`; refresh with `git fetch --upstream NAME --commit OID --expected-generation N --request-key KEY`. Neither the name nor its generation is a remote lease.

**Git publication:** `git push --upstream NAME --revision ID --expected-generation N --expected-commit OID --request-key KEY` with `--experimental` fast-forwards a bound trusted bare or smart HTTPS branch. HTTPS writes require [explicit credentials](git.md#authenticated-https-publication). A pending retry reads the branch and never sends another write.

**Native collaboration:** [Fetch, pull, and push](sync.md) work with an independent local project or a repository served over mutual TLS. Fetch records a named incoming tip without updating live files. Pull records the incoming tip, then fast-forwards the branch you are working on if it can do so without overwriting local edits. On refusal, the incoming ref is available for inspection or merge. Push transfers only authored history and checks the exact remote lease. `push-status` uses the original certificate, store ID and request key to look up a network publication result.

Partial availability is not implemented. A foreign Git partial view cannot claim native full export.

## 9. User and safety acceptance

Test the actual CLI (not just isolated model scripts): standard small Git import/edit/push; native offline work/backup; native path-scoped query/edit under a remote authorized holder; incomplete foreign Git partial fetch; multiple independent/stacked edits; repeated rebase of unresolved conflict; competing agent writes; a changed source during scan; a crashed multistep switch; retention/GC race once deletion/GC exists; and stale publication retry.

**Command failures must preserve already acknowledged source and report concrete next action.** No `--force` suppresses hash/closure/path safety requirements, and no import/checkout silently runs untrusted repository hooks.
