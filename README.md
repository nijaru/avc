# AVC

**Experimental native, local-first version control for developers and coding agents.**

AVC is building immutable persistent source trees, editable history, offline recovery, selective native clones, checkout-free conditional edits and permanent Git interoperability—without a Git-backed native engine.

## Status — November 29, 2026

The new Rust library implements the current v1 canonical objects, BLAKE3 IDs, persistent radix edits, queries, Merkle diffs, witnessed moves/copies, bounded text merging and signed source conflicts. An independent Python codec checks fresh vectors and malformed objects; the old prototype and its format have not been reinstated.

The **experimental repository and CLI** support explicit filesystem leaf and recursive directory capture, conditional source selection, authored commits with explicit merge parents, tip amend, scoped metadata undo, checkout-free revision selection, single-change rebase, atomic linear restacking, SHA-1 Git import, exact-tip fetch, candidate export and guarded bare/HTTPS push, first-parent history, independent named revision references, immutable retry receipts, verification, source-only and selected-history export/import, and no-clobber materialization into a fresh directory. Mutations require `--experimental`. Source edits and authored history are separate: `source` selects exact bytes; `commit` authors that selection without scanning the filesystem. Optional `commit --merge-parent REVISION_ID` records two ordered parents without computing a merge or advancing named refs. One bounded SQLite database commits payloads, selection and receipts together. Source loads/admissions verify complete source closures; ordinary history reads check metadata without rereading every historical file. Pure-engine incremental costs are not CLI performance claims; source-edit commands still load complete source closures.

**Keep independent backups.** AVC is experimental (`0.0.1`), with an unreleased format. In-place checkout, workspace recovery and native synchronization are not implemented. Durable writes rely on SQLite's documented WAL/FULL contract and scoped integration tests, not hardware certification or power-loss immunity. Default `export`/`import` transfers one exact source, **not authored history**. Explicit `--history` transfers the selected source, authored head, all owned native ancestry and retained Git origins. It excludes branches, named refs, local receipts, instance identity, workspaces and derived Git maps; it is not a complete repository backup. For exact same-schema recovery, use [`backup create` and `backup restore`](docs/ux.md#back-up-the-local-repository) to preserve local refs, receipts and private captured state. Neither copies live files. Do not copy the main database alone from an active store: its WAL may own committed data. Existing Git repositories and legacy `.avc` data are never automatically converted or removed.

The discarded v0 implementation and prior studies remain available at [the pinned pre-cleanup commit](https://github.com/nijaru/avc/tree/af66a63898f383b596e4828199dc625a80e28a72), as historical evidence rather than current contracts.

A [small local Git round trip](docs/git.md#available-local-round-trip) is available: import an exact Git tip, author natively, then export candidate objects with the exact original Git parent. Native-born history can also export into an empty Git store without a prior import. `git fetch` admits an updated exact tip from a local Git store or remote branch to a native name without moving the selected source. [Guarded push](docs/git.md#guarded-publication-to-a-local-bare-upstream) can fast-forward the exact branch of a bound local bare or smart HTTPS repository. Use [`status`](docs/ux.md#inspect-live-paths) to see which changes are saved and which are still on disk. Explicit file/symlink and recursive directory capture supports edit/review/commit without rereading live files. Opt-in removal of missing bindings requires complete parent-directory coverage; directly selected missing paths leave sibling payloads untouched.

Use [`git foreign status`, `list` and `show`](docs/git.md#b-foreign-git-partial-view) to read an exact commit in a local SHA-1 Git store, including a blobless clone. These commands need neither `.avc` nor a checkout. They report Git OIDs and refuse unavailable bytes without downloading them. `--experimental git foreign edit` can also add, replace, or remove one witnessed leaf, writing an unreferenced Git commit without hydrating sibling blobs. [`git foreign push`](docs/git.md#publish-a-foreign-candidate-to-a-local-bare-repository) can publish that exact one-leaf candidate to a separate local bare receiver under an exact old-OID lease.

## Try the local daily loop

Run `avc` from the project root or a subdirectory. `--repository DIR` selects an exact root instead; `init` defaults to the current directory and never initializes a parent.

Start with a disposable project. On Linux or macOS, `avc --experimental git clone URL DIR --branch main` starts from a [supported Git branch](docs/git.md#clone-one-git-branch). For a native project, run `avc --experimental init` and commit the initial paths. On Linux or macOS, open a task with [`avc --experimental worktree add ../task`](docs/ux.md#open-a-linked-working-directory) and `cd ../task`. It starts at the last commit and shares history with the original, not its saved or live changes. Use `avc --experimental branch new task` to give your commits a branch name. Use [`history fork`](docs/ux.md#resume-a-capture-in-an-independent-repository) instead when you want a separate store. Then:

1. Edit normally. `avc status` separates saved changes from unsaved tracked edits. Read those edits with `avc diff`, or inspect a new file with `avc diff --path PATH`.
2. Run `avc --experimental commit --author 'Name <email>' -m 'Message'` to record tracked edits and deletions, or append the paths you want to commit, including new files. Set `AVC_AUTHOR` to omit `--author`. If you saved changes separately with `capture`, review them with `avc diff --saved` and use `commit --saved` to author those bytes without reading later edits.
3. Before leaving unfinished work, capture it and save its request key. Later, `history fork --capture KEY --to NEW_DIR` opens those exact bytes without touching the old directory. [Back up the repository](docs/ux.md#back-up-the-local-repository) separately from live files.
4. To publish to a Git team, run [`avc --experimental git push --upstream origin/main`](docs/git.md#fetch-and-push-a-bound-branch). It publishes your commit, not your live or saved edits. Run `git fetch --upstream origin/main` with `--experimental` to refresh the recorded Git tip without changing your work. Native revisions from a linked directory are already in the shared store. If you used a fork, you can [return an independently authored revision](docs/ux.md#return-a-finished-native-revision) without moving the original selection.

This loop is experimental and uses separate directories, not an in-place checkout. Keep the original project, independent backups, and the AVC build that created them. Database backups require the same physical schema; AVC does not upgrade old stores.

## Build and try

Use a current stable Rust toolchain. Run from this checkout with fresh demo paths:

```sh
cargo build --locked
mkdir -p tmp/demo tmp/restored
./target/debug/avc --repository tmp/demo --experimental init
./target/debug/avc --repository tmp/demo status --worktree --from . README.md src
./target/debug/avc --repository tmp/demo --experimental capture --from . --recursive \
  --expected-generation 0 --request-key demo-source README.md src
./target/debug/avc --repository tmp/demo status --worktree --tracked --from .
./target/debug/avc --repository tmp/demo show README.md
./target/debug/avc --repository tmp/demo diff --text --capture demo-source
./target/debug/avc --repository tmp/demo --experimental commit \
  --author 'Example <example@example.test>' -m 'Add README' \
  --capture demo-source --request-key demo-commit
./target/debug/avc --repository tmp/demo log
revision=$(./target/debug/avc --repository tmp/demo log --limit 1 | awk '/^Revision:/{print $2}')
./target/debug/avc --repository tmp/demo --experimental ref set saved \
  --revision "$revision" --expected-generation 0 --request-key demo-ref
./target/debug/avc --repository tmp/demo ref show saved
./target/debug/avc --repository tmp/demo status
./target/debug/avc --repository tmp/demo verify
./target/debug/avc --repository tmp/demo --experimental amend \
  --author 'Example <example@example.test>' -m 'Refine description' \
  --expected-generation 2 --request-key demo-amend
./target/debug/avc --repository tmp/demo --experimental history select \
  --revision "$revision" --expected-generation 3 --request-key demo-select
./target/debug/avc --repository tmp/demo --experimental history undo demo-select \
  --expected-generation 4 --request-key demo-undo
./target/debug/avc --repository tmp/demo --experimental commit --merge-parent "$revision" \
  --author 'Example <example@example.test>' -m 'Record explicit second parent' \
  --expected-generation 5 --request-key demo-merge
./target/debug/avc --repository tmp/demo export --history --output tmp/demo.avc
./target/debug/avc --repository tmp/restored --experimental init
./target/debug/avc --repository tmp/restored --experimental import --history \
  --input tmp/demo.avc --request-key demo-restore
./target/debug/avc --repository tmp/restored log
./target/debug/avc --repository tmp/restored --experimental restore --to tmp/fresh-source
```

`init` refuses any existing `.avc`; export refuses an existing output file. The current physical schema is 23; older stores are refused unchanged, without automatic migration. To carry a selected history forward, export it with a build that opens the old store, then import into a fresh directory. Named refs, upstream bindings and local receipts do not transfer. `capture` pins and selects explicit existing file/symlink leaves; `--recursive` also includes complete directory descendants (including new files and empty directories). Paths are relative to `--from`; `.` selects that whole root only with `--recursive`. Unselected source and the authored head are preserved. Review the whole proposed commit with `diff --text --capture KEY`, then `commit --capture KEY`. Later filesystem edits are not silently included. `history undo CAPTURE_KEY` cancels that selection while it still owns the current generation, without authoring or changing live files. Ordinary capture refuses missing selected paths. Explicit `--recursive --remove-missing` removes old raw-name bindings proven absent from a completely enumerated existing directory, reporting each removal before commit. Tracked missing files, symlinks or directories can be selected directly when their parent exists; only sibling names are enumerated, not sibling payloads. Untracked typos, missing parents, directory-to-leaf replacements and failed reads still refuse. Hardlinked regular files and ignore rules are not supported. `--tracked` captures edits and deletions without including new paths. Administration entries are excluded from recursive scans and any corresponding selected source bindings are retained; explicit administration paths and symlink parents refuse. The receipt reports inclusion/removal policy, observed counts, removed bindings and unobserved administration scopes. Observation witnesses detect observed races; they do not prove a simultaneous filesystem snapshot. `source put` remains available for explicitly supplied bytes. Source edits and commits share one selection generation. A worktree commit advances both selected source and head in one transaction; a saved commit advances only the head and generation. Inspect `status` for the current generation and `receipt KEY` to reconcile an unknown response. An identical retry returns its original outcome—even after later changes; changed operation kind or request identity refuses.

To [recover earlier captured work](docs/ux.md#recover-captured-work-into-a-fresh-directory), use `recover list` and `avc --experimental recover capture KEY --to NEW_DIR`. This reads the exact committed capture, not the current selection or live files, and never overwrites a destination. For ordinary files only, use `avc --experimental restore --revision ID --to NEW_DIR`. To [open an independent writable AVC project](docs/ux.md#resume-a-capture-in-an-independent-repository) without changing the original, use `avc --experimental history fork --revision ID --to NEW_DIR` or pass `--capture KEY` instead of `--revision ID`.

Use `--history` on both export and import to preserve authored history and its retained Git boundaries. Native-only history keeps the unchanged `AVCHIS01` bytes; histories with Git origins use `AVCHIS02`. Restoration needs neither Git nor network, and later export can reconstruct exact original tip objects in an empty Git target without fetching foreign ancestors. It also preserves selected-but-uncommitted source separately from the head's source. Use `export --history --capture KEY` to [resume an earlier capture in a separate repository](docs/ux.md#resume-a-capture-in-an-independent-repository). Import requires an untouched initialized store and creates a fresh local instance/generation and retry receipt; it does not import the original store's operation log. Both modes reject incomplete/corrupt streams and have explicit aggregate limits. `export --history` cannot be combined with `--root`; omit `--history` for the existing source-only format.

To [return a finished native revision](docs/ux.md#return-a-finished-native-revision), export its clean authored history from the independent repository, then use `avc --experimental history receive --input BUNDLE --revision ID --into NAME --expected-generation N --request-key KEY` in the original repository. This verifies shared native ancestry and admits the revision under one named reference without changing selected source/head or live files. Review and merge separately.

`ref set NAME --revision ID --expected-generation N --request-key KEY` creates or moves a local revision alias with `--experimental`. Use generation 0 to create a name; `ref show NAME` and `ref list [--after NAME] [--limit N]` inspect its independent generation. Ref updates do not change selected source/head or its generation; commits and rewrites never advance refs automatically. Names are exact, case/normalization-sensitive UTF-8 labels, not filesystem paths or Git branches; `a` and `a/b` can coexist. There is no checkout, ref deletion/rename or ref undo. Existing source/history exports omit these names. See [the ref contract](docs/ux.md#local-named-revision-references).

`history select --revision ID --expected-generation N --request-key KEY` selects an exact stored revision's source/head in a detached worktree with `--experimental`, without touching files or named refs. It refuses selected-but-uncommitted source; an unborn selection must be the canonical empty Map. A later commit parents the selected revision, not a floating name. Same-target selection still advances generation; exact retries recover their original outcome. Undo uses the selection receipt under the usual current-generation rule. This is not checkout or current-branch tracking. See [revision selection](docs/ux.md#checkout-free-revision-selection) for verification and recovery limits.

`commit` requires `--author` (or `AVC_AUTHOR`) and an explicit message; unchanged/empty-source commits are allowed. New commits receive random ChangeIds and UTC timestamps; retries retain both. Optional `--merge-parent ID` requires a head and a distinct known revision, recording `[head, ID]` for the selected candidate without computing or certifying a merge. It accepts dirty or conflicted source and leaves files and refs untouched; see [merge authoring](docs/ux.md#3-exact-authoring-and-change-editing). `log` defaults to 20 first-parent entries; use `--revision ID` and `--limit N` to select a start and bound. `verify --root REVISION_ID` checks the complete bounded ancestry/source graph. See [storage](docs/storage.md) for limits and retention.

To [compose a native merge](docs/ux.md#compose-a-native-merge-from-exact-revisions), use `history merge-base LEFT RIGHT` with exact revision IDs. It reports the unique common base and pinned source roots without changing selection. Review the result of `source merge` before authoring it with `commit --merge-parent`. For a conflict, `show` lists the exact alternatives and `source resolve` takes a witnessed choice without changing live files.

`amend` uses the same explicit author/message/generation/request flags as `commit`. It authors selected source into a new Revision with the existing ChangeId and ordered parents, retaining the predecessor locally; it refuses an unborn head. Unchanged and empty source outcomes are allowed and reported. Use `avc history operations` to see recent local selection changes and `avc --experimental history undo` to reverse the latest one without altering live files or remotes. For exact targeting and retries, supply `OPERATION_KEY --expected-generation N --request-key KEY`. Selected-history transfer excludes private undo receipts and superseded revisions outside the selected owning graph.

`rebase --onto REVISION_ID --expected-generation N --request-key KEY` replays one clean selected change onto an exact stored revision. It preserves ChangeId, author/message and authored timestamp, with the target as its sole parent. The original change must have zero or one parent; dirty selected source, a target ancestry containing the same ChangeId, and unsafe differing resolutions of a conflicted comparison base refuse. Unchanged/empty outcomes are explicit; unresolved source conflicts may be published without touching files. This is not descendant restacking or named-ref rebase. Both input history graphs and the result must fit the current aggregate bounds.

`restack --base OLD_REVISION --onto NEW_PARENT --expected-generation N --request-key KEY` atomically replays the selected head's nonempty linear range after `OLD_REVISION`. It requires clean selected source, preserves each ChangeId and authored field, and retains every old-to-new pair, including unchanged or empty changes. A merge may be the excluded base, but merges inside the range refuse. Files and refs stay unchanged; undo restores the entire before-selection. `receipt KEY` recovers the complete mapping, which is private journal metadata and is not included in history export. Full input/output history and each replay's three-source union must fit the buffered limits; this is not incremental restacking. See [the restack contract](docs/ux.md#atomic-linear-restacking).

`git import --git-dir DIR --commit OID --request-key KEY` requires an untouched store and a complete current SHA-1 Git source. `git fetch --git-dir DIR --commit OID --into NAME --expected-generation N --request-key KEY` admits another exact local Git tip and updates only the named native ref; use generation 0 to create it. Use `--remote URL --branch refs/heads/NAME` in place of `--git-dir` to fetch over HTTPS or from a trusted bare repository. The fetched branch tip must match `--commit`. To retain an endpoint and branch, use [`git upstream add`](docs/git.md#keep-a-named-upstream), inspect with `git upstream show`, and refresh with `git fetch --upstream NAME` (add an exact pin and request key for scripted retries). A tracked name is a last observation, not a live branch or a push lease. `git origins` inspects retained foreign boundaries. `git export --git-dir DIR` requires clean selected source/head and emits candidate objects only, including Git roots for native-born parentless history; it refuses conflicts, empty directory entries, missing origins or nonrepresentable identities. Git timestamps use declared second precision with exact native nanoseconds retained in audit headers. Import, fetch, export and adding an upstream require `--experimental`. A local bare or smart HTTPS upstream also supports `git push --upstream NAME --revision ID --expected-generation N --expected-commit OID --request-key KEY` with `--experimental`. It only fast-forwards the matching branch. A pending retry inspects the branch without sending another write. For private fetches and HTTPS push, use `git --https-auth` with `AVC_GIT_USERNAME` and `AVC_GIT_TOKEN` in the environment. See the [Git subset and portable round-trip examples](docs/git.md#available-local-round-trip).

Available commands are listed by `avc --help` and `avc source --help`. Source operations include empty directories, exact file/symlink bytes, remove, move/copy and explicit-base merge. They leave ordinary project files untouched. A source candidate is not an authored revision or a claim that tests passed. `restore` requires an absent destination and non-symlink parents, preserves raw file/symlink bytes, mode and empty directories, and registers no workspace. Errors can leave an incomplete new directory; it is never cleaned up or overwritten automatically. Fresh materialization currently requires Unix dirfd operations.

## Checks

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked --offline -- -D warnings
uv run reference/check.py --vectors
AVC_REFERENCE_CHECK=1 cargo test --workspace --locked --offline
cargo test --release --workspace --locked --offline
```

`uv` acquires the reference's pinned BLAKE3 dependency on first use. `AVC_REFERENCE_CHECK=1` also checks Rust-generated source, CLI-authored revision ancestry and actual history exports across languages. Git boundary tests use isolated local fixtures. The HTTPS integration also uses `python3`, `openssl` and a loopback TLS server running stock Git; no hosted repository or external network is needed. See [the roadmap](docs/roadmap.md) for current limits and next implementation slices, and [the reference README](reference/README.md) for independent corpus interfaces.

## Design owners

- [Architecture](docs/design.md): source authority, invariants and component boundaries.
- [Canonical format and merge](docs/format.md): exact typed objects, persistent radix layout, conflicts and conditional operations.
- [Storage and recovery](docs/storage.md): durable admission, physical formats, GC, observation, materialization and backup.
- [Native synchronization](docs/sync.md): partial availability, proofs, transfer and ref publication.
- [Git compatibility](docs/git.md): native import/export versus explicitly foreign partial views; optional future Git protocol frontend.
- [User workflows](docs/ux.md): intended human/agent interactions; distinguish them from today's limited CLI.
- [Roadmap](docs/roadmap.md): implementation progress and release gates.
- [Research](docs/research.md): existing evidence, rejected alternatives and demonstrated corrections.

MIT. See [LICENSE](LICENSE).
