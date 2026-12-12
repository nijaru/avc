# AVC product direction and native architecture

**Direction: local-first source control for concurrent human and agent work.** Compare Git and native representations on the same tasks. Neither a Git-only review tool nor a replacement for Git is the predetermined outcome. The [implementation plan](roadmap.md#next-work) follows the [source and metadata comparison](research.md#incremental-source-control-december-11-comparison). The existing [format](format.md), [storage](storage.md), [sync](sync.md), [Git bridge](git.md) and [editor](ux.md) contracts still govern shipped code in this experimental repository.

The November 2 and November 3 implementations/specifications were *unreleased prototypes*. Their code and ~187 KB research corpus are historical evidence in [Git history at af66a638](https://github.com/nijaru/avc/tree/af66a63898f383b596e4828199dc625a80e28a72). Nothing there is a compatibility contract. New format objects should have **new IDs and fixtures** rather than shims to obsolete kinds.

## 1. Product definition and target workflows

A developer should be able to keep editing while several contributors independently read, change, compare and return exact source. A contributor might be an offline human with a complete store or a short-lived agent with access to a few files. Neither needs to claim a shared branch or another person's directory to start. A reviewer can combine proposals, test an exact result and publish only if the intended target still matches.

### What a write must do

Use four separate identities: the source value, an immutable authored revision with ordered parents, the logical change across rewrites, and a mutable name with a lease. A worktree's selection and undo history are local. Two revisions may have identical source and different ancestry; neither their blame nor their publication rights follow from tree equality.

1. **Prepare independently.** Read paths at a pinned base, check all expected entries and build a candidate without a checkout. A complete local store must work offline. A partial client must distinguish unknown from absent; it can return a conditional proposal, not an offline completeness claim.
2. **Keep work before sharing it.** A caller may discard scratch, request private retention or author an immutable revision without moving the shared name. Only acknowledge retention after the holder owns the required bytes and recovery record. A disconnected contributor keeps the proposal until publication is reconciled. A client that only submits a proposal need not pay for a separate private pin.
3. **Integrate explicitly.** Compare the exact inputs, preserve unresolved choices, keep the logical change ID through replay and issue a new revision for changed parents. If two agents race, the loser still has a proposal. Recheck the whole batch on the winner's tip; never silently overwrite an overlapping edit.
4. **Publish narrowly.** Treat the target lease, verified store snapshot and request identity as separate checks. Unrelated writes can invalidate the snapshot without invalidating the lease. [Restart verification with a bounded retry](storage.md#publication-after-verification), never silently retarget the proposal. Protect accepted objects, move the requested name and record the result atomically. A lost reply retrieves that outcome, not the name's latest value. Applying files or pushing to an external Git host has its own recovery protocol.

### What to compute eagerly

**Working choice:** keep AVC's exact snapshot root at the durable native revision boundary. Use small witnessed changes as the input to preparation, not a second durable definition of the revision. This gives immediate source equality, contextual path proofs and offline reads without a parent replay. It does not require building every query index on the write path.

| Data | Rule |
| --- | --- |
| File contents, source choices, parents, authored metadata, required Git origins and recovery ownership | Protect before acknowledging the operation that promises them. Never reconstruct intent from equal content. |
| Changed paths, blame, path history, search and Git projections | Derive on demand. Key by exact inputs and algorithm version. Parent-relative results need the comparison parent; Git projections need origin and export policy. A miss costs work, not correctness. |
| Workspace files and private notes | Belong to their own workspace or owner. Never export implicitly, or treat a checkout as a rebuildable cache of unsaved edits. |

**Challenger:** accept an immutable, validated first-parent edit set and derive the directory index later. A change ID or log position is not a source commitment. Until the root can be independently checked, no path proof, native snapshot export or root-based approval is available. An offline store needs every reconstruction dependency or an independently sufficient checkpoint. Test the cost of the first such request with all derived data removed. Keep this a separate experiment, not a second interpretation of v1 bytes.

Use one embedded store and no required background process for the local comparison. A different index layout, a separate physical store and moving computation to a server are independent decisions. Only change one at a time.

### Review a set of changes (proposed)

The unit of review is a particular combination, not a stack of individually green branches. Suppose one change switches a configuration unit from seconds to milliseconds. Another sets a timeout to 30 assuming seconds. They merge cleanly. The reviewer needs to know that an assumption changed, which proposal to revisit, and whether a test ran on the combined result.

1. **Collect.** Resolve an integration tip and each proposed commit once. Show the exact base, author, changed paths and modes. Start with local direct children of a common base. No agent protocol is required. An optional declaration says “this proposal also depends on these unchanged paths at this base.” Bind it to the exact proposal. Distinguish no declaration from an explicitly empty list.
2. **Compare.** For each selected proposal, compare its declared inputs with the result of the other selected changes and any target advance. Report the old and new bindings and which changes touched them. Check both directions, independent of selection order. Separate write collisions, changed inputs, unavailable inputs and missing declarations. Never infer independence from a clean merge or claim to know what an agent read.
3. **Preview.** Show the combined diff relative to the target, the contribution of each proposal and the interactions. Dropping a proposal recomputes the preview from the pinned inputs, not an inverse patch. A changed input requires fresh review; an unresolved collision requires a new proposal. A reviewer can inspect a risky combination without approving it.
4. **Hand off.** Bind approval to the target, selected commits, declarations, acknowledged changes and exact result. Bind any external check to the commit it actually tested; never transfer a green check to a new combination. Produce a local Git commit for existing review and CI tools. Do not push, change the active branch or install the result in the developer's folder.

This is a review aid, not a semantic merge oracle. A declaration can miss a dependency, and a changed file need not invalidate a change. If useful declarations require agents to predict every dependency, drop that feature. If ordinary Git review plus testing the combined commit is just as effective, stop rather than build an inbox around it.

### Scope of the native implementation

The current native system is the baseline. The Git review workflow above is one interoperability test, not the product boundary. A hosted service, universal proposal format and multiple production backends are not prerequisites.

Native workflows already designed or under development:

1. Clone a normal repository, edit with ordinary tools, inspect/commit/rebase, share via GitHub/GitLab (Git adapter).
2. Clone/fetch a native source tip without all historical blobs, then expand history/paths on demand; explicitly obtain a full offline repository/backup.
3. Make changes or compare source by immutable ID without a working copy; reject stale conditional writes and ref races.
4. Manage multiple independent or dependent changes; compose exact candidate source for review/test, optionally in one working directory.
5. Preserve captured unfinished work separately from authored history and recover after interruption or source checkout failure without overwriting a later editor's changes.

**Not owned by AVC:** an agent harness/orchestrator, editor CRDT, test/build runner, runtime/VM snapshots, environment setup, code review SaaS, deployment platform, or mandatory hosted forge. These use AVC's source APIs as clients; they need not contaminate source identities.

**Optimization target:** correctness and the end-to-end cost of useful tasks under actual CPU, SSD, network, memory and concurrency conditions, rather than optimizing an isolated hash or claiming universal superiority over Git/Scion/Jujutsu.

### First differentiation test, before hosting or advanced UI

Both Git and AVC can compose changes without a checkout. Compare the cost from first read to recoverable result, including stale retries, offline reopen and ordinary editor use. Also test whether interaction reporting improves a real review decision. See [research §12](research.md#12-evidence-first-resolution) for earlier comparisons.

Before declaring the selected conflict format stable, **reuse published Jujutsu/Pijul counterexamples and merge-evaluation datasets** to examine repeated rebase/revert and independent edit order, running fresh tests only where AVC's exact signed terms or source witnesses differ. AVC **does not claim** Pijul-style commutation or complete latent-intent preservation from its snapshot representation. The test is a **release-gate falsification of the chosen model**, not permission to silently change released source objects or to restart open-ended research. See [Stage 1A](roadmap.md#stage-1a-research-resolved).

## 2. Logical model and one source authority

Sections 2–8 describe the **native system**. A Git-only review experiment instead uses [Git objects and refs](git.md#local-review-experiment) directly. No repository has two competing histories.

**Selected:** immutable **snapshot-root persistent Merkle source trees** with incremental path-copy updates, plus immutable authored revisions and distinct stable logical ChangeIds. This is not a full copy of a repository per revision. A changed path rewrites only touched directory-map nodes and parent links; unchanged blob/tree IDs are reused.

- Canonical **Blob**: exact bytes; no automatic text normalization.
- Canonical **Map**: directory bindings with file/executable, symlink target, directory, or unresolved conflict.
- Canonical **Conflict**: normalized signed exact-entry terms (plus/minus), with lossless opaque binary/type/delete alternatives and bounded composition. Merge driver results are exact source values, never marker text as authority.
- Canonical **Revision**: exact source root, ordered parent RevisionIds, authored metadata and stable logical ChangeId. Amend/rebase never mutate a Revision; an unchanged rebase can retain its exact ID.
- **Private local view and operation log:** mutable source selections, work handles, ref generations, checkpoint roots and transaction receipts in a separate durable metadata authority.
- **Derived data:** changed paths, rename/copy heuristics, blame, path history, source search, rev graph accelerators, Git mappings and review/test attestations. All can be rebuilt or separately maintained; none is a second canonical source/history interpreter.

A complete source root uniquely describes one **typed source value**, including unresolved alternatives, independently of its history and physical compression. Two histories can share the same source root. Authored history has ordered parents; unknown foreign/promised ancestors are never fabricated as root revisions. A ChangeId identifies ongoing authored work, not a context-free patch or a permission to apply it to any arbitrary base.

Canonical v1 is precisely specified in [format.md](format.md): typed domain-separated BLAKE3-256 IDs, fixed-width little-endian deterministic payload encoding, path-compressed radix with 32-binding leaves, and flat signed conflict expressions. **Those choices are selected for implementation**, not indefinitely open architecture votes; fix a demonstrable flaw while the format is unreleased and version released changes.

## 3. Fundamental invariants

1. **Exact source:** every admitted complete native source root reconstructs the same exact typed namespace independent of origin, ancestry, OS or storage location.
2. **Single authority:** only canonical immutable source objects define source bytes/conflict values. A change log, foreign SHA, cached index or operation receipt never supersedes them.
3. **Honest durability:** success for a protected root, backup, checkpoint or remote publication implies its declared owning closure is verifiably durable in the stated domain. A partial client is not a full offline copy.
4. **No false absence:** a promised/unknown/unauthorized/missing object or ancestry is not an empty file/directory, a nonexisting path, or a valid root ancestor.
5. **No lost uncertainty:** meaningful unresolved source alternatives survive as typed values. If operation/resource limits prevent safe source construction, retain the exact inputs and return pending/refusal.
6. **Conditional effects:** shared ref updates and source edits have exact expected-version/value witnesses. No implicit force overwrite or last-writer-wins.
7. **No false filesystem ownership:** ordinary working directories can be written by external processes; source observation is not an atomic multi-file instant. Materialization is guarded and crash-recoverable, not assumed atomic.
8. **Offline-first, service-optional:** a full native repo/backup can read, edit and verify retained source without Git, daemon, filesystem mount or network.
9. **No unrequested execution/disclosure:** reading/importing/materializing source does not execute repository hooks, generators, agents, build steps or downloaded code; private checkpoints and evidence are not shared implicitly.
10. **Foreign honesty:** Git object identities cannot be converted into native BLAKE3 IDs without their bytes. An incomplete foreign Git view remains distinct from a verified native source root.

## 4. Selected storage architecture

The [Git adapter](git.md#available-local-round-trip) admits a verified complete SHA-1 current tip from a local store or a pinned remote branch into its deterministic native anchor, and exports native history as candidate Git objects with exact mapped parents. Native-born zero-parent revisions export as Git roots without requiring a prior import. Original foreign metadata publishes in the same native transaction as the anchor and receipt. Export mappings are derived data; no Git ref or competing working-copy authority is introduced. Missing metadata for known import anchors refuses rather than falling back to native-root export. Selected-history transfer preserves retained Git origins and restores offline. An explicitly configured upstream retains its endpoint, branch and last pinned observation. Fetch does not change the Git ref. Guarded publication records an exact intent, requires a Git fast-forward, and checks the old OID in either the local ref transaction or the smart HTTPS server. A separate acknowledgement does not confer authority on the native tracking name.

**Selected local backend (SQLite-only resolved 2026-11-09):** one transactional SQLite (WAL/FULL) store owns everything physical: bounded canonical payloads as immutable rows, per-worktree CAS selections, and immutable before/after receipts **in the same transaction**. Logical hashes are computed from canonical payload bytes; canonical v1 IDs are independent of physical storage. Current bounds are explicit: 16 MiB per payload, 256 MiB per closure, 100,000 objects. These are implementation resource limits, not a maximum valid repository lifetime or history size. Separate source-operation, metadata-page and history-traversal budgets as those paths evolve; [storage §4](storage.md#4-verification-closure-and-physical-identity) owns their scope.

A durable write is one SQLite transaction—payload rows, selection CAS and receipt commit together; acknowledgement follows the completed transaction. Crash before commit leaves nothing; a lost response is reconciled by retrying the stable request key. A checked `FULL` WAL-checkpoint fence gates reopen and receipt acknowledgement, and a handle with a surviving transaction is retired, never self-reported. Source-only and selected-history exports independently restore without a service. Explicit history transfer preserves the selected source separately from the authored head and includes its complete native owning ancestry, not named refs, local operations or workstation state. The detailed failure windows, SQLite authority records and filesystem protocols are [in storage.md](storage.md).

The earlier hybrid (SQLite metadata plus sealed raw payload files) was **replaced after an equivalent-work control comparison** found it justified none of its extra physical complexity at the supported bounds ([research §14](research.md#14-sqlite-only-storage-decision-and-equivalent-work-control-november-6-2026)). Segments, extents, compression and streaming beyond the bounds are **deferred to measured need**, not a mandatory architecture; there is no second backend, backend flag or provider trait. Older physical schemas and other unrecognized stores are refused with no automatic migration, and canonical IDs and existing source-only export framing are unchanged.

## 5. Source edits, conflicts, history and parallel work

**Source edit API:** read/diff/apply/merge operate by immutable exact roots and typed path witnesses. A small update uses structural sharing, not the old prototype's FlatMap whole-tree rebuild. A native thin client with a trusted complete root and validated Merkle path/sibling proofs may compute a conditional new root without all sibling bytes; the full holder validates and durably owns all missing dependencies before publication.

### Independent candidates (target)

A candidate answers “what would the source be?” It does not answer “who owns these bytes?” or “which name should move?” Keep those decisions separate. This is a library boundary, not a new canonical object, branch type or command family.

- **Prepare** against an immutable base root. Check the whole batch of typed witnesses under [format §H](format.md#h-conditional-edits-and-structural-operations). Return the exact result root, required new objects and any checked structural evidence. Distinguish a conditional result built from proofs from a complete result. Neither changes the editor, authors history or grants durable custody.
- **Inspect and compose** by exact roots. Compare proposals against their common base, not against whichever selection is current. Only replayable witnesses bound to the exact base and result can establish a move. Without them use snapshot semantics. Two recipes can yield the same root: never key intent by root alone. A conflict is inspectable source; missing evidence or exhausted work limits are not conflicts.
- **Retain** only on explicit request. Scratch belongs to the caller until a complete holder verifies and pins the requested inputs, result and any evidence promised for replay. Return a private recovery handle only after commit. A handle is neither a published name nor permission to export private inputs. A receipt mentioning an ID is not a retention policy. For named file batches, a [caller-owned proposal file](sync.md#recover-a-file-proposal-after-a-restart) preserves retry inputs across restarts. It does not protect the base history. A separate [portable history export](sync.md#recover-an-unpublished-child-without-the-original-repository) preserves the exact unpublished revision and its ancestry, not its publication rights.
- **Promote** to one explicit destination. Saving to a worktree checks its selection generation. Publishing an authored child to a named ref checks the name, revision and generation, never the editor's selection. The holder reconstructs conditional results and admits protected objects, the transition and its receipt together. No stale attempt silently retargets a proposal. Publication does not consume a private pin or apply files.

Keep the existing editor commands as consumers of these operations. A plain commit need not expose an intermediate handle. A branch switch still needs a recoverable filesystem plan; a Git push still needs a durable external intent. Share preparation and verification where the rules match, not a universal transaction over SQLite, files and peers.

**Merge:** versioned deterministic three-way value merging with an explicitly known unique base; multiple maximal bases require a verified explicit base selection in v1 rather than an invented virtual base. Independent content/mode changes may combine; binary, directory, symlink and deletion conflicts preserve typed alternatives. The canonical expression is **normalized signed multiset terms** to avoid uncontrolled nested same-path conflict values. Unknown merge base or transient resource failure yields a pending result, not a fabricated semantic conflict. A source result may be unresolved yet authored; conflict presentation is not source authority. Specific rules and bounded text driver are in [format.md](format.md).

**Explicit ancestry authoring:** `commit --merge-parent` records `[selected head, explicit parent]` for already-selected source, without inferring a base or computing a merge. It accepts dirty or conflicted candidates and records intent, not evidence that either parent's changes were included. Source composition and history parentage remain separate concerns; [storage §2](storage.md#2-sqlite-authority-and-local-record-model) owns validation and retry scope.

**History editing:** tip amend, scoped transactional undo, single-change rebase and explicit linear restacking are implemented. Amend preserves ChangeId and ordered parents, retains its predecessor locally and publishes with a typed receipt. Rebase preserves original authored metadata and replays against the exact original comparison source and exact new parent; it does not infer a merge base. Restack applies that same transformation to a nonempty linear descendant range after an exact excluded base, preserving empty changes and retaining a complete oldest-first predecessor/successor mapping in one atomic receipt. It does not flatten merges, discover other descendants or move names. Nonlinear restacking and exact split/fold/divergence lineage remain targets. Selected source and authored head are distinct: amend intentionally authors selected source; rebase/restack refuse selected-but-uncommitted changes rather than silently discarding or replaying them. Preserve the differing-unresolved-base refusal until an exact safe rule replaces it; arbitrary conflicted-history rebase is not established. [UX §3](ux.md#3-exact-authoring-and-change-editing) and [storage §7](storage.md#7-operation-journal-and-retryundo) own behavior and publication. Nothing is deleted today. Future reclamation must follow declared refs/pins/undo retention, not infer ownership merely because audit metadata mentions an ID.

**Selection ownership:** each worktree's selected source and authored head share its own generation. Exact revision selection advances both in a detached worktree without writing files, after refusing dirty selected source and verifying the destination's current source. An attached local branch follows its worktree's authored head; attachment changes share the same generation fence as authoring. Named revision references own independent per-name generations in the same SQLite authority: immutable ref journal rows own both transitions and receipts, with indexed latest-generation lookup rather than a mirrored mutable ref registry. Moving an alias never changes selected source/head; authoring and rewriting do not move aliases or Git tracking names. Offline `history receive` admits verified objects and moves only the requested name in one transaction. The authored tip is pinned, and each ancestry root must already be retained here without a Git origin. This binds content, not the identity of its author. Metadata-only selection and attachment do not rewrite files. `branch switch` and same-directory Git fast-forward explicitly change live files under a durable workspace plan. The target workspace contract distinguishes authored tip, checkout basis, saved draft and live files, so a metadata-only rebase does not imply that disk contains the rebased tree. [Storage §2](storage.md#2-sqlite-authority-and-local-record-model) owns those transitions.

**Composed changes:** GitButler-like independent/dependent stacks are a higher-level **derived view**, not another canonical patch graph. A human can select stacks in one directory, assign hunks to specific changes, or perform optional `absorb` with unambiguous preview. Agents can use distinct writable directories, explicitly coordinated shared views, or checkout-free conditional source APIs. Filesystem/process isolation is different from source change ownership.

## 6. Native fetch and Git adoption

Today's native clone exchanges complete history, sometimes in stages. The target default resolves one exact selected current ref, fetches current working source for ordinary tools, and retrieves a bounded (initially 64 first-parent revisions) history horizon rather than all old file blobs. Sparse/no-checkout agents obtain requested objects and authenticated path proofs, batch missing data, and can deepen/fully hydrate. Full offline completeness is an **explicit verified promise**. Native refs publish with durable closure and per-ref conditional CAS, not global branch locking. [sync.md](sync.md) owns transport, availability states, security and consistency.

**Git is early adoption, not native backing.** For ordinary repos, import/verify all selected tip source bytes into a native root, retain a *foreign ancestry frontier* for missing old Git history, and export/push representable native commits against the exact Git remote/ref with a lease. A huge filtered Git repository may instead be opened as an **explicit foreign partial view** and support Git-relative edits/push without claiming native source IDs or offline complete custody. See [git.md](git.md); no hidden dual-write Git checkout by default.

### Git compatibility for native repositories

A native repository has one canonical source/history engine. Its Git bridge handles import, export and synchronization. The following hosting design is conditional on pursuing native hosting.

A native branch designated **Git-visible** must satisfy an exportability policy at every accepted ref update: its source, supported ancestry, commit metadata and required Git object mappings must be representable at the corresponding Git ref. The translation and native ref advance are one conditional publication decision; a Git push must compare the advertised old Git OID **and** the underlying native ref generation. If an update is not exportable, reject that update on the Git-visible branch or use an explicitly separate native-only ref; **never silently omit conflicts/empty directories, advertise stale Git data as current, or allow independent drifting Git and AVC heads under one ref name**. Unresolved source, unsupported gitlinks/metadata, incomplete ancestry and signatures that cannot be preserved are explicit conversion failures. Native-only refs retain AVC's full semantics.

Derived Git OIDs are cached by exact native revision, Git object format and export policy with reproducible output, alongside foreign-origin mappings. Git SHA-1 versus SHA-256 is selected per Git-facing repository/protocol contract, not interchangeable digests. Existing unchanged Git objects may retain their OIDs. Native history rewriting creates newly translated Git commits and requires guarded, explicit updates; it does not preserve previous Git signatures or original Git OIDs. Repository permissions, hooks/filters, Git-client behavior and safe pack negotiation belong to the protocol adapter, not native object identity.

**Sequence:** first ordinary Git remote interoperability, then native hosting/source APIs, then Git protocol v2 fetch and safe ref translation, then Git push and partial/shallow capabilities if the user workload justifies them. Do not maintain a second Git-native AVC backend, a writable shadow Git repository, or a new source-history implementation merely to serve existing Git tooling. See [Git contract](git.md) for semantics and [roadmap](roadmap.md) for gates.

## 7. Implementation shape and boundaries

The Rust implementation should have one owner for each concern, organized by **clear types and failure boundaries**, not one crate per conceptual noun:

- Canonical codec/ID and persistent source tree library.
- Pure conditional source editing, diff, merge, revision and conflict logic.
- Physical object store + local SQLite root/operation authority; deletion/GC lifecycles only when a measured reclamation need requires them.
- Filesystem capture/guarded materializer, private recovery and local workspace selection.
- Native object/proof/remote and separate foreign Git adapter.
- Thin CLI/TUI/agent bindings that call the same library rather than reimplementing semantics.

The complete holder now shares [proof reads](sync.md#one-snapshot-for-several-proofs) and admits [atomic file batches](sync.md#first-batch-replace-existing-files-on-one-named-tip). The [race and retry comparison](research.md#two-proposals-on-one-named-tip) found repeated checks of untouched history and source, while constructing the one-file edit took microseconds. Share verified work inside a bounded request, not through a persistent trust flag. Keep the current representation as the control; these measurements do not settle cold reads, wide maps or history encoding.

**Repository incrementality is unfinished.** The pure engine path-copies source nodes, but repository source-edit/commit paths still load/verify whole source closures. Store-backed reads and validated unchanged-subtree reuse must reach the command path before claiming end-to-end incremental costs. Keep explicit full verification and untrusted-import validation; do not fix this by adding another backend.

No production scaffold merely for a future optional service. Keep APIs typed: `Stale`, `NeedObjects`, `Unauthorized`, `Corrupt`, `Conflict` and `Pending` are distinct. Use content hashes as integrity, not authorization; scope remote path proofs to avoid information leakage.

## 8. Design freeze and falsification

Verified [linear Git continuation](git.md#design-gate-continue-shared-history) and [streamed history](storage.md#resource-scope-and-repository-incrementality) address the earlier failures within their supported limits. Keep those regressions. Before freezing source identity, settle [cross-path conflicts](format.md#i-format-conformance-before-a-stable-release). Independent file proposals do not depend on that choice. Existing invariants still apply:

- Independent codec vectors, insertion-order/property/fuzz tests and incremental radix edits.
- Typed signed-conflict algebra, real text merge, repeated rebase/revert and adversarial file/path/binary cases.
- Integration fault coverage of the SQLite-only store's transactions, receipts, CAS and handle retirement (the hybrid-versus-control comparison is complete: [research §14](research.md#14-sqlite-only-storage-decision-and-equivalent-work-control-november-6-2026)). Durable admission rests on the documented SQLite WAL/FULL contract—the same class of upstream contract Git's `core.fsync`/lockfile discipline and Fossil's SQLite store rely on—so AVC qualifies its integration, not arbitrary OS or hardware, and promises no power-loss immunity. GC and backup tests arrive only with those lifecycles.
- Real small Git repo round trip; honest huge filtered foreign Git source; native selective clone and conditional agent edits.
- Measured cold/warm end-to-end tasks vs Git/Jujutsu and representative native workloads.

If one exact counterexample invalidates an invariant or a controlled complete-task comparison exposes an unacceptable design cost, revise the owner and **replace** the unreleased format/code coherently. No stable released IDs or format freeze before the conformance and interop checks above; the experimental label and independent-backups warning stand while the format is unreleased. Continue changes that don't depend on an open representation choice, with equivalent-work checks. If a design changes, update its contract owner before its command surface.

**Current repository state:** see [README](../README.md). The superseded experimental codec, its tests/fixtures and associated CI were intentionally retired from the active tree; old code/results are available at [the preserved pre-cleanup commit](https://github.com/nijaru/avc/tree/af66a63898f383b596e4828199dc625a80e28a72). The new library, independent reference and experimental repository with selected source and basic authored history now implement the current contracts in part. Read the README and roadmap for exact available operations and remaining gates; do not resurrect the obsolete format.
