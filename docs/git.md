# AVC ↔ Git interoperability contract

**Design baseline 2026-11-04; guarded publication and offline foreign edits available 2026-11-29.** Git is an **adoption and publication boundary**, not AVC's source storage, object format, conflict algebra, or native protocol. This document owns Git translation; native clone/partial semantics live in [sync](sync.md), canonical source in [format](format.md), and observable user behavior in [UX](ux.md).

## Local review experiment

The [proposed review workflow](design.md#review-a-set-of-changes-proposed) uses a trusted, complete local Git repository without native import or a daemon. It is separate from the native bridge below. Start with a disposable repository and a read-only report. Only add handoff if the [comparison](roadmap.md#next-work) warrants it.

**Report.** Accept a local target branch, explicit proposal commits and optional lists of base-relative input paths. Pin full OIDs. Initially require the target to be the common base and each proposal to have exactly that parent. Refuse missing objects, unsupported entries and ambiguous ancestry. Compare raw path, mode, type and OID, not working files or inferred renames. Limit writes to disjoint replacements of existing regular files. Refuse shared writes even if Git could merge them. A declared input is a separate read-only file for that proposal. Join declarations against the other proposals' changes. Show the old and new bindings, which proposal changed each input, and all commit IDs. If the target moves, require a new review rather than silently rebasing.

**Preview.** For disjoint replacements the combined diff is the union of the checked deltas. A report needs no object or ref writes. Avoid checkout, filters, external diff, merge drivers, hooks and lazy fetch. With explicit permission to retain a preview, overlay changes in a temporary index and create an integration commit with the target first and the proposals as remaining parents in displayed order. Pin that exact commit under a fresh local ref before testing. This retains all parents and a mirror may copy the ref. Keep declarations and review notes out of shared history. Do not promise durable recovery of the notes.

**Optional handoff.** Verify the target OID and preview ref and create a fresh output ref to the reviewed commit in one Git ref transaction. Never overwrite an output or move the target. After a lost reply inspect the requested output and preview OIDs. A mismatch is not permission to retry against a newer tip. Git checks current values, not intervening moves away and back. This is a local point-in-time handoff, not a remote lease or a guarantee that a forge will merge the same commit. Recheck any rewritten result.

## Available local round trip

The experimental CLI implements a **SHA-1 subset**. Local translation takes an explicit Git administration directory and exact commit OID; fetch can also stage an exact tip over read-only transport. Import, fetch and export do not update an existing Git ref, index or worktree. AVC does not run repository hooks or filters. An HTTPS server still applies its own receive policy. SHA-256 repositories refuse. Git must support the `--no-lazy-fetch` and raw `cat-file` options used by the adapter; unavailable capabilities fail closed. Source bytes, executable modes, symlinks and LFS pointer bytes are preserved; gitlinks, malformed objects and unsupported metadata refuse. Git author/message must fit native UTF-8 metadata. The subset excludes pre-epoch dates and NUL-bearing commit metadata. In the default build, Git and canonical source closures each have 16 MiB per-payload and 100,000-object limits; buffered source conversion also has a 256 MiB aggregate limit. The [fresh-store experiment](storage.md#fresh-store-large-blob-experiment) raises only the blob limit to 32 MiB in its separate binary, not the commit, tree or aggregate budgets. Git conversion bounds expanded entries at 100,000, depth at 256 components, paths at 4096 bytes and foreign parents at 16. Unique source directories across the conversion share a 100,000-binding work budget, including overlapping origin roots. Original commit bytes, tree and ordered foreign parents are retained in SQLite, atomically with the anchor, the selection or native-name update, and its receipt. Snapshot imports do not convert historical Git ancestry: their recorded foreign parents are a boundary, even if Git happens to have those objects locally. Ad hoc fetch receipts identify the OID, not an endpoint or branch. Configured upstreams retain both.

- `avc --experimental git import --git-dir DIR --commit OID --request-key KEY` requires an untouched initialized native store. An exact retry returns its receipt even after native edits or removal of the Git store; the path is not part of identity.
- `avc --experimental git fetch --git-dir DIR --commit OID --into NAME --expected-generation N --request-key KEY` accepts another exact tip into an existing native store. It creates or advances one native name (use generation 0 to create), leaving selected source/head unchanged. It does not move or bind a Git ref or check for a Git fast-forward. An exact retry returns its original receipt without Git. Use `--remote URL --branch refs/heads/NAME` in place of `--git-dir` to fetch directly.
- `avc git origins [--revision NATIVE_ID]` inspects retained boundaries without contacting Git. Ordinary `status` does not traverse ancestry or certify Git completeness.
- `avc --experimental git export --git-dir DIR [--revision NATIVE_ID]` prepares a complete representable candidate, writes immutable Git objects and records derived mappings. Without `--revision`, selected source must match the authored head. Selection/generation remain unchanged. A parentless native revision without a foreign boundary exports as a Git root, including after native history transfer. Known import anchors require retained origin metadata and exact current source. Export reconstructs their original blob/tree objects and unchanged raw commits when missing at the target; missing or damaged retained origins refuse rather than fall back to native-root translation. New translated commits use mapped parents in native parent order.

For an export you intend to check out in stock Git, add `--require-connected`. Use a trusted standalone, non-shallow bare SHA-1 target. If the native history starts at a Git snapshot, first populate the target from a complete Git repository that has that snapshot's older ancestry (for example, a separate `git clone --mirror` of the original repository). AVC checks the candidate with the target's existing objects before installing anything there. Missing history refuses instead of returning an object-only candidate with a dangling parent. When the native history is complete on its own, an empty bare target works. This does not fetch, invent, or rewrite Git ancestors, run a whole-target integrity audit, or publish a Git ref. Keep the target stable during export; check it with stock `git fsck --full --strict` and deliberately create a ref when ready.

Empty top-level source is representable. New native candidates refuse standalone empty directory entries and unresolved source conflicts. Exact original-tree reconstruction preserves imported empty directories; this does not make an unchanged native child containing them exportable under policy 1. Export policy **`avc.git.export/v1`** uses the exact native author as both Git author and committer, with the native timezone. The identity must be a single-line representable `Name <email>`; no email is invented. Git time is `time_ns.div_euclid(1_000_000_000)` seconds. Exact nanoseconds and the native RevisionId remain in `avc-time-ns` and `avc-revision` audit headers. This is a declared Git precision projection, not a lossless native identity round trip. Reimport treats those headers as untrusted foreign data and creates the ordinary deterministic Git anchor; it does not recreate native parents from a claimed ID.

Direct export and guarded push verify the owning native history on demand and spool projected objects to private scratch as needed. The retained payload buffer does not grow with history; scratch disk use can. The 256 MiB aggregate limit does not apply to this projection. That does not lift separate limits on Git import, fetch/ancestry or buffered native replay.

All metadata/source/mapping checks and preflight of every planned target object precede Git writes. AVC checks collision-detecting SHA-1 for all planned bytes and applies stock Git's additional grammar checks to trees and commits. Blobs are opaque bytes. Source import and graph projection batch structured checks over private temporary files, up to 256 files and 16 MiB of payload per kind at a time. Every expected OID must arrive in order, with no trailing output, diagnostics, or failing exit. Partial success does not authorize admission. AVC checks target slots through buffered Git requests (at most 32 at a time), comparing one payload at a time against the plan. Every present object must match exactly. Only an explicit Git “missing” response in a complete, successful session permits installation. Corruption is not treated as missing or repaired. An I/O failure afterward may leave unreferenced candidate objects; retry is deterministic. Git object writes and SQLite mapping publication are **not one transaction**, and no Git ref has been published. Candidate objects may be pruned by Git until the user deliberately protects/publishes them. Repeated export validates native data and target objects again; the mapping is not an availability certificate or a second source authority.

**Empty-tree target check:** Git synthesizes the empty tree even when its physical object is absent or corrupt. Plans containing it therefore run a whole-target `git fsck --full --strict` storage check before writes, and again after installing a missing empty tree. Unlike native source traversal, that scan is not bounded by the planned closure’s size and can reject unrelated target corruption. Ordinary object availability also requires quiet stderr: Git can otherwise report a corrupt loose object as “missing” with exit status zero.

**Portable selected history:** `export --history` keeps native-only `AVCHIS01` bytes unchanged and uses `AVCHIS03` when reachable anchors have retained Git origins. Each typed Git import binds the BLAKE3 digest of its original raw commit; the bundle must carry exactly one matching origin per reachable import. Missing evidence refuses even in otherwise well-formed native-only framing. Import checks Git framing, collision-detecting SHA-1, exact native import identity, reconstructed source trees, and projected continuation parents without Git or network. Stock Git admission rules remain adapter-time checks. A restored store can export into an empty Git target without the original store. It reconstructs the source and original Git bytes of each represented import. Foreign parents outside the represented graph stay opaque at anchors; they are not fetched or fabricated. The stream does not authenticate the sender’s provenance claim; it preserves the accepted declaration. See [storage](storage.md#experimental-selected-history-stream) for framing, bounds and retry custody. Amending/rebasing an import anchor itself refuses; author a native child first. Rewriting that child remains native, using exact known source comparisons rather than an invented old Git merge base.

With a built `./target/debug/avc`, this local example needs only stock Git:

```sh
mkdir -p tmp
demo=$(mktemp -d tmp/git-roundtrip.XXXXXX)
git init --bare "$demo/foreign.git"
blob=$(printf 'original\n' | git --git-dir "$demo/foreign.git" hash-object -w --stdin)
tree=$(printf '100644 blob %s\thello\n' "$blob" | git --git-dir "$demo/foreign.git" mktree)
tip=$(GIT_AUTHOR_NAME=Original GIT_AUTHOR_EMAIL=original@example.test \
  GIT_COMMITTER_NAME=Original GIT_COMMITTER_EMAIL=original@example.test \
  git --git-dir "$demo/foreign.git" commit-tree "$tree" -m original)
mkdir "$demo/native"
./target/debug/avc --repository "$demo/native" --experimental init
./target/debug/avc --repository "$demo/native" --experimental git import \
  --git-dir "$demo/foreign.git" --commit "$tip" --request-key import
printf 'native edit\r\n' > "$demo/bytes"
./target/debug/avc --repository "$demo/native" --experimental source put hello \
  --file "$demo/bytes" --expected-generation 1 --request-key edit
./target/debug/avc --repository "$demo/native" --experimental commit \
  --author 'Native <native@example.test>' -m 'Native child' \
  --expected-generation 2 --request-key child
result=$(./target/debug/avc --repository "$demo/native" --experimental git export \
  --git-dir "$demo/foreign.git")
oid=${result#commit=sha1:}; oid=${oid%% *}
test "$(git --git-dir "$demo/foreign.git" rev-parse "$oid^")" = "$tip"
git --git-dir "$demo/foreign.git" cat-file -p "$oid"
./target/debug/avc --repository "$demo/native" git origins
./target/debug/avc --repository "$demo/native" export --history --output "$demo/history.avc"
mkdir "$demo/restored"
./target/debug/avc --repository "$demo/restored" --experimental init
./target/debug/avc --repository "$demo/restored" --experimental import --history \
  --input "$demo/history.avc" --request-key restore
git init --bare "$demo/restored.git"
restored=$(./target/debug/avc --repository "$demo/restored" --experimental git export \
  --git-dir "$demo/restored.git")
restored_oid=${restored#commit=sha1:}; restored_oid=${restored_oid%% *}
test "$restored_oid" = "$oid"
test "$(git --git-dir "$demo/restored.git" rev-parse "$restored_oid^")" = "$tip"
git --git-dir "$demo/restored.git" show "$restored_oid:hello"
```

A repository started in AVC needs no prior Git import. This example captures and authors a native root, then exports it into a fresh bare Git store:

```sh
mkdir -p tmp
demo=$(mktemp -d tmp/git-native.XXXXXX)
mkdir "$demo/native"
./target/debug/avc --repository "$demo/native" --experimental init
printf 'native source\n' > "$demo/hello"
./target/debug/avc --repository "$demo/native" --experimental capture \
  --from "$demo" --expected-generation 0 --request-key capture hello
./target/debug/avc --repository "$demo/native" --experimental commit \
  --author 'Native <native@example.test>' -m 'Native root' \
  --expected-generation 1 --request-key root
git init --bare "$demo/target.git"
result=$(./target/debug/avc --repository "$demo/native" --experimental git export \
  --git-dir "$demo/target.git")
oid=${result#commit=sha1:}; oid=${oid%% *}
test "$(git --git-dir "$demo/target.git" rev-list --count "$oid")" = 1
test -z "$(git --git-dir "$demo/target.git" show -s --format=%P "$oid")"
git --git-dir "$demo/target.git" show "$oid:hello"
```

The export in this example leaves its candidate unreferenced and creates no Git branch. If Git later advances, run `avc --experimental git fetch` with the new exact OID and use the receipt's `revision=` as `avc rebase --onto` for a single native child (or `avc restack --base OLD_ANCHOR --onto NEW_ANCHOR` for an explicit linear range), with the usual selection generation and request key. Review the result before export. The comparison uses each change's native original parent; AVC does not infer a Git merge base or validate the upstream move. [Foreign Git reads, edits and local bare publication](#b-foreign-git-partial-view) are separate from this workflow. [Native sync](sync.md#share-across-machines) uses a separate AVC peer service. Local native revision aliases are independent of Git refs ([UX](ux.md#local-named-revision-references)).

## Clone one Git branch

```sh
avc --experimental git clone https://example.com/team/project.git project --branch main
cd project
avc status
avc git upstream show origin/main
```

On Linux or macOS, this fetches the current snapshot of an explicit branch over the same smart HTTPS or trusted absolute bare-path transport as `git fetch`. Use `--commit OID` to refuse a fetched tip different from an expected SHA-1. The destination must not exist. AVC installs a complete native project with an attached local branch named `main`, an exact `origin/main` upstream binding, and no `.git` directory. It does not change the remote branch or convert its older history. Platform materialization rules apply, including macOS refusal of non-UTF-8 file names. Existing [Git subset](#available-local-round-trip) and authentication limits still apply.

A failed fetch, import or materialization does not publish a project. If interrupted during installation, inspect the destination before retrying; it may already contain the complete checkout, and a retry will not replace it.

## Fetch and push a bound branch

After cloning, commit your changes and use the default upstream for the branch you're working on:

```sh
avc --experimental git push
avc --experimental git fetch
```

`git clone` configures the attached branch to use its `origin/NAME` binding. `git upstream current` shows the local branch and last accepted snapshot without contacting Git. Other branches start without a default, even when they have the same commit. To choose an already [bound upstream](#keep-a-named-upstream), use `avc --experimental git upstream use NAME`. `git upstream clear` removes only that branch's default; observations stay available. A detached branch keeps its default when renamed or opened in a different worktree.

Plain `fetch`, `pull` and `push` read the attached branch's default when they start. Changing the default does not reroute an in-flight command or a recorded push retry. `--upstream NAME` explicitly overrides the default and is required for pinned pushes, pinned bound fetches and `git update`. HTTPS credentials and CA options remain per command.

Push publishes the current commit, not saved changes or edits on disk. It uses the last locally accepted Git OID, and refuses if the remote has moved or the commit is not a fast-forward. It does not refresh the local observation after pushing. Fetch records a verified snapshot of the bound branch without changing your local branch or files. If someone else advanced the branch, fetching alone does not integrate their changes.

Push prints a request key before attempting publication. If the reply is lost, run `avc --experimental git push --resume KEY` with the same HTTPS options if needed. Resume checks an existing intent and never sends another write. Use `avc receipt KEY` to inspect local journal state without contacting Git.

### Publish a new branch for review

```sh
avc --experimental git push --upstream origin/main --create refs/heads/parser-fix
```

`--upstream` names the base observation and endpoint. `--create` names a different, previously absent branch on that endpoint. The current commit's Git history must include the observed base tip; publishing that exact tip is also allowed. Neither the base branch nor any local branch or file moves. AVC checks the base before publication; it does not acquire a lease on two Git refs. The destination is checked for absence in the Git ref transaction and is never overwritten, even if it already points to the same commit.

The same pinned options and lost-reply recovery apply. Creation has no automatic local tracking side effect: to pull or push follow-up changes, [bind a separate upstream name](#keep-a-named-upstream) to the new branch using the published Git OID, then run `avc --experimental git upstream use NAME` on the branch you’re working on. With HTTPS, opt in to authentication just as for an ordinary push.

After a stock Git merge, check whether the exact review tip landed:

```sh
avc --experimental git fetch --upstream origin/main
avc branch list
avc git contains REVIEW_REVISION --upstream origin/main
```

Use the review branch's AVC revision from `branch list`. The check verifies its Git projection and looks for that exact commit through all parents of the fetched Git tip. Both outcomes report the pinned tip and observation generation. If the endpoint no longer serves that tip, or ancestry cannot be verified, the command fails rather than printing an answer. HTTPS uses the same command-line authentication and CA options as fetch. `contained=false` does not rule out a squash or cherry-pick with equivalent changes.

This check changes no refs and does not authorize deletion. Pulling can bring in the merged files without linking the review tip into native ancestry. `avc branch delete` still checks native ancestry and refuses in that case. You can rename the detached local review branch to keep its tip under a different name without deleting the remote review branch.

A four-round loopback HTTPS drill exercised this workflow with one AVC editor and one stock Git peer on a 157-file AVC source snapshot. Each round advanced the base in Git, published a new review branch from AVC, pulled a Git-authored follow-up on that branch, and merged it into the base with stock Git. Both editor directories stayed in place. A separate Git clone had the exact published files and modes; `git fsck --full --strict` checked the store, and the Git merge's ordered parents matched the expected tips. A database restore retained the unpublished shelf. The local branch deletion refused in all four rounds. This was a disposable review workflow, not a hosted-service or timing comparison.

### Fast-forward in your current working directory

```sh
avc --experimental git pull --upstream origin/main
avc status
```

Run this from the attached branch you want to advance, with no pending saved changes. Pull records a fresh Git snapshot, then tries to apply it to the branch and folder you started in. If the attachment or fetched observation changes in the meantime, it stops rather than using the newer state. If an edit blocks the update, the fetch still stands. When the branch already represents the exact fetched Git tip, pull records the fetch but leaves the branch and files alone. HTTPS uses the same per-command credentials and CA options as `fetch`.

Use `avc --experimental git pull --upstream origin/main --rebase` when local commits have not been shared. If upstream advanced from a proven shared prefix, AVC keeps that prefix and replays only the linear suffix not present in the fetched ancestry. It still fast-forwards when the fetched Git history already contains the exact local head, and leaves an unchanged or already-contained tip alone. Another peer may already have a copy of your local commits; the command cannot check that. Add `--prepare` to save the first replay conflict as part of that pull, without changing live files or the branch tip. Without `--prepare`, a conflict leaves only the recorded fetch. You can prepare the replay separately with `avc --experimental git update --rebase --prepare --upstream origin/main`.

To review before moving any files, run `git fetch --upstream origin/main`, inspect the observation, and then run `git update --upstream origin/main`. The last fetched tip must still match the named upstream branch when checked.

- If the branch is at a Git import anchor, AVC retains the existing snapshot fast-forward: it checks the reachable commit hashes (up to 100,000 commits and 256 MiB of commit payloads) and separately checks Git connectivity.
- If the branch is at a native-authored commit or a previously imported continuation, AVC checks the exact Git projection of that head and imports up to 256 verified successors along a single-parent path. It keeps each representable commit's source and its owning native parent. Import checks one intermediate source at a time and stages new blobs in private scratch. Clone, fetch, and these intermediate snapshots each allow up to 256 MiB of Git source payload and 256 MiB of canonical payload, accounted separately. The fresh large-blob build raises those per-snapshot budgets to 512 MiB and keeps native metadata at 256 MiB. Across the range, raw commit evidence can still total up to 1 GiB. There are separate 15.75 GiB totals for reconstructed Git sources and their native equivalents. Reusing an entire checked tree does not rebuild it. Rewrites, merges, unsupported snapshots and gaps refuse; this command neither replays unpublished commits nor adds a merge. The path check doesn't certify Git objects older than the preserved native head. Use a build that supports the larger window when retrying a linked update or resuming a replay that imported more than 64 successors.

When `git pull` needs HTTPS ancestry, it fetches the rest of the history into the same private Git directory that received the snapshot. Git negotiates against the objects it just checked instead of downloading the snapshot twice. Both fetches require smart HTTPS and Git's fetch-time object checks. The second fetch must still name the exact observed commit and complete its ancestry; if the branch moved or the history remains shallow, the editor and branch stay unchanged and the first observation stays recorded. Separate `fetch` and `update` commands do not share scratch or maintain a Git cache.

On a local M3 Max with authenticated loopback HTTPS and 32 MiB of incompressible tracked assets, writing a small file, committing it, and running `git pull --rebase` took 3.48 s (3.47–3.50), down from 5.93 s (5.92–5.94) on `d91b748`. The Git server sent 39,863,151 bytes in upload-pack response bodies instead of 73,431,005. Both builds left the same usable editor folder with the replayed commit, the peer's exact bytes, and an unrelated live note. The fixture checked all unchanged assets and verified the resulting revision closure. With 64 KiB of assets, medians were 396 and 408 ms with overlapping ranges. These are five alternating warm trials per build, excluding clone and server setup. They compare AVC builds, not AVC with stock Git over a WAN.

The default leaves your editor in the same folder and uses the same file checks and recovery as [branch switching](ux.md#switch-branches-in-this-directory). Save your buffers first. The update refuses overlapping edits or paths in the way and leaves unrelated edits alone. If it's interrupted, run `avc status` and then `avc --experimental branch resume` to finish the exact pinned update, or `avc --experimental branch abort` to stop without changing files. Resume does not contact Git. To check a lost reply after completion, use `avc receipt KEY` or repeat the update with the exact printed `--request-key KEY`.

### Fast-forward into a fresh working directory

Add `--to ../project-updated` to move the branch you’re working on to an unused directory without touching your old files. This works for both a snapshot fast-forward and a linear advance from a native-authored commit or a previously imported continuation. A combined `--merge --rebase` also accepts `--to NEW_DIR`.

AVC first publishes a complete detached worktree at the unused destination. Then it moves the branch there in one database transaction if both selections, attachment, and upstream observation are still current. The old worktree stays at its previous revision, detached, with all live files unchanged. Keep the primary directory: the new worktree shares its store. Older Git history stays foreign, and nothing is sent to the remote.

AVC checks incoming sources against their original Git trees without holding all file bodies in memory. It verifies each intermediate source and stages new file bodies one at a time in private scratch. It writes the new directory from one read snapshot and those staged records. This reduces memory use, not the space required for temporary objects. In a local bare SHA-1 fixture with a 240 MiB base and 244 MiB incoming sources, release `git update --to` on an M3 Max used about 48 MiB peak RSS for either a snapshot fast-forward (previously 516 MiB) or a continuation with one incoming commit (previously 281 MiB). With two incoming commits, median peak RSS fell from 270.7 to 62.5 MiB in three trials per build. The elapsed-time ranges overlapped (9.10–10.58 s before, 8.78–9.11 s after). These measurements start after fetch.

If the command is interrupted, check `status` in both directories. The printed request key can be used with `avc receipt KEY` from the original worktree, or rerun the same `git update --upstream NAME --to PATH` with `--request-key KEY` from there. Use the same mode and, for `--merge`, the same author and message. The retry uses the original absolute destination argument, not a new path lookup, and does not contact Git. If a directory was published but the branch did not move, it remains detached; leave it in place or use a different unused destination for the next attempt. AVC will not replace it.

### Design gate: continue shared history

When AVC has published A and a Git peer adds X and B, updating in place or into a fresh folder keeps native A reachable and records X and B as imported continuations. The next local commit exports with B as its sole Git parent. AVC checks the exact Git projection rather than inferring identity from equal files, audit headers, a branch setting, or an importer cache. The update pins the old workspace attachment, the upstream observation, and the resulting native revision separately.

An imported snapshot anchor and a continuation can both project to B while representing different native histories. AVC keeps them distinct. A portable archive verifies exact commit and source identities, then checks each continuation's Git parent against the deterministic projection of its owning native parent. Missing evidence fails closed. Restoring and exporting the archive reconstructs the represented Git commits, even in an empty object store. It does not fill older opaque Git ancestry at a zero-parent anchor. Publication still requires Git connectivity at the receiver, and distinct native parents cannot silently collapse into one Git parent.

Compressed history and nonlinear continuations are not included. Gitlinks in skipped snapshots cannot be ignored: accepting a span of raw commit headers would neither own those snapshots nor make a fresh Git receiver connected.

### Replay a local change when the upstream moved

For local commits you haven't shared, fetch and run:

```sh
avc --experimental git fetch --upstream origin/main
avc --experimental git update --rebase --upstream origin/main
```

The command replays up to 64 unpublished linear native commits. The fresh large-blob build can replay sources up to 512 MiB; the limits on files moved in place are unchanged. It finds the latest first-parent revision whose exact Git projection is already upstream. When that revision has native history to preserve, AVC imports the Git successors as continuations, then replays only the unpublished suffix. The same limits apply as for a plain advance: up to 256 representable single-parent Git successors, with separate source and raw commit byte limits. This works both after publishing native commits and after an earlier continuation; it does not add a Git merge commit. An original Git snapshot anchor with no native parents can still use snapshot-only replay onto a descendant Git tip. AVC won't guess a match from equivalent or cherry-picked patches, rewrite an imported continuation, or skip an unsupported Git successor to get to the tip.

By default the branch stays attached in the current folder, and unrelated edits stay in place. Add `--to ../project-updated` to install the replay in an unused directory and move the branch there. Your old directory becomes detached at its original revision and keeps all its live files. Neither form writes to the remote. The original and replayed ranges must be [exportable to Git](#available-local-round-trip).

The receipt lists both revision IDs for each rewritten commit. ChangeIds and authoring metadata are preserved, and original revisions remain readable. A replay conflict stops before either form changes working files. In the same folder, an obstructing live change also stops installation; an interruption after installation starts uses `branch resume` or `branch abort`, just like the [same-folder fast-forward](#fast-forward-in-your-current-working-directory). Resume and exact receipt retries do not contact Git. If the upstream already contains your exact head, omit `--rebase`. If a shared-prefix advance is not linear and your branch permits a new merge commit, see [the integration workflow](#keep-the-shared-prefix-and-replay-unpublished-commits).

### Resolve a replay without leaving the editor

Run `avc --experimental git pull --rebase --prepare` to fetch and replay in one command. Add `--merge` and merge authoring metadata if you need to keep a shared native prefix when integrating a Git merge. A clean replay still moves the branch in the same folder. A live edit that blocks installation does not create a replay draft.

If you already fetched and want to prepare the recorded observation instead, use `git update --prepare`. Both commands print the same review and continue steps on conflict:

```sh
avc --experimental git update --upstream origin/main --rebase --prepare
avc diff --saved
avc show PATH
avc --experimental source resolve PATH --expect CONFLICT --file SEPARATE_FILE
avc --experimental git update --continue PREPARATION
```

The preparation puts the conflicting step in saved source without moving the branch or changing live files. Enter its printed key, also shown by `avc status`. Continue accepts the resolved source for that commit, preserving its metadata. If another commit conflicts, resolve that step and continue with the **new** preparation key. Only when the entire replay is ready does AVC apply the checked file changes and move the branch. Preserve overlapping live edits before continuing, and save any editor buffers before the final move.

Continue needs local Git for projection checks but does not contact the remote. Fetching a newer observation of this upstream, even at the same Git commit, invalidates the preparation. Cancel it and start again; AVC never substitutes the new observation mid-replay. Cancel with `avc --experimental git update --cancel PREPARATION`; it restores the original saved source and does not write working files. If the final move was interrupted, resume it or abort its lease first. Aborting does not undo any file changes that already happened.

Each preparation or continuation has its own request key. After losing a reply, use `avc receipt KEY`. For `git update`, you can also retry with the exact `--request-key KEY` and arguments. Don't run a fresh pull to recover a preparation: it fetches a new observation. The linked-directory `--to` workflow still refuses conflicts.

### Local mixed-team timing baseline

On an Apple M3 Max, two AVC release builds and Git 2.56.1 ran the same developer loop against separate disposable local bare Git repositories: clone into an editor folder, commit and publish a small edit, then make another small edit, fetch and rebase onto two new Git peer commits, and publish again. The table sums actor time; peer commands and verification were outside the timed region. Each trial kept the same editor folder and its unrelated note. The final branch contained both peers' changes, retained the exact shared Git commits, and passed `git fsck --strict`.

| Unchanged assets | AVC before `dd317ad` | AVC with local pack tuning `98cc644` | Stock Git |
| --- | ---: | ---: | ---: |
| 16 × 4 KiB | 1,020 ms (978–1,249) | 1,004 ms (993–1,180) | 193 ms (186–207) |
| 16 × 4 MiB | 12.73 s (12.65–12.77) | 6.41 s (6.37–6.47) | 0.46 s (0.33–0.59) |

Numbers are medians (min–max) from seven measured runs per tool and size, with order rotated after one warmup per tool and size. Stock Git used its default local clone path (which can hard-link objects) and a separate fetch before rebase. AVC fetched a depth-one snapshot into private staging before materializing it. For trusted local snapshots only, the newer build uses faster pack compression and skips delta search by default, without removing strict Git validation or AVC custody checks. On the 64 MiB fixture, median clone time dropped from 5.14 s to 1.97 s and the second commit plus fetch/rebase from 6.31 s to 3.15 s. The small fixture did not show a clear gain. Even with the improvement, AVC was about 14 times slower than stock Git on the larger fixture. This is a local workflow comparison, not an HTTPS benchmark or a comparison of equal durability guarantees.

A later check repeated that loop against `7fa492a` to measure borrowing retained SQLite payloads during replay instead of copying them. With 64 MiB of unchanged assets, the median for the second commit, fetch, and replay went from 3.151 s (3.145–3.166) to 3.084 s (3.079–3.111). Total editor time went from 6.432 s (6.409–6.478) to 6.364 s (6.335–6.402); stock Git took 0.460 s (0.348–0.824). The 64 KiB results overlapped. This removes some replay overhead, but the large mixed workflow remains about 14 times slower than stock Git on this fixture.

The same loop against `7ac0f57` measured importing a verified Git snapshot without copying its blobs into a second object store in memory. On the 64 MiB fixture, median clone time went from 1.993 s (1.959–2.175) to 1.941 s (1.905–2.534); the second commit, fetch, and replay went from 3.101 s (3.073–3.128) to 3.010 s (2.996–3.089). Total editor time went from 6.450 s (6.357–6.618) to 6.282 s (6.207–6.861), with overlapping ranges. Stock Git took 0.495 s (0.461–0.576). The 64 KiB results did not show a clear gain.

A follow-up compared the two-command fetch/update workflow (`c998d2c`), one-command `git pull --rebase` (`72da75b`), and a build that reuses the canonical decode during Git graph checks. With the same checks and seven warm trials, the 64 MiB loop took 6.220 s (6.153–6.226), 6.223 s (6.164–6.273), and 6.068 s (6.033–6.094), respectively. Pull saves a command, not time on its own. Reusing the decode cut the second commit plus pull from 3.007 s (2.985–3.019) to 2.927 s (2.918–2.939); it still checks every owning object and the exact Git origins. Stock Git's `pull --rebase` loop took 0.470 s (0.346–0.487). On the 64 KiB fixture the AVC ranges overlapped (medians 1.006, 1.003, and 0.981 s); stock Git took 0.195 s (0.190–0.213). These are local bare-repository timings, not transport or durability parity.

Pull checks the full native graph and exact Git projection, but it doesn't need a copy of each projected blob in its temporary Git plan. It hashes each blob with SHA1CD and checks its native identity, then retains only the identity pair. Git tree and commit syntax checks still run. Export and push still prepare actual payloads for the receiver. In five alternating warm release trials against `cf27984` on the same M3 Max, `git pull --rebase --prepare` on the clean 64 MiB fixture took 3.04 s (2.95–4.82) before and 2.96 s (2.86–3.06) after. The ranges overlapped, the host was busy, and the 64 KiB fixture also had overlapping ranges. The change removes blob copies from projection plans; these runs don't establish a general speedup.

### Keep native history after a teammate advances Git

Use plain `git update` for a linear advance. If a teammate lands a Git merge and its history already contains the branch you're working on, integrate the fetched snapshot in the same editor folder:

```sh
avc --experimental git pull --upstream origin/main --merge
```

Set `AVC_AUTHOR` or pass `--author 'Name <email>'`. The message defaults to `Merge origin/main`; use `-m` to set it explicitly. Pull pins the branch and editor folder before fetching and uses only the exact recorded observation. A snapshot-only checkout can fast-forward directly, and an exact tip already represented in the branch is a no-op. If application refuses, the fetch stays recorded. To inspect it before applying, use `git fetch --upstream origin/main` followed by `git update --merge --upstream origin/main`.

AVC proves that the exact Git projection of your head is an ancestor of the fetched tip. It records a new merge commit with your unchanged native head as first parent, the fetched anchor as second parent, and exactly the fetched tree. It does not reconstruct the Git merge's foreign history as native revisions. The update keeps unrelated working files and refuses an overlapping edit or occupied destination. If interrupted, use `avc status` and `avc --experimental branch resume` in the same folder; resume does not contact Git. To leave all existing working files untouched, use `git update --merge --to ../project-updated` after fetching and open that linked worktree instead.

The Git remote is unchanged by this update. If some of your current commits aren't upstream, this mode refuses rather than discard them. You can also choose `--merge` for a linear advance beyond the import window if upstream contains the exact published head. This keeps the upstream history as Git ancestry rather than importing each successor as a native revision.

A later `git push --upstream origin/main` publishes the extra merge commit as a fast-forward, provided the Git tip hasn't moved again. This workflow adds a merge commit to Git history; it isn't suitable for branches that enforce linear history.

### Keep the shared prefix and replay unpublished commits

For a linear upstream advance, prefer `git pull --rebase`. If a teammate landed a Git merge and you have unpublished commits above a shared native prefix, use both flags:

```sh
avc --experimental git pull --merge --rebase --author 'Name <email>'
```

Pull uses the attached branch's configured upstream unless you pass `--upstream NAME`. To review the incoming snapshot before moving any files, fetch first and use `git update --merge --rebase --upstream NAME` instead.

AVC finds the latest native commit in the branch whose exact Git projection is in the fetched tip's ancestry, including through a second parent. It creates an integration merge with that shared commit and the fetched anchor as its ordered parents, then replays only the unpublished commits above it. The unpublished range must be linear and at most 64 commits. `--author` or `AVC_AUTHOR` and `-m` apply to the merge, not the replayed commits. If Git already contains the exact native head, pull integrates without replaying anything. A snapshot-only checkout can advance directly, and a tip already represented in the branch requires no move. If local commits sit above only a foreign snapshot, use `--rebase` alone; combined mode does not guess a shared native prefix.

The update keeps the editor folder and unrelated edits. A replay conflict or an obstructing live file stops the move without discarding the fetched observation. For a replay conflict, rerun the same update with `--prepare` and [resolve each saved step](#resolve-a-replay-without-leaving-the-editor). Preparation does not write live files or move the branch. `git update --continue PREPARATION` keeps the exact integration merge and upstream observation from the first preparation; it does not fetch or take new authoring options. If interrupted during the file move, use `branch resume` in the same folder; it does not need Git. The receipt names the fetched anchor and lists the rewritten revisions. To leave all current files untouched, add `--to ../project-updated` to open the updated branch in a new linked directory instead.

Use this only on branches that permit a merge commit. “Shared” means the exact projected Git commit, not a cherry-pick or an earlier version of the same change. If you rewrote a commit after pushing it, inspect the history and integrate explicitly rather than replaying it automatically.

On an Apple M3 Max, the same release build ran both workflows against an authenticated loopback Git server. Each timed trial started with a local edit and commit and ended when the integrated editor files were ready. The Git peer reached the shared native commit through its second parent. Every trial checked both peers' files, the open folder and an unrelated note, then published outside the timed interval and verified both integration parents with stock Git and `git fsck --strict`.

| Unchanged assets | Fetch then update | Combined pull | Git upload-pack response bodies |
| --- | ---: | ---: | ---: |
| 64 KiB | 543 ms (497–626) | 529 ms (502–574) | 133,852 → 67,559 bytes |
| 16 MiB | 3.034 s (2.995–3.093) | 1.976 s (1.863–2.023) | 33,569,884 → 16,785,575 bytes |

Medians and ranges are from five alternating warm trials. Pull reuses the verified shallow snapshot when obtaining ancestry instead of asking Git to send a complete snapshot again. The bytes above are response bodies, not TLS wire bytes. The smaller fixture's timings overlap. These are loopback results, not a WAN or stock Git speed comparison.

## Fetch an exact remote branch tip

Use stock Git to inspect a fully qualified branch and supply its expected commit to AVC. For example, in an initialized AVC store:

```sh
url=https://github.com/nijaru/avc.git
branch=refs/heads/main
pin=$(git ls-remote --heads "$url" "$branch" | awk -v branch="$branch" '$2 == branch {print $1}')
avc --experimental git fetch --remote "$url" --branch "$branch" --commit "$pin" \
  --into upstream/main --expected-generation 0 --request-key first-fetch
```

`--remote` accepts smart HTTPS (DNS name or IPv4, optional port and plain ASCII repository path) or an absolute path to a **trusted bare Git repository**. Fetch is anonymous by default. For a private repository, use [explicit HTTPS credentials](#authenticated-https-publication) with `git fetch` or `git upstream add`. SSH, plain HTTP, URL credentials, credential helpers and redirects are not supported. Use stock Git and `--git-dir` for repositories outside this subset.

AVC requests a depth-one fetch of just the named branch into a temporary bare store, without implicitly fetching tags or submodules. For local bare endpoints, AVC skips the default search for new pack deltas and uses faster compression unless the bare store overrides those settings. This can make the disposable pack larger. HTTPS is unchanged. Both transports still require stock Git's strict fetch checks. The staged ref must match `--commit`; a mismatch reports both exact OIDs and admits nothing. This checks the fetched snapshot, not the branch's current value at the time of the local commit. The converter verifies the full current-source closure before advancing the native name. Clone, fetch and explicit import stage new file bodies in private scratch one at a time. The source and object limits are unchanged and do not bound Git transport's temporary disk or network use. Normal exit discards the staging files, including on refusal.

In three alternating release runs on macOS with a trusted local bare store and 240 MiB of file content, median peak AVC RSS fell from 282.7 to 58.9 MiB for clone and from 282.2 to 58.1 MiB for fetch. Clone took 2.45–2.53 s before staging and 2.57–2.66 s with it; fetch took 1.87–1.89 s and 2.08–2.10 s, respectively. These are AVC process measurements, not peak memory for Git subprocesses.

For ad hoc fetch (`--into`), local and remote modes have the same request identity: native name, expected name generation and exact Git commit. Retry returns the original receipt offline. It is not a remote-provenance attestation and does not establish a binding.

### Keep a named upstream

```sh
avc --experimental git upstream add upstream/main --remote "$url" --branch "$branch" \
  --commit "$pin" --request-key bind-main
avc git upstream show upstream/main
# After independently observing a new exact tip in $new_pin:
avc --experimental git fetch --upstream upstream/main --commit "$new_pin" \
  --expected-generation 1 --request-key refresh-main
```

`add` requires an unused name. It fetches the pinned tip and records the endpoint, fully qualified branch, Git OID and native anchor at generation 1 atomically. `fetch --upstream` only uses that binding, never a replacement endpoint or branch. For scripting, supply the OID, expected local generation and request key together as above. `upstream show` reports the last accepted snapshot offline, not the live branch. `ref show` and `ref list` can inspect the native anchor, but `ref set` and ad hoc fetch cannot advance a tracked name. There is no conversion, unbinding, rename or deletion; choose a new name for a different binding.

Exact retries return the original receipt, even if the endpoint is unreachable or a subsequent refresh advanced the name. An `add` retry must match the original endpoint and branch. Bindings identify an exact configured address (an HTTPS URL or absolute local path), not an attestation of permanent Git repository identity. A pinned refresh accepts only the specified snapshot. Neither fetch form proves a Git fast-forward or establishes a remote lease. These operations never move a Git ref or the native selection. Selected-history export keeps an anchor's origin if reachable from the selected history, but does not copy names, bindings or receipts.

## Guarded publication to a local bare upstream

Given a [named upstream](#keep-a-named-upstream) bound to an absolute local bare Git directory, inspect its last accepted observation with `avc git upstream show`. For scripting, supply the exact native candidate revision, observation generation and expected old Git OID:

```sh
avc --experimental git push --upstream upstream/main --revision "$revision" \
  --expected-generation "$generation" --expected-commit "$old_oid" \
  --request-key publish-main
avc receipt publish-main
```

This is a direct update of a **trusted, standalone bare SHA-1 repository you are authorized to write**, not a network push or a way to apply a hosting service's branch policies. Git plumbing runs without receive hooks. Repositories with linked worktrees, shallow boundaries or alternate object stores refuse. Do not concurrently replace the repository administration path or run destructive object pruning. Use `--create` to publish an absent branch. Branch deletion, symbolic branches, no-op updates to existing branches and forced updates are not supported.

The old OID must match both the named observation and the target branch. AVC translates the **exact** revision and checks every planned object slot at the receiver. It stages only missing objects privately, then borrows the receiver's existing objects read-only. Stock Git checks candidate connectivity and proves a Git fast-forward; a native ancestry comparison alone would not suffice across import anchors. The Git walk can traverse the full candidate history, beyond AVC's bounded native projection. AVC retains the exact publication intent before rechecking the receiver and installing any missing candidate objects there. Once those objects are present, Git locks the named ref, checks the exact old OID and confirms the ref is direct while locked before committing. No other Git ref, native name, selection or worktree is advanced. Ordinary concurrent Git writers are subject to the same ref lock; the old-OID lease cannot detect an intervening change that returned the ref to that exact OID.

An **acknowledged** receipt records Git's successful update and remains inspectable offline. An intent with no recorded acknowledgement is **pending**: the operation may not have started, may still be running, or may have committed. A retry with that exact key never repeats the write. It only reports whether the candidate, another OID, no branch, or an unreadable branch is observed. Seeing the candidate is not attribution and does not turn a pending intent into an acknowledgement. The push command exits nonzero in pending cases; `receipt` reports journal state without contacting Git. Inspect the branch before deciding whether to use a new key. A late failure may leave unreferenced Git objects. To update the native observation after publication, explicitly fetch the new Git tip.

## Authenticated HTTPS publication

Set `AVC_GIT_USERNAME` and `AVC_GIT_TOKEN` in the process environment using your secret manager. Explicitly opt in with `--https-auth` for each operation that needs credentials. The HTTPS token is sent as a Basic credential only to the bound endpoint. TLS verification stays on; `--https-ca-file PATH` can supply an explicit CA bundle. AVC disables redirects, credential helpers and prompts, isolates Git config and home, and does not write credentials to argv, URLs, config files or receipts. The invoking process and its transport subprocesses still hold credentials in memory and their environments.

```sh
avc --experimental git --https-auth upstream add upstream/main --remote "$url" \
  --branch refs/heads/main --commit "$old_oid" --request-key bind-main
# After authoring a candidate based on that tip:
avc --experimental git --https-auth push --upstream upstream/main --revision "$revision" \
  --expected-generation 1 --expected-commit "$old_oid" --request-key publish-main
```

Network push requires a smart HTTPS SHA-1 server that implements Git's old-OID ref transaction. It fetches the **complete bound branch history** into a temporary Git store and independently proves the candidate is based on the pinned tip. There is no size bound on Git's transfer; this is not the workflow for partial repositories. AVC then sends one exact refspec with `--force-with-lease=<ref>:<old-oid>` for a distinct fast-forward or `--force-with-lease=<ref>:` for creation. The lease is a check for equality or absence, not permission to overwrite history. The server owns branch policy and the atomic update. An advertised symbolic branch refuses; unlike local bare publication, the client cannot lock or verify ref type inside the server transaction. Dumb HTTP reads of history and WebDAV push fallback are disabled. SSH, interactive authentication, OAuth flows and non-Unix publication are not implemented.

The same durable intent governs local and network publication. Only a successful Git fast-forward or new-branch status (matching the requested operation and exact refspec) is acknowledged. “Already up to date” is not evidence that this request wrote anything. Retrying a pending HTTPS intent performs a read-only ref query, using credentials if supplied. A flush or connection failure never authorizes resubmission. Acknowledged retries and `avc receipt KEY` need neither credentials nor network.

## Exchange lightweight tags

AVC can import or create a lightweight tag in an explicit, trusted local bare SHA-1 Git repository. A lightweight tag points directly to a commit. Supply that exact commit OID on import; AVC rejects symbolic refs and annotated tags rather than peeling them or discarding signatures.

```sh
avc --experimental git import-tag v1.2 --git-dir /path/to/upstream.git --commit SHA1
avc ref show tags/v1.2
# Publish that native tag to a different bare repository only if the name is absent.
avc --experimental git export-tag v1.2 --git-dir /path/to/mirror.git
```

Import records an exact native anchor and its Git origin, not the preceding Git history as native commits. Export verifies the tagged revision's Git projection, installs checked objects, and checks that the commit is connected in the destination. For a native-authored revision, it uses the same `avc.git.export/v1` projection as `git export`. An existing tag is never replaced, even if its commit is identical. After an uncertain export, inspect the exact destination ref; a matching commit does not identify who wrote it. Export can leave unreferenced objects if ref creation fails. Neither command moves a branch or writes live files. This does not support tag discovery, annotated or signed tags, or tag publication over HTTPS.

## The fundamental identity incompatibility

Git tree/blob identities are SHA-1 or SHA-256 of Git object framing; AVC uses typed BLAKE3 IDs of a **different canonical representation**. There is no way to know the AVC BlobId of an unfetched Git blob, and no safe general SHA→BLAKE3 translation. A Git partially filtered current tree must not be passed to the AVC native codec as a complete authenticated tree.

**Two clearly labeled modes are selected.**

## A. Normal native-writable import

Used for ordinary existing repositories and GitHub/GitLab onboarding.

1. Resolve the **exact Git commit/ref** with its hash algorithm and configured remote, using an established Git subprocess or maintained library. Reject unknown/untrusted remotes and conflicting local/remote refs.
2. Retrieve **every blob and tree necessary to reconstruct the selected current Git tip**. Old historical blobs and every ancestor commit are not required initially; missing historical ancestors become an explicit **foreign Git ancestry frontier**.
3. Verify the Git object IDs and type/mode/path fidelity, including source at Git LFS *pointer* level rather than pretending to own LFS payloads. Refuse unsupported submodules or deliberately offer an opaque Git-link adapter view; do not mislabel a Git submodule as a regular native directory. Reject paths unrepresentable on the target filesystem while preserving source names independently when feasible.
4. Convert exact representable current-source bytes into native Blob/Map IDs. Create a **deterministic native import-anchor revision** with that source root and **no native parents**. Use the exact import ChangeId and normalized author/message/committer-time grammar in [format](format.md#f-revision-0x05); two independently importing clients should obtain the **same** anchor RevisionId for the same Git commit/source bytes. Record the original foreign tip, parent OIDs, original raw metadata, available ancestry frontier, tracking ref snapshot and Git hash algorithm in a separate durable adapter record. A zero-parent native anchor is not a claim that Git commit had zero parents.
5. Author changes natively on top of that anchor. **Normal authored** ChangeIds are native random values and source roots never depend on Git OIDs; only the **special deterministic import-anchor ChangeId** uses a foreign Git OID to ensure cross-client convergence. Native source and foreign origin are separately inspectable.
6. Incremental Git fetch updates the *foreign tracking ref* under guarded expected versions. Update/merge native work using exact source roots, and fetch necessary Git merge bases through the adapter when cross-boundary history is otherwise unknown. Never treat the import boundary as an actual ancient Git root or silently follow a force-pushed ref.
7. Git export builds representable Git trees and commits, using the **original exact Git tip** as the parent of the first exported native child, then mapped Git commits for subsequent native parents. It must not invent unknown old Git ancestry. Preserve a stable native↔Git revision mapping for each completed translation.
8. Git push uses the remote's exact expected ref with lease/conditional comparison. If upstream advanced, refuse and offer fetch/rebase/merge; don't silently force. A lost push response requires reconciliation by reading the actual remote before repeating.

**What "preserve Git history" means:** imported current source can be exact while Git ancestry remains foreign. Exported new Git commits can link to the exact original Git parent if that parent remains available at the target remote. Converting older Git commits into native revisions *after* authoring would change native roots/parents if forced into old revision IDs, so don't silently graft them. Keep foreign ancestry as explicit adapter edges and use Git for cross-boundary history queries; a deliberate migration may produce new native revisions with traceable new IDs, never retroactively alter existing hashes.

## B. Foreign Git partial view

**Available: read an existing local SHA-1 Git store without checkout or conversion.** A blobless clone is enough for status and directory listing when the requested commit and trees are present. Stock Git creates and hydrates the clone; the AVC read commands never fetch or write to it.

```sh
git clone --filter=blob:none --no-checkout "$url" thin
pin=$(git -C thin rev-parse 'HEAD^{commit}')
avc git foreign status --git-dir thin/.git --commit "$pin"
avc git foreign list --git-dir thin/.git --commit "$pin" src
avc git foreign show --git-dir thin/.git --commit "$pin" src/main.rs
```

`status` checks the exact commit and reports its Git tree OID, not closure availability. `list` verifies the trees along the literal path, then emits the immediate names, modes and Git OIDs in Git order without checking child availability. Names are escaped bytewise for display; pass literal path bytes on Unix. `show` checks one available blob and writes raw bytes, including a symlink's target bytes. It never traverses a symlink or gitlink. Gitlinks are visible as opaque commit OIDs. None of these commands reads or creates `.avc`, touches an index or worktree, or fetches missing payloads. `--commit` takes an exact OID, not a ref name.

A verified tree with no matching binding gives a missing-path error. A known binding with unavailable bytes reports the missing Git OID and type. AVC says *promised* only when stock Git confirms the missing child from a verified parent; otherwise the absence is unclassified, not a promise or a clean path deletion. Bad framing, type or hash is an error, not a missing binding. Promise classification may consult Git's local promisor packs and is not a claim of constant-time lookup. Use an explicit Git operation to hydrate, then retry. Loaded payloads, entries and paths follow the adapter's existing object limits. No output is a native root, conversion, or backup claim.

### Edit one Git leaf

```sh
seconds=$(date +%s)  # Retain this value if you retry the same edit.
avc --experimental git foreign edit --git-dir thin/.git --commit "$pin" src/main.rs \
  --expect "100644:$old_blob" --file "$input" --mode 100644 \
  --author 'Example <example@example.test>' --time-seconds "$seconds" -m 'Update main'
```

The expected binding is `MODE:OID` (the tagged `sha1:` OID from `list` is accepted) or `absent`. AVC verifies the literal path in the exact parent commit. A stale witness fails before any Git object write. Supply `--file` and mode `100644` or `100755` to put exact regular-file bytes, or use `--remove` to delete the witnessed leaf. A symlink can be replaced or removed with its exact `120000` witness; no link is followed. Missing ancestors, directory or gitlink replacement/removal, and unchanged edits refuse. Removing the last binding leaves its explicit directory empty.

AVC rebuilds the containing directory and its ancestors; untouched bindings retain their exact modes and Git OIDs. The old leaf and sibling payloads may be unavailable. The command writes the planned blob, trees and a Git commit with the exact pinned parent, after validating their bytes and any existing Git slots. An empty tree still uses the adapter's physical-storage check, which can scan the local Git object store but cannot hydrate any objects. It never opens `.avc`, writes a Git ref or index, or publishes to a remote. Late I/O failure can leave unreferenced objects, and Git may prune an unreferenced candidate. Identical inputs, including author, UTC seconds and message, yield the same candidate OID without a journal. The `commit=` output is a Git OID, not a native revision or a claim of a complete closure.

### Publish a foreign candidate to a local bare repository

```sh
avc --experimental git foreign push --git-dir thin/.git --commit "$candidate" \
  --to "$absolute_bare_path" --branch refs/heads/main --expected-commit "$pin"
```

Use the `commit=` OID from `git foreign edit` as `$candidate`. The receiver must be a separate, trusted, standalone, non-shallow bare SHA-1 repository, with an existing direct `refs/heads/` branch. Use physically separate stores without alternates, shared Git administration, or filesystem aliases into one another. Do not relocate the receiver or run destructive pruning during publication. The endpoint is an absolute path, not a URL; this local ref update does not run receive hooks or apply remote server policy.

The candidate must have exactly one parent: the expected branch tip. AVC compares its trees with that parent's trees in the receiver, matching names, modes and OIDs. It permits one regular or executable file addition or replacement, or one regular file, executable file or symlink deletion, through existing directories. A mode change can reuse the old blob OID without reading that blob from the sender. No-op trees, merges, multiple changed paths, and changes to directory or gitlink bindings as leaves refuse, as does creating a symlink. Required changed objects must be available locally in the sender. This is an object and tree comparison, not proof of who authored the candidate.

AVC stages the raw candidate commit, changed trees and any new file blob, and uses the receiver's objects to check Git connectivity before installing anything there. Untouched bindings keep their exact modes and OIDs, including opaque siblings that the sender lacks. An incomplete receiver closure refuses. If the change creates an empty tree, verifying physical storage can also scan the receiver's object store. No implicit hydration, checkout, source ref or index write, `.avc` access, or native conversion occurs. The result is still a Git commit, not a native revision or a custody claim.

Git checks the exact old OID again while locking the named branch. A lease detects a different tip at that check, not an intervening move away from and back to the same OID. A late failure can leave loose objects. `publication=acknowledged` is an in-process acknowledgement, not a durable retry receipt. If the update or command outcome is unconfirmed, inspect the ref with `git ls-remote --refs "$absolute_bare_path" refs/heads/main` before deciding what to do; AVC does not retry automatically.

**Further partial workflows:**
- Do not silently download the whole monorepo or reinterpret foreign IDs to manufacture a "native" sparse root. Provide a distinct `foreign` status and an explicit `convert-to-native` hydration operation that obtains the **entire selected current source closure** before native authoring.
- Git remote support for `blob:none`, treeless or shallow fetch, promisor missing objects and pack negotiation varies; adapt to actual capabilities. A missing Git object is not necessarily corruption if it is promised; never turn unknown ancestry into a fake merge base.

A future native overlay whose canonical entries reference both Git and AVC IDs is **not selected**: it complicates content equality, full backup, identity stability, and trust. Only reconsider with demonstrated complete-task gains and a properly versioned native format design.

## Optional shared Git-to-native conversion cache

**Long-term adoption option, not part of the first local Git adapter.** The current rule that native BLAKE3 identities require the **complete selected current Git source bytes** is a mathematical constraint on conversion, **not** a requirement that every client download those bytes. An authorized shared conversion service could:

1. Resolve an exact Git commit/hash-algorithm/remote identity and read+verify its full required Git tree and file bytes **once per unique source/conversion policy**.
2. Compute/cache native AVC BlobIds, the deterministic source root and the Git↔AVC import mapping, keyed by exact Git commit, hash algorithm, AVC codec version and conversion policy. Verify that cache entries bind to the exact converted byte closure; repeated clients cannot simply trust an unrelated root claim.
3. Authenticate the **native source-root attestation and holder** to selective AVC clients, then serve only their requested BLAKE3 tree nodes/blob objects and path proofs. Clients can validate fetched native bytes/proofs against the trusted root and work as *native thin clients*, without each client hydrating all current Git blobs.

This amortizes conversion over many users or agents and can bypass a per-client full-current-tip download. It does **not** eliminate source-byte ingestion somewhere, and does **not** give a thin client independent proof that an untrusted gateway honestly converted a Git SHA tree without reading the foreign content or using separately specified/verifiable conversion proofs. Trust, authorization, privacy, stale/force-pushed Git tips, object retention, and service operation all require explicit contracts. If the service cannot provide adequate trust or upstream bytes are unavailable, retain **Foreign Git view** and disclose its limitations.

Meta Mononoke's [canonical data and derived Git mappings](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/2.3-derived-data.md) demonstrate the pattern of centrally computed, cached cross-VCS representations, **not an AVC-specific proven gateway**. This option does **not** require a second Git-backed AVC engine or a new canonical mixed-hash source kind. Only implement after measured repeated full-tip conversion pressure or native hosted demand; it is not a dependency of first local AVC use.

## Lossless subset and explicit refusals

| Input or feature | Contract |
| --- | --- |
| Regular files and executable bit | Exact bytes and executable status when representable |
| Symbolic links | Exact target bytes, no dereference; refuse unsafe local materialization |
| Git file timestamps/owners | Not source identity; no claim of preserving them |
| Git submodules (gitlink) | Explicit unsupported native v1 source kind; retain as foreign mapping or refuse conversion |
| Git LFS | Git source identity represents pointer bytes; external LFS payloads require independently authorized retention/hydration |
| Native empty directory | Cannot be represented in Git tree history as a standalone empty directory; exporting must report lossy and require explicit approval or refuse |
| Native unresolved conflict | Cannot export as a clean Git file; must resolve explicitly or refuse |
| Non-UTF8 messages, exotic headers | Native Revision author/message require UTF-8; preserve foreign data in adapter or refuse true lossless metadata conversion |
| Signed Git objects/tags | New Git objects have different IDs/signatures; never pretend signatures survive rewriting |
| Git SHA-1 or SHA-256 | Store algorithm with every foreign OID; never mix untyped digests |
| Git merge commits | Preserve known parent order when all representable and mapped; incomplete ancestry yields a typed refusal or foreign boundary |
| Case/Unicode/path limitations | Source names may remain exact in native logical tree; refuse unsafe or lossy materialization |

**Loss disclosure occurs before effectful import/export**, not after a partial irreversible migration. The adapter cannot silently auto-resolve native conflicts, invoke Git hooks, trust repository config as permission to execute arbitrary processes, or push without explicit authorization.

## Concurrency and authority

A native AVC repo and a colocated writable Git index/ref database must not independently control the same filesystem paths and history. The normal bridge uses **separate stores and a single active source authority**. Git integration reads remote or isolated foreign repositories and exports a deliberate candidate. An optional interoperable colocated mode would need a separately designed lock, authoritative selection, external Git mutation detection and recovery protocol; it is not an assumption in v1.

The bridge may use `git` subprocesses because that delegates object/pack/negotiation complexity to mature software. Disable hooks, replacement/graft surprises, unsafe custom filters and automatic external command execution for untrusted remotes. Treat Git config/env as untrusted at source boundaries and explicitly select safe settings for each subprocess.

## Long-term Git compatibility: one engine, multiple protocols

For native repositories, keep Git import/export and remote synchronization. The optional smart-protocol frontend below applies only if native hosting is pursued. It does not govern the Git-only review experiment.

### Trust and representation boundaries

- The canonical source, parent DAG, ChangeIds, conflicts, mutable refs and retention live in AVC. Generated Git blobs/trees/commits/packs and native↔Git mappings form a **derived, rebuildable, versioned compatibility index**, pinned for readers during transfer. Cache invalidation follows exact source revision, export policy and Git hash algorithm.
- A Git-visible native ref is one **logical ref with one versioned authority**, not two branches synchronized eventually. Publication through either native API or Git frontend checks the same native expected generation. Its advertised Git OID must correspond to the **current representable native revision**. If conversion fails, the ref update is **not accepted** as Git-visible; a user may instead publish an explicitly native-only ref.
- For refs offered to both native and Git clients, every accepted tip and the ancestry visible to Git must be representable. Source conflicts, native empty directories, unsupported metadata, missing ancestors, or lossy conversion require a documented refusal or an explicit separately named projection; a silently projected Git tip is forbidden. An annotated/signed Git tag or signature cannot be fabricated merely because native source bytes match.
- The Git-facing object format (SHA-1 or SHA-256) is negotiated/declared per repository. Deterministic canonical translation must produce identical Git OIDs for the same native revision and same conversion policy; preserve genuine original Git objects when they remain exactly valid. Native ChangeIds and revisions are **not** Git OIDs.
- The frontend implements Git protocol authentication/authorization, old-OID ref validation, object/pack negotiation, reachable-object access rules, upload/receive limits and replay safety. Git push becomes **validate Git objects → map/verify all supported source/history → prepare native candidate → CAS authoritative native ref → acknowledge**. If accepted but client loses the reply, reconcile exact request and ref state before retry. Do not automatically execute remote hooks, filters or repository-provided programs.
- Derived pack caches may use Git-format objects because **Git clients require them**, but that cache is not a writable second VCS engine. The native store may be BLAKE3/Zstandard; it need not adopt Git's physical packfiles, ref layout or SHA identity internally.

**Git visibility is a policy on refs, not a weaker definition of AVC source.** A native-only ref may intentionally contain conflicts or source constructs that Git cannot express. The user can resolve/transform them into a new representable candidate for the Git-visible ref. Advancing that shared ref must never silently strip native data or claim fidelity it lacks. This costs an extra qualification boundary and sometimes restricts the shared branch; the alternative is divergent, misleading parallel histories.

### Delivery sequence

The [roadmap](roadmap.md#stage-4--git-onboarding-early) owns cross-project ordering. Git delivery is incremental, not an all-features gate:

1. **Small local round trip (first):** import a verified complete Git tip into its deterministic native anchor, retain foreign-origin mapping, author a native child and export it with the exact original Git parent. Verify independently with stock Git. Declare the supported metadata/hash/source subset and refuse unsupported cases before effects. Existing native authoring is sufficient; advanced rewrite UX, filesystem capture, remote hosting and foreign partial mode are not prerequisites.
2. **Ordinary remote collaboration:** pinned fetch, durable upstream bindings, explicit rebase/export and guarded bare/HTTPS publication are available. The HTTPS subset is tested against stock Git over an isolated TLS connection, including a competing server update and a lost response. Use isolated Git stores, not competing Git/AVC ownership of one working tree.
3. **Foreign partial views and compatibility expansion:** offline reads and witnessed single-leaf edits create candidates in local SHA-1 views while reusing opaque sibling OIDs. Guarded publication to a separate local bare receiver preserves the exact candidate. Network publication and broader representability remain separate.
4. **Native hosting foundation:** native object/proof API, authenticated refs, durable owning closure and exact CAS. No Git smart protocol is required for native-only users.
5. **Git fetch frontend (later):** necessary Git smart HTTP protocol v2 fetch/ls-refs, deterministic Git objects/packs, stable mappings, ref visibility and cache correctness. Validate with unmodified Git clients.
6. **Git push frontend:** verify received Git objects, convert supported source/history and enforce native CAS plus Git old-OID/lease checks. Extend concurrency, response-loss and retention checks with this lifecycle.
7. **Optimize on demand:** protocol partial-clone/shallow capabilities, tags and caching where actual adoption needs justify them.

**Compatibility statement:** Users should eventually be able to collaborate with Git clients and Git hosts around representable history, not assume `git` commands can directly manipulate a local `.avc` database. GitHub/GitLab PRs and CI continue to operate on **exported Git commits**, not native-only objects. A Git frontend on AVC hosting does not automatically make AVC-hosted native-only revisions meaningful to ordinary Git tooling.

## Testable adoption contract

- First slice: import a small complete Git tip, author natively and export locally; stock Git verifies exact source and the original Git parent. Re-importing the same supported tip converges to the same native anchor.
- Remote collaboration slice: add push, upstream advancement and native amend/rebase, independently verifying source and ancestry. This is not required to declare the first local translation slice complete.
- Repeat import/export without duplicating native commits or advancing the wrong remote ref; handle an upstream force push and a lost push response.
- Test merge parents, executable/symlink semantics, non-UTF8 metadata, Git LFS pointers, submodules, empty directories, signed objects, and both Git hash algorithms.
- Clone a blobless/shallow *large* Git repository and perform a foreign patch/push without claiming native custody. Later convert to native only after full selected current source hydration.
- Offline foreign partial fetch must return promised/unavailable, not a clean missing-path result. Native full export must remain self-contained independently of Git.

The public product should distinguish **Native**, **Foreign Git view**, **Native with foreign ancestry frontier**, and **Complete native offline** in status/API output. These are real capability distinctions, not marketing synonyms.
