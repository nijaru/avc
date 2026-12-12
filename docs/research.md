# AVC — adversarial architecture decisions and evidence

## Direct-child verification

A named file batch now [continues the parent walk](storage.md#publication-after-verification) rather than traversing ancestry a second time. The parent must still be complete. The new walk saves metadata reads, not a second pass over all blob bytes: [06d6c89](https://github.com/nijaru/avc/tree/06d6c89) already cached authenticated blob facts within an attempt.

| Extra historical versions | Publish (ms), before → after | Replay (ms), before → after |
| --- | ---: | ---: |
| 0 | 6.55 → 6.50 | 9.63 → 9.40 |
| 128 | 9.19 → 8.46 | 12.08 → 11.29 |

[Release samples](evidence/direct-child.csv), M3 Max, in build order base/new/new/base. Each run used fresh `tests/thin_receive.rs` holders with zero or 128 extra 1 KiB versions. For each of eleven new names at the same tip, prepare a change to asset 5 with a distinct change ID, time publication and then time identical replay including its durability fence. Check the returned receipt and independently verify the child outside the timers. Medians exclude trial zero for each holder (20 observations per cell). The payload and source repeat across trials, so this measures a warm store with deduplication, not fresh uploads. Ranges overlap. The ordinary case barely moved; this is not evidence of edit-sized publication or improved concurrent throughput.

## Named file batches and publication

**One shared read and snapshot-scoped admission reduced median race time, but unrelated writers still forced retries.** Compare [932190b](https://github.com/nijaru/avc/tree/932190b) with the [local batch implementation](sync.md#one-snapshot-for-several-proofs). Same M3 Max, release builds, disposable stores, alternating build order, rotating fixture order. [Raw microseconds](evidence/thin-publication-2026-12-12.csv) include warm-up round zero; medians below use rounds 1–8, in milliseconds (control → new).

| Fixture | Two proofs | Final receive alone | Race through disjoint retry |
| --- | ---: | ---: | ---: |
| Ordinary | 1.48 → 0.37 | 7.59 → 6.12 | 58.14 → 46.79 |
| More history | 13.94 → 6.30 | 18.54 → 11.77 | 108.69 → 78.02 |
| Larger tip | 25.66 → 6.28 | 32.33 → 12.88 | 153.56 → 80.54 |

Use the `tests/thin_receive.rs` holder, adding four historical 4 MiB versions or enlarging assets 91–94 to 4 MiB each. Time from requesting proofs for assets 5 and 68 (two calls versus one batch). Construct two single-file children, open separate handles, race on a barrier, require one stale generation, reprove that file and check its old binding before issuing a new request. Stop after the second publication. Reopen, check generation three and verify the final revision outside the timer. This measures a caller allowed to read both files, not arbitrary proof coalescing or multi-file write throughput.

On the larger tip, four processes each published a different file (5–8) to a separate name starting at the same revision. From releasing the barrier to observing all four completion files, median time fell from **113.13 to 87.80 ms**, including **14 caller retries across 32 publications** versus none on the control. On `PublicationBusy`, each process waited its slot number (1–4 ms) and retried identical inputs, at most eight times. Check all four generations and verify the revisions afterwards. Internal restarts are not counted. Processes opened and prepared serially before the barrier: a preliminary simultaneous open encountered `DurabilityPending`. These numbers exclude startup contention, do not establish fairness, and do not compare storage formats. Unrelated history still costs a full check.

## Admission under concurrent writes

**A verified transaction can save work, but its snapshot covers the database, not just the leased name.** A disposable [7ff20a4](https://github.com/nijaru/avc/tree/7ff20a4) experiment extended the [two-proposal study](#two-proposals-on-one-named-tip) to publishing one file. No repository format or production path changed.

### What was reused

The control followed [receive_file_replacement](../src/repository/transfer.rs). The prototype began a deferred SQLite transaction, verified the original parent graph without the proposal, and kept typed blob IDs and lengths, not blob bodies. It reused those records for the tip inventory and child verification while still checking contextual limits. It applied the replacement through [ObservationView](../src/engine/observation.rs) and staged the submitted blob, newly constructed maps reachable from the result and the revision. Retained IDs still had to match exactly when staging supplied bytes. The same transaction checked the name, ancestry roots and request, installed objects and recorded the receipt. It took the writer lock at the first write. The experiment combined these changes; it did not isolate their individual contributions.

[Paired samples](evidence/admission-2026-12-12.csv), same machine, release settings and three [fixtures](#race-and-retry) as before. In each fresh store use two names on the same parent, replacing file 5 on the first and file 6 on the second. Alternate which implementation goes first. Time only receive on open handles, not proof preparation or reopen. Verify both children, names, bytes and executable modes after reopening. Medians in ms over ten pairs per fixture after excluding round zero:

| Fixture | Current | Deferred |
| --- | ---: | ---: |
| Ordinary | 7.39 | 6.02 |
| Extra history | 19.39 | 12.31 |
| Larger tip | 29.41 | 11.63 |

All 30 pairs favored the prototype. The seven [thin receive tests](../tests/thin_receive.rs) passed on the original and when routed through the prototype with bounded busy retries. This covers the default profile, not equivalence for all limits, memory use, crash windows or other mutation paths.

### What invalidated the snapshot

A deterministic hook let a second connection commit after staging, just before the control called `publish_reference` or the prototype called `insert_reference`. All four deferred attempts hit [SQLITE_BUSY_SNAPSHOT](https://sqlite.org/isolation.html) (517). Rolling back and starting over with the same inputs and request key distinguished four different outcomes:

| Intervening commit | Current path | Deferred path after restart |
| --- | --- | --- |
| Move a different name | Published | Published |
| Advance the same name's generation without changing its revision | Stale | Stale |
| Complete the identical request | Original receipt | Original receipt |
| Damage an ancestor-only blob without moving the name | Published; later verification failed | Refused; no receipt or ref movement |

The last row is deliberate fault injection, **not a normal AVC writer**. On a disposable store with the immutability trigger disabled before preparation, the other connection replaced file 95's historical payload with equal-length zeroes. The current path committed a child and receipt; after reopen its name still pointed at that child and verification reported a hash mismatch. The original check had been true when performed. A lease alone cannot certify continued custody. The prototype detected a committed SQLite change, not arbitrary physical damage invisible to SQLite.

### Cost of unrelated writers

[Four-writer samples](evidence/writers-2026-12-12.csv): four pre-opened handles, independent names at one larger tip, distinct edits to files 5–8 prepared before a common barrier. Time to first and last acknowledgement from barrier release, not CPU or lock time. Rotate modes, exclude round zero. Verify all four children, generations and receipts afterwards. The harness immediately retried database-busy failures with the same inputs after checking the handle was idle, at most 16 attempts per request. This stress policy is not a recommended retry loop.

| Mode | Median first (ms) | Median last (ms) | Last range (ms) | Retries across six rounds |
| --- | ---: | ---: | ---: | ---: |
| Current | 61.8 | 91.8 | 80–109 | 0 |
| Deferred prototype | 26.2 | 77.5 | 71–236 | 51 |
| Same prototype, immediate writer before verification | 18.2 | 92.5 | 72–407 | 0 |

The deferred path incurred 31 stale snapshots and 20 other busy retries for 24 successful publications. A better median did not buy predictable completion. Taking the writer lock first avoided retries here but serialized history checks. Six rounds cannot establish tail percentiles or sustained throughput. Test [bounded restart and progress](storage.md#publication-after-verification) before adopting either strategy.

## Two proposals on one named tip

**Finding: remove duplicate verification within a request before changing the history format.** In a disposable release build of [f6ba945](https://github.com/nijaru/avc/tree/f6ba945), a client's proof check and one-file replacement took 9–12 µs at the median. The holder spent milliseconds checking and loading data the client never saw. A thin response does not imply a cheap read.

### Race and retry

[Individual samples](evidence/named-proposals-2026-12-11.csv) are in microseconds. Run numbers restart in each of the four separate experiments (AVC, Git, proof pair, instrumented retry); only the two proof columns are paired observations. Warmups are excluded. The first two experiments ran seven measured rounds, the others eight.

Apple M3 Max, macOS, Rust 1.100.1, default release features, Git 2.56.1. Start with [the thin receive fixture](../tests/thin_receive.rs): 96 distinct 1 KiB repeated-byte files, then delete file 95. Replace files 5 and 68 independently, append three bytes each and set executable mode. Rotate three fresh-store cases: ordinary, four additional historical versions of a now-absent 4 MiB asset, or files 91–94 enlarged to 4 MiB each at the tip. Discard one warmup per case. Medians in ms over seven warm runs per case, total ranges in parentheses. No network.

| Fixture | Prepare both | Race | Refresh and retry | AVC total | Git script total |
| --- | ---: | ---: | ---: | ---: | ---: |
| Ordinary | 1.3 | 59.4 | 10.1 | 72 (52–82) | 157 (137–173) |
| Extra history | 13.0 | 82.3 | 27.8 | 123 (108–127) | 155 (139–172) |
| Larger tip | 24.8 | 100.8 | 47.6 | 173 (159–192) | 162 (130–203) |

AVC used the in-process API. Prepare two proposals sequentially from one lease. Race includes opening two writable handles, concurrent submission behind a barrier and joining both threads. Retry includes checking the outcome, refusing the stale proof and resubmitting on the new parent with the same logical change ID after checking the old entry. Total ends at the second acknowledgement; phase medians need not sum. Outside timing, reopen, recover the first receipt after the name moved again, and check parents, both payloads and modes, the other ref, saved selection and live bytes. A separate same-file check discarded the first reply, reopened, recovered the winner and rejected the loser's original witness against fresh bytes. This simulated reply loss, not process termination.

The Python control invoked Git CLI plumbing on loose objects: `ls-tree`, `cat-file`, `hash-object -w`, `mktree --missing`, `commit-tree`, concurrent `update-ref` with the old OID, then re-read, check the loser's old entry and rebuild. It checked the final parents, files, modes, original branch, staged tree and dirty file, then ran `fsck --full` outside timing. **Do not rank engines by these totals.** Git paid process startup but neither checked full custody per operation nor provided generation fencing or receipt recovery. Neither run included private durable proposal pins, initial import, cold storage, a Jujutsu editor workflow or remote transfer.

### Where the time went

A separate instrumented run timed the successful uncontended retry inside [receive_file_replacement](../src/repository/transfer.rs), excluding fetching its proof. Eight post-warmup medians per case, ms. Publication includes transaction acquisition, admission and commit, not just lock hold time.

| Fixture | Verify retained history | Load tip | Construct edit | Check result source | Check child graph | Reconcile and stage | Publish |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Ordinary | 0.38 | 0.31 | 0.009 | 0.14 | 0.25 | 0.73 | 8.88 |
| Extra history | 5.21 | 0.36 | 0.011 | 0.14 | 5.06 | 0.81 | 11.20 |
| Larger tip | 5.46 | 5.53 | 0.011 | 2.44 | 2.58 | 7.09 | 11.48 |

The old graph is checked before any overlay can mask missing objects. The new graph then reaches the old history again. Staging encodes the result's whole source closure, including unchanged files. A faster directory tree alone removes neither cost. On the small case opening a writable handle separately took about 12 ms; don't attribute the whole race to verification.

### Shared proof experiment

Alternated the order of two existing `prove_ref_file` calls and one disposable two-path prototype, on the same open holder. The prototype checked one lease, verified the complete revision graph once inside a SQLite read transaction and used `read_path_scoped` to collect each map route and decode its file instead of loading every tip blob into an engine. Eight paired post-warmup medians per case, ms:

| Fixture | Two separate calls | One batch |
| --- | ---: | ---: |
| Ordinary | 1.31 | 0.27 |
| Extra history | 12.84 | 6.13 |
| Larger tip | 23.92 | 5.77 |

Revision, ordered map payloads and file bytes matched exactly. Stale leases, a damaged historical blob and a deleted historical blob refused. All seven existing thin-receive tests passed on the original build. These are **proof generation** results, not a measured improvement to the full race. The prototype combined two changes (shared verification and no whole-tip load), covered only existing files and did not reproduce every source and aggregate resource limit. It was discarded. The [batch contract](sync.md#one-snapshot-for-several-proofs) keeps those limits and forbids carrying this evidence across requests.

## Incremental source control: December 11 comparison

**Separate three choices.** What must survive to reconstruct a revision? Which indexes make reads fast? When does a shared name move? A changeset log can feed a persistent radix or Prolly tree. A snapshot store can derive a changed-path index. Neither dictates a service, a filesystem, or the Git protocol.

| System and evidence | Consequence for AVC |
| --- | --- |
| [Scion](https://www.anthropic.com/research/redesigning-source-control) records first-parent changes and separates creating them from moving a ref. [Mononoke's Bonsai implementation](https://github.com/facebook/sapling/blob/6c33b1abc60563715db3594238f2c5566a00556c/eden/mononoke/mononoke_types/src/bonsai_changeset.rs#L244-L284) validates paths and copy parents; its [derived data framework](https://github.com/facebook/sapling/blob/6c33b1abc60563715db3594238f2c5566a00556c/eden/mononoke/docs/2.3-derived-data.md) tracks dependencies, backfills and Git views. | Compare an authoritative edit log with immediate roots. Time the first read after a cold start too. A local CLI cannot assume a fleet has already built its indexes. |
| [Fossil manifests](https://fossil-scm.org/home/doc/trunk/www/fileformat.wiki) refer directly to a full baseline. Its [writer](https://github.com/drhsqlite/fossil-mirror/blob/2ef02a01b398db6c6d1224b18274c32d8d98a131/src/checkin.c#L3184-L3224) can construct both alternatives before choosing. | One logical delta bounds replay depth, not the bytes examined or the cost of writing a new baseline. Monitor distinct paths changed since the baseline. |
| [Dolt](https://github.com/dolthub/dolt/blob/62dab3e5e841d38cf34c79aaa49dfb18d2ec8aee/go/store/prolly/tree/node_splitter.go#L149-L202) uses a key hash with a size-dependent split threshold. The [chunker](https://github.com/dolthub/dolt/blob/62dab3e5e841d38cf34c79aaa49dfb18d2ec8aee/go/store/prolly/tree/chunker.go#L152-L177) can skip unchanged runs after boundaries realign. | Compare with the radix map on wide directories, insertions and range scans. Count bytes rewritten before resynchronization. This is an index decision, not a fourth kind of history. |
| [GitHub](https://github.blog/engineering/architecture-optimization/inside-githubs-new-git-storage-architecture/) and [Pando](https://openai.com/index/scaling-git-at-openai/) isolate ref coordination from immutable storage. Pando also reuses packs across readers. | Measure unrelated proposals separately from contention for one name. Keep validation outside the writer lock where inputs remain pinned. SQLite still serializes writes. These are hosting results, not local speedups. |
| [Jujutsu](https://github.com/jj-vcs/jj/blob/8918d84a7a6bb111eb40daacbfcdea48233f874b/lib/src/repo.rs#L374-L409) reconciles divergent operations. [Pijul](https://pijul.org/manual/theory.html) distinguishes equal lines introduced by different changes. | Preserve both proposals on divergence. A logical change ID helps track rewrites but cannot establish line identity or prove a move. Don't auto-merge a stale publication lease. |
| [EdenFS](https://github.com/facebook/sapling/blob/6c33b1abc60563715db3594238f2c5566a00556c/eden/fs/inodes/TreeInode.cpp#L645-L672) distinguishes materialized directories from backing trees. [Buck2 DICE](https://github.com/facebook/buck2/blob/4ebe5e0283286f4d4b37dbc3a806aa87079b4b63/dice/dice/src/api/key.rs#L84-L104) makes equality a correctness decision for cached computations. | Keep workspace availability separate from source identity. Equal source roots allow reuse of a source diff, not ancestry, provenance or publication decisions. Try path queries before a virtual filesystem. |

### Metadata replay on AVC history

A disposable Python check replayed the 256 first-parent transitions ending at [fdf7738](https://github.com/nijaru/avc/commit/fdf77383697918cb9c6abd6150c3c99969da92ea). The initial tree had 70 files and the last 173. All flat reconstructions matched their Git path, mode and blob maps. These are **uncompressed metadata counts**, not timings or on-disk sizes.

| Representation | Units emitted after the initial tree | Payload bytes | Longest logical delta chain |
| --- | ---: | ---: | ---: |
| Changed paths from first parent | 2,030 path records | 116,685 | 256 |
| Fossil-inspired baseline policy | 9,735 path records | 579,183 | 1 |
| Full path list at each revision | 35,720 path records | 2,154,618 | 0 |
| Current AVC per-directory radix maps | 1,844 distinct new nodes | 918,813 | 0 |

To reproduce: reverse `git rev-list --first-parent -n257 fdf7738`; read `git ls-tree -rz` at each commit. Encode raw blob contents with [the independent codec](../reference/check.py), preserve modes, and build each directory bottom-up with `Store.map`. Sum payload lengths once per previously unseen map ID, seeding the seen set with the first tree. For the flat estimates charge each written path two length bytes, its raw full name and the same AVC entry (one byte for deletion). Use the union of old and new paths to find exact differences. For the baseline case emit the difference from the last full list only when `(changed + 1)² < 3 × current file count − 9`; otherwise replace the baseline (55 times). This adapts Fossil's heuristic, not its encoding.

The comparison excludes blob bodies, commit and baseline pointers, indexes, database overhead, compression and verification. A radix snapshot needs no ancestor replay, but does require tree reads. The flat log's smaller write volume buys no direct path proof or root. Adding a full flat checkpoint every 32 transitions instead took 3,122 records and at most 31 deltas. On a separate 10,000-file synthetic map, 256 one-file edits took **256** records under the baseline policy when repeatedly changing one file, **28,364** when touching a new file each time. Locality matters even at identical edit counts. These checks justify testing deferred indexing, not replacing the codec.

## What Git already does

A disposable check with Git 2.56.1 used two direct children of one commit. The base stored `unit=seconds` and `timeout=1` in separate files. One child changed the unit to milliseconds; the other changed the timeout to 30. Separate temporary indexes and `git commit-tree` produced both proposals. `git merge-tree --write-tree` returned a clean tree containing 30 milliseconds. After moving a separate integration ref to the first child, `git update-ref` correctly refused the second update against the old OID. The checked-out branch, staged tree and a different live edit stayed intact.

Git already supplies isolation, exact composition and conditional ref updates for this case. The example assumes the second author meant 30 seconds; neither Git nor AVC can infer that from the writes. A declaration that the timeout change relied on the old unit would expose the interaction. This is a constructed counterexample, not evidence that declarations are cheap, common or better than a test. Compare against Git plus a small path-intersection script, not just bare Git. If the script suffices, prefer it.

The earlier native-backend choices below describe the system built so far. The [current direction](design.md#1-product-definition-and-target-workflows) reopens the product and backend decisions.

## December 2026 design review

The single native snapshot authority and SQLite remain the baseline. The [design gates](roadmap.md#design-and-release-gates) supersede earlier statements that collaboration and portability decisions are closed. On a disposable bare Git fixture using AVC `316ee78` and Jujutsu 0.47.1, both published a local commit and accepted a stock Git peer advance. Jujutsu could then update in the same folder, preserve an unrelated edit, and publish a child whose sole Git parent was the peer tip. AVC's merge route preserved native history but exported an extra merge commit. A separate bare fixture confirmed that raw linear commit records and their endpoint trees do not prove complete Git connectivity when an intermediate tree is missing.

On the same AVC build a native store retained eighteen versions of a 15 MiB file. Current-source verification passed; portable history export refused at the aggregate closure byte cap. These are bounded failures in existing workflows, not arguments for a different source engine or database. [Storage](storage.md#resource-scope-and-repository-incrementality) and [Git interoperability](git.md#design-gate-continue-shared-history) own the corresponding contracts.

Batched Git source import was checked using the release CLI against a local bare Git peer and a warm archive of AVC `316ee78` (128 files, 2,692,404 bytes). Across eight interleaved one-file peer advances per build, median bound fetch fell from 2.167 s (2.014–2.445 s) to 0.275 s (0.269–0.341 s), with identical upstream observations and same-directory update bytes. A separate traced fetch went from 150 `cat-file` and 150 `hash-object` processes to 2 and 22, respectively. Import uses collision-detecting SHA-1 on every payload and still applies stock Git's additional tree/commit grammar checks. This is local fetch latency on one short history, not an HTTPS, cold-cache or whole-loop claim.

### Correlated conflict experiment

The Python files in `docs/experiments/` compare sparse correlated alternatives with an earlier whole-scope model. They import the **retired** operation and provenance implementation. From the repository root with the historical commit available, run the current tests against those dependencies in isolation:

```sh
(
  set -eu
  d=$(mktemp -d)
  trap 'rm -rf "$d"' EXIT
  git archive --output="$d/deps.tar" af66a63898f383b596e4828199dc625a80e28a72 docs/experiments
  tar -xf "$d/deps.tar" -C "$d"
  PYTHONPATH="$d/docs/experiments" python3 -B -m unittest discover \
    -s docs/experiments -p test_conflict_components.py
)
```

All 27 tests passed at `d387e48` with those dependencies. That demonstrates behavior inside the model, not compatibility with today's Rust engine, portable source identity or performance. Port observable cases, not the retired codec. The [format gate](format.md#i-format-conformance-before-a-stable-release) defines the decision.

### Discovery Loop

On December 3, 2026, Jeff Dean [confirmed a custom VCS](https://x.com/JeffDean/status/2128319771779473409) and [credited Russ Cox](https://x.com/JeffDean/status/2128344664877203867). Those posts do not describe its semantics or availability. No public implementation or technical specification was found in the December 11 review. If one appears, compare independent multi-file proposals, stale publication, recovery and Git round trips. Reconsider building the overlapping parts if an available system handles those tasks as well with less operational cost. The announcement alone establishes neither parity nor a reason to wait.

**Reconciled 2026-11-09.** This is a **decision and falsification record**, not a second source/specification. Authoritative logic: [design](design.md), [canonical format](format.md), [storage](storage.md), [native protocol](sync.md), [Git bridge](git.md), [UX](ux.md), and [roadmap](roadmap.md). The extensive older research corpus, independent prototypes and their full measurements are [preserved in Git history](https://github.com/nijaru/avc/blob/af66a63898f383b596e4828199dc625a80e28a72/docs/research.md); the historical experiment source is [also preserved](https://github.com/nijaru/avc/tree/af66a63898f383b596e4828199dc625a80e28a72/docs/experiments). **Do not reinstate old code/fixtures as normative simply because they existed.**

Sections 1–12 synthesize upstream documentation and earlier bounded experiments, not new AVC performance or durability evidence. Section 13 records the first new implementation checks and their limits; section 14 records the storage backend decision and its equivalent-work control.

## 1. Strongest alternative: don't build a new VCS at all

Git + Jujutsu + GitButler + an agent harness already provides immutable Git source, stable logical change IDs, operation history, change stacks, flexible UI and broad adoption. [Jujutsu architecture](https://docs.jj-vcs.dev/latest/technical/architecture/) deliberately separates repository data, operation storage, working copy and presentation; [GitButler parallel branches](https://docs.gitbutler.com/features/branch-management/virtual-branches) supports several applied branches in one directory. A Git backend would reduce protocol, storage, migration and ecosystem risk enormously.

**Reason to keep the native comparison:** native typed conflicts, conditional sparse edits and offline recovery may solve cases where Git plus a thin tool falls short. Require a concrete workflow advantage before making teams migrate.

## 2. Scion/Mononoke changesets versus persistent Merkle snapshots

[Anthropic Scion (Oct 13, 2026)](https://www.anthropic.com/research/redesigning-source-control) records canonical first-parent changed-file sets and derives manifests, ancestry/path/blame indexes on servers. [Mononoke Bonsai](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/2.1-bonsai-data-model.md) applies a similar separation at large scale. These are powerful for extremely high-rate, always-online commits with infrequently materialized source. **Their vendor-measured speedups mix caching, virtual workspaces, distributed metadata, traffic and compute; they are not controlled proof that canonical changesets beat Merkle roots.**

**Current implementation:** canonical snapshot roots built incrementally via structural sharing. Direct exact source identity and offline readiness matter on ordinary local and ephemeral workloads. The [new comparison](#metadata-replay-on-avc-history) reopens the cost of constructing the root synchronously; no second authority is implemented.

**Falsification:** if a correct incremental Merkle implementation cannot achieve acceptable edit/clone/query performance while a changeset-first model demonstrably can with comparable offline proof/custody, revisit authority before v1 release.

## 3. Pijul/Darcs causal changes versus exact source

[Pijul theory](https://pijul.org/manual/theory.html) and [Darcs patch algebra](https://darcs.net/Theory/MergersDocumentation) offer a credible stronger model for causal patch composition, selective undo and commuting independent changes. It would be tempting to make such changes the universal repository history for simultaneous coding agents.

**Corrected objection:** ordinary filesystem writes do not reveal unique *user intent*, but this does **not** prevent constructing a causal change graph. Pijul explicitly compares its ordinary working copy to its recorded pristine state and records graph changes from the observed diff; vertices retain identities supplied by their introducing change. The real trade-off is maintaining correct dependency/line/path identities and representing binary, rename, delete and mode semantics through repeated composition. AVC chooses exact source-tree roots for general offline custody and direct source querying while allowing validated structured edit descriptions **outside source identity** when tools supply useful intent. Pijul is a serious change-model alternative, not disqualified by external editors. [Pijul getting started](https://pijul.org/manual/getting_started.html), [recording changes](https://pijul.org/manual/workflows/splitting_and_combining_changes.html) and [theory](https://pijul.org/manual/theory).

**Falsification:** a bounded causal prototype wins whole-task repeated agent merge/rebase cases with arbitrary-file/path correctness and substantially simpler retention than AVC's source-root model.

## 4. Conflict algebra: deliberately change the November 3 preference

The older AVC draft stored **nested opaque conflict alternatives** and used an all-optimal-alignment text algorithm to minimize false-clean outcomes. This preserved uncertainty but generated extra conflicts and a depth budget in repeated history changes. The earlier recorded 64-triple historical sample showed **54 clean/10 conflicts** with its refined conservative driver versus **58 clean/6 conflicts** for Git and Jujutsu. Inputs came from only 14 sampled Git merges and are **not a semantic correctness oracle**. [Original cohort and limits](https://github.com/nijaru/avc/blob/af66a63898f383b596e4828199dc625a80e28a72/docs/research.md#21-sparse-ambiguity-without-a-dense-fallback--october-29-2026).

[Jujutsu's technical conflict model](https://docs.jj-vcs.dev/latest/technical/conflicts/) represents tree expressions of the form `A+(C-B)`, flattens nested expressions and cancels equal opposite terms. This prevents an unresolved conflict from growing into nested conflicts during repeated rebases. Its **same-change rule is explicitly lossy** under later rebasing. AVC adopts the valuable algebraic normalization and refuses **additional lossy cancellation of nonidentical unresolved terms**. It nevertheless uses conventional `L=R` clean resolution. This can lose latent *edit intent* across later rebases even though final source bytes remain exact; v1 deliberately discloses emptied changes and retains old immutable revisions for scoped undo, rather than claiming fully invertible history algebra. That trade-off is stated in [format](format.md).

**Selected in [format](format.md):** flat signed *path-value* terms with exact cancellation, typed binary/type/absence alternatives and bounded expression size. Source bytes do not include hidden Git-style marker text. When input representation/merge work cannot finish, pin inputs and return pending, not fabricated conflict. A practical deterministic versioned text merge may cleanly combine disjoint hunks; its correctness and burden require real tests. The new expression encoding is a **design hypothesis awaiting executable verification**, not a proven fully associative universal patch algebra.

**Falsification:** path-local signed terms cannot compose real directory moves, delete-vs-change and nested resolution without erasing alternatives, or hit term limits often under ordinary restacking. Replace the unreleased conflict format coherently, possibly with canonical whole-tree merge expressions, *before* use with important data.

## 5. Directory map: choose now; tune only with evidence

A prior controlled surrogate on one pinned git/git source snapshot tested 4,582 regular/symlink bindings, 64 present/missing paths, and three map layouts:

| Shape | Unique map objects | Map bytes | Median cold present-path bytes | New map bytes after one file edit |
| --- | ---: | ---: | ---: | ---: |
| Flat directory entries | 222 | 260,679 | 94,525 | 98,831 |
| Packed radix, old 4 KiB limit | 479 | 260,437 | 4,168 | 6,795 |
| One-key radix | 7,098 | 484,998 | 1,951 | 1,639 |

These were **Python/surrogate structures using SHA-256 refs**, not native BLAKE3/SQLite/segment timing or realistic cache results. More compact reads sometimes required more object requests. Move validation still traversed many descendants without a trusted bound summary. [Full old study](https://github.com/nijaru/avc/blob/af66a63898f383b596e4828199dc625a80e28a72/docs/research.md#20-public-history-and-map-access-costs--october-29-2026).

**Selected:** per-directory path-compressed nibble radix with **32-entry leaves**, a simple count-normalization rule and persistent path-copy updates. It is not the old 4 KiB leaf format. A deterministic chunked ordered map could improve range scans and packing, but stable chunk boundaries and edit churn introduce their own complexity. A single controlled Rust comparison before stable format release can falsify the 32-entry choice; it is not grounds for another whole-design loop.

## 6. Storage: the strongest objection is crash safety

[SQLite WAL/synchronous documentation](https://www.sqlite.org/pragma.html#pragma_synchronous) supports simple reliable local transactions, especially under FULL durability. A SQLite-only blob store would minimize trusted code and cross-file recovery states. On the other hand, immutable segment storage avoids writing large compressed objects into SQLite WAL pages, supports streaming, compaction, and cheap transfers. [Zstandard specification](https://github.com/facebook/zstd/blob/dev/doc/zstd_compression_format.md) defines portable compressed frames/dictionaries; this does **not** prove per-object compression beats Git's delta-packed blobs.

**Selected (updated 2026-11-09):** one SQLite WAL/FULL store holds every bounded canonical payload as an immutable row, with the selection and receipts in the same transaction. The hybrid (SQLite metadata plus sealed raw payload files, with a small-inline threshold) was implemented first and then **replaced** after the equivalent-work control in [§14](#14-sqlite-only-storage-decision-and-equivalent-work-control-november-6-2026) found it justified none of its extra physical complexity at the supported bounds. Segments, extents and compression are deferred to measured need; canonical ObjectIds never depended on this choice. [Storage contract](storage.md) fixes ordering, crash cases and independent export.

[BLAKE3 specification](https://github.com/BLAKE3-team/BLAKE3-specs) supports fast parallel hashing with domain separation; it does not remove the need for verification, authentication, caching, bounded decompression or careful sync. Modern primitives should improve whole-task costs, not be used as marketing substitutes for measurement.

**Durability scope decision (November 9, 2026).** Mainstream VCS durability contracts are scoped, not hardware certification, and AVC takes them as the reference bar. Git's documented [`core.fsync` default](https://git-scm.com/docs/git-config#Documentation/git-config.txt-corefsync) is `committed,-loose-object` on most platforms and explicitly accepts that this "risks losing recent work in the event of an unclean system shutdown"; Git's [lockfile API](https://git-scm.com/docs/api-lockfile) updates files by `O_CREAT|O_EXCL` lock plus atomic `rename` with documented cleanup semantics. Fossil keeps its repository in SQLite (§10), and Jujutsu's stable ChangeId/operation-log snapshot recovery is summarized in §10/§12. Following that reference, AVC's gates require integration conformance—SQLite FULL transaction/receipt/CAS/handle-retention regressions, export/restore and interop round trips—and **not** exhaustive OS/device power-loss qualification, a complete fault matrix, or GC/workspace/incremental-verification work before authoring, history editing, Git interop or ordinary use. GC is checked only when deletion is implemented, in-place recovery only when overwrite is implemented, and compression/streaming is not required for an ordinary bounded VCS. The selected SQLite WAL/FULL backend relies on that documented upstream contract; AVC tests its integration and certifies no OS or hardware. No power-loss immunity is promised: the experimental 0.0.x label and independent-backups warning remain.

## 7. Native sparse clones versus foreign Git partial data

[Git partial-clone documentation](https://git-scm.com/docs/partial-clone) explicitly distinguishes intentionally promised missing objects from corruption and warns about inefficient per-object demand fetch. Native AVC sparse clients may know the **authenticated full BLAKE3 Merkle root** and construct a conditional update with exact path proofs/sibling commitments while only selected blobs are local. The full holder validates/publishes the complete closure.

An initially filtered **Git** clone, however, knows SHA object IDs for unfetched blobs but cannot derive the BLAKE3 hashes of unknown content. Consequently the prior idea of transparent "native sparse import from arbitrary Git" was incorrect without an additional foreign representation. [Git adapter](git.md) explicitly offers (a) complete selected-tip import with foreign ancestry frontier, or (b) a separate **foreign partial view** capable of Git-relative reads/patches/pushes without pretending to have a native source root. Native conversion requires hydrating current source bytes.

A future mixed-ID canonical source model might eliminate that conversion barrier, but sacrifices the simple invariant that identical canonical file bytes have one native identity regardless of origin. It is rejected until compelling evidence outweighs permanent identity/backup complexity.

## 8. Canto, agents and product boundary

GitButler-style composed local change stacks are an ergonomic **derived view**, not another canonical state store. [Sapling absorb](https://sapling-scm.com/docs/commands/absorb/) is a compelling workflow for reattributing unambiguous later edits, but its guesses must not become source truth. Separate writable agents remain safer under unknown collisions; shared directories may be useful for cooperating agents with known file/runtime interference. AVC's exact source APIs should make either possible.

AVC is **not** Canto's agent orchestrator, a task tracker, a CRDT editor, CI/build execution, code review hosting, or a VM snapshot manager. Keeping that boundary avoids inventing retention/disclosure invariants for data the VCS should not own.

## 9. Why obsolete code and studies were retired

The former `src/objects.rs`, `src/merkle.rs`, `src/verify.rs` and `src/lib.rs` implemented the **superseded** state-wrapped 4 KiB map format with whole-directory construction and full-map verification. The ~50 Python/Node/Rust study fixtures, old golden vectors and CI asserted obsolete source identities, conflict algorithms, or models not usable as production guarantees. Running them after this redesign would encourage future agents to conform to the wrong format. They were removed from the **active tree**, but their exact source/results remain available in the pinned Git commit linked at the top. They may be deliberately consulted to recreate **new independent conformance checks**, but should not be copied wholesale.

The code reset is intentional, authorized and not a claim that no earlier research was useful. The November 5 implementation starts from **current contracts**, with fresh independent vectors and real failure-path checks; it does not revive the retired codec.

## Git backend decision: preserve adoption without two source authorities

**November 4, 2026 choice:** permanent Git import/export plus eventual Git smart-protocol serving from native hosting, **not** a separately maintained Git-backed AVC engine. The strongest alternative is Jujutsu's existing Git backend: immediate mature Git transport/storage and unmodified ecosystem workflows, at the cost of foreign metadata/identity constraints. Mononoke demonstrates a canonical non-Git backend with derived Git-facing representations, but it is a high-complexity system, **not** a ready-to-copy template for a small local-first VCS.

The crucial operational failure would be two independently writable repositories claiming the same branch. The chosen policy makes the Git-visible ref **one guarded native ref** whose exact current tip is exportable. The frontend derives Git object OIDs/packfiles and conditionally translates Git pushes, but never mutates a shadow Git history as an alternate authority. Native-only refs may contain unexportable source and must remain distinct. **This is a costly compatibility service**, so implement it only after native hosting and ordinary Git remote bridge demonstrate adoption needs. The user can still collaborate through external GitHub/GitLab without this service.

**Falsification:** if Git hosting parity and mixed-client consistency require a materially more complex mapping/retention layer than users value, retain Git remote import/export indefinitely and **defer** the Git-hosting frontend. Do not sacrifice source identity or create a second backend merely to satisfy a speculative hosting milestone.

## 10. November 4 competitor steelman after the one-native-backend decision

**Scope:** contemporary official documentation and vendor announcements, reviewed November 4, 2026. This is an **independent competitive assessment, not an AVC benchmark or a release guarantee**. It updates the earlier conclusion that Git interoperability can be long-lived through one native authority plus conversion layers. The normative interface contract remains [git.md](git.md), not this discussion.

### What users can already accomplish without AVC

| Alternative | Strongest product/technical case | Unproven opportunity for AVC |
| --- | --- | --- |
| **Git + Jujutsu** | Jujutsu's production-oriented Git backend delivers stable logical changes, first-class conflicts, operation-log recovery, automatic working-copy snapshots and interop with existing Git remotes. Developers can keep all Git tools and hosted workflows today. | A truly integrated **checkout-free conditional source API and native partial-source custody** with lower overhead, fewer foreign-layer compromises, and predictable agent integration. Must benchmark complete tasks against modern `jj`, not old Git alone. |
| **Sapling + Mononoke + EdenFS** | Source control for very large monorepos, tiny working sets, source indexing, and a single canonical Bonsai authority with derived Git/Sapling/Mercurial formats. Direct empirical precedent for **one engine, multiple VCS protocols**. | Local-first portable deployment without the server/virtual-filesystem infrastructure and a source model optimized for direct immutable tree queries. No proof that AVC's snapshot authority outperforms Mononoke's changesets in high-throughput hosting. |
| **Pijul / Darcs** | Causal change dependencies and commuting independent changes offer partial clones and repeated independent integration without rebasing away identities; first-class conflicts are part of the history model. | Complexity of preserving file/line identity across binaries, modes, renames and repeated conflict composition, plus unfamiliar Git adoption; Pijul **does** record edits from ordinary working copies. **Major technical threat:** if Pijul's model yields materially fewer incorrect combinations or repeated merge conflicts in agent workloads, AVC's snapshot-plus-diff representation is the wrong trade-off for those cases. |
| **GitButler + Graphite** | Applied parallel changes in one workspace, hunk ownership, stacked PRs and existing GitHub workflow; no custom native repository migration required. | Exact immutable composed source values, safe independent agent conditional work, and reliable protected unfinished state. Merely duplicating stack UX is not enough. |
| **DeltaDB** | Causal character-level deltas, continuous agent-session history, replication and worktree materialization between Git commits; Git remains the shared authored state. | Lower-cost arbitrary-file source custody and capability without mandatory Git or continuous conversation capture. A source-only VCS loses Delta's fine-grained intention/provenance UX; integrations must remain possible. |
| **Entire** | Git-compatible distributed mirrors aimed explicitly at agent-scale read/push traffic; integrated agent checkpoints, explainable blame and review. Direct competition for "agent Git backend" and remote context services. | Native transactional source work without Git object/partial-clone constraints. **Do not compete on raw Git hosting throughput alone.** Their published performance claims are vendor-specific load tests, not AVC baseline targets. |
| **OpenAI Pando and GitHub's new infrastructure** | Mature Git and ecosystem compatibility alongside independent per-ref write coordination, immutable reusable pack transfers, compaction, regional caches and elastic Git serving. | New **source semantics**, no-checkout queries and safer multi-agent edit/integration, rather than another faster Git transport layer. Protocol compatibility alone is not differentiation. |
| **Fossil** | Reliable portable SQLite repository and independently verified atomic source transactions, without dual physical-store complexity. | AVC must justify its SQLite + sealed-segment durability/GC/backup burden against a simpler single-database baseline (resolved November 6: the single-store control won the equivalent-work comparison, §14). Native physical speed alone is not a safety argument. |

**Current primary references:**
[Jujutsu architecture](https://www.jj-vcs.dev/latest/technical/architecture/),
[Jujutsu Git backend details](https://www.jj-vcs.dev/latest/technical/architecture/#gitbackend),
[Mononoke derived data](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/2.3-derived-data.md),
[Mononoke VCS interoperability](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/README.md),
[Pijul change theory and partial clones](https://pijul.org/manual/why_pijul.html),
[GitButler parallel branches](https://docs.gitbutler.com/parallel-branches),
[Graphite stacked PR workflow](https://www.graphite.com/docs/cli-quick-start),
[DeltaDB](https://delta.dev/deltadb),
[Entire distributed Git launch (July 8, 2026)](https://entire.com/news/entire-launches-distributed-git-network-for-the-agent-era),
[Pando (November 2, 2026)](https://openai.com/index/scaling-git-at-openai/),
[GitHub agent-scale architecture (October 2026)](https://github.blog/engineering/building-git-infrastructure-for-agent-scale-development/),
[Fossil SQLite guarantees](https://fossil-scm.org/home/doc/trunk/www/index.wiki).

### Why the new Git frontend is not an immediate feature

Mononoke confirms that a canonical non-Git source model can serve Git through derived objects and mappings. **It does not make this inexpensive.** Git protocol push/fetch semantics, foreign IDs, ancestry mapping, ref leases, signature/tag fidelity, shallow promises, object reachability and long-lived cache retention are substantial additional maintained surface area.

**Decision maintained:** one native authority, enduring Git remote import/export, later optional Git smart frontend. A Git-visible ref is guarded by exportability and a single native ref generation. If allowing native conflicts or empty directories makes common shared branches impossible to update, users must have a clear native-only path and a *deliberate* representable integration candidate; this policy requires UX trials before a Git frontend launches. The strongest alternative remains simply continuing to rely on GitHub/GitLab for collaboration without building an AVC Git server.

A second Git-backed AVC engine would remove some migration friction but create two implementation truth paths and feature differences. That is not justified unless substantial actual adoption demonstrates native conversion is the overwhelming bottleneck and no single-authority bridge can solve it at acceptable cost.

### The four biggest AVC disadvantages

1. **Ecosystem and trust:** Git has decades of interoperability, integrations and production failure testing. The AVC format and conflict algebra are young and may contain subtle data-loss cases; the implemented transaction/receipt paths now have scoped fault coverage ([§13](#13-first-native-qualification-and-demonstrated-corrections-november-5-2026), [§14](#14-sqlite-only-storage-decision-and-equivalent-work-control-november-6-2026)) at the mainstream VCS durability scope recorded in [§6](#6-storage-the-strongest-objection-is-crash-safety), with no presumed correctness advantage over mature systems.
2. **Migration cliff:** a normal Git import needs the complete selected current source to compute native hashes; a filtered Git foreign view retains Git identities but cannot use AVC's full native authored feature set. This can neutralize AVC's biggest value proposition exactly for the largest monorepos.
3. **Causal composition:** Pijul/DeltaDB retain edit intent unavailable from plain snapshots; AVC's signed conflict expressions preserve source alternatives but cannot guarantee future rebases recover latent intent discarded by a clean merge. This matters when many agents repeatedly restack.
4. **Scope/maintenance:** source engine, portable safe filesystem operations, storage, Git conversion, native partial protocol, sophisticated UX and optional Git hosting is a formidable maintenance surface. Pando/Entire/GitHub already invest heavily in scalable Git hosting; AVC should not try to equal all of them before demonstrating one compelling user workflow.

### Falsifiable product wager and benchmark gate

**Proposed first compelling use case:** independently working human/agents on a **very large source tree** can inspect exact source and produce multiple safe candidate changes, review a composed result, recover interrupted work and integrate through Git **with less setup/copying, fewer surprise conflicts and less risk of losing edits** than Git plus Jujutsu/GitButler/agent tooling. This is a *hypothesis*, not a fact.

A credible head-to-head trial needs:
- A small ordinary Git project (adoption/push/PR), a deep-history monorepo with very large current source, generated outputs and two isolated/cooperating agents, and a binary/path conflict-heavy project.
- Identical agent actions and comparable isolation/network/CPU/disk resources for `git+jj`, `GitButler`, and AVC; include Git foreign partial mode as its own outcome, not mislabel it fully native.
- Measure **time to first useful edit**, total wall-clock task completion and p95, downloaded bytes, RAM/SSD churn, recoverable source after failures, manual merge corrections, Git parity and complexity to deploy/maintain.
- Explicit fault cases: aborted source capture, competing edits to same file, clean but semantically incorrect merge, simultaneous native/Git publication, missing promisor data, failed backup and recover after crash.
- Evaluate whether AVC wins *more than one complete high-value workflow* rather than only format microbenchmarks. **If Git + jj + current agent tools are comparable while AVC remains harder to adopt or recover, the independent native system is not yet earning its cost.**

This criterion should drive local implementation qualification and prioritization. Avoid optimizing enormous Git hosting throughput before the **local agent-source transaction and Git round-trip** work provides visible differentiation.

### Earlier Stage 1A proposal (superseded by §12 evidence-first disposition)

**Decision after the competitive steelman, November 4, 2026:** Change *priority and validation*, not the one-native-backend decision.

- **Test the intended product advantage before building hosting.** The previous plan implemented full durable storage and Git onboarding before checkout-free source transactions, and postponed derived multi-change composition until Stage 6. That risks finishing an expensive new VCS before testing its purported advantage. [Stage 1A](roadmap.md#stage-1a-research-resolved) now adds a bounded, disposable, pure-engine two-agent conditional-edit/composition test immediately after persistent source editing. The full UI and hosted protocol remain later.
- **Make causal-change failure a pre-freeze counterexample.** Snapshot-root plus signed conflicts is not necessarily as useful as Pijul's commuting changes in repeated independent agent restacks, especially when a clean merge drops latent edit intent. Test overlapping changes, move/delete/rename, conflict resolution followed by rebase and change-order independence **before** treating v1 conflict bytes as committed. No automatic switch to Pijul or dual canonical patch store.
- **Move the large-Git conversion cliff into first-stage validation.** The native BLAKE3 model requires full current-source bytes for foreign Git conversion. The foreign partial mode avoids this, but leaves native history and checkout-free AVC semantics unavailable. Use real large filtered Git tasks to quantify whether that limitation blocks adoption. If it does, reconsider foreign overlay/adaptor ergonomics with one canonical authority, not silently insert SHA references into native source identities.

These are actionable tests with **stop/reconsideration conditions**, not claims of observed wins. The selected source/ID architecture, permanent Git import/export, and optional future Git-protocol frontend remain unchanged unless measured results falsify them.

## 11. How to overturn a decision

An overturn requires one specific violated invariant, an essential workflow that cannot be supported, or a controlled material end-to-end advantage. State the exact input/conditions, competing contract, data-loss/security implications and migration impact; then update **one authoritative owner** and its dependent implementation. Avoid indefinite algorithm menus, unversioned format changes after release, and marketing claims of globally optimal performance. The [roadmap](roadmap.md) now begins implementation, not further architecture exploration.

## 12. Evidence-first resolution

**Finding:** existing implementation contracts and published evaluations resolve much of the former Stage 1A feasibility/comparison work **without an AVC benchmark or a Pijul reimplementation**. Research first, then write focused tests only for semantics specific to AVC's unreleased codec, conflict algebra, durability or foreign conversion. This section supersedes the earlier suggestion to demonstrate **novelty** of checkout-free operations or benchmark entire competitor systems before writing a usable AVC.

### Checkout-free source operations: solved elsewhere

- [Git `merge-tree --write-tree`](https://git-scm.com/docs/git-merge-tree) merges, handles rename/file-directory conflicts and recursive bases **without reading/writing the worktree or index**.
- [GitHub's Git Trees API](https://docs.github.com/en/rest/git/trees) creates updated immutable trees on an existing `base_tree`, followed by an independent commit and ref update. This can be used without a local checkout.
- [Mononoke's derived data](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/2.3-derived-data.md) offers read APIs, cached representations and VCS translations from one source of truth.

**Disposition:** stop claiming checkout-free edits or immutable candidate trees are unique. AVC's proposed combination of **authenticated sparse Merkle proofs, typed expected-value updates, isolated candidate composition, source custody and guarded publication** is a concrete integration contract, not a previously unsolved concept. No broad feasibility benchmark is needed. Once the pure engine exists, test only exact stale-path witnesses, disjoint/overlapping candidate composition, type/delete/rename cases and incomplete proofs.

### Causal changes: proven alternative, but not a decisive general replacement

- [Pijul's theory](https://pijul.org/manual/theory) preserves per-change line identities and graph edges; independently commuting changes can be applied in different orders. [Pijul records from normal working directories](https://pijul.org/manual/getting_started.html). The old claim that arbitrary editors prevent constructing graph changes was incorrect.
- [Pijul conflicts](https://pijul.org/manual/conflicts.html) model unresolved contradictory order/deletion/rename relationships; commutation of compatible changes is **not semantic correctness of the resulting program**.
- [Jujutsu technical conflicts](https://docs.jj-vcs.dev/latest/technical/conflicts/) document normalized tree expressions and exactly why default **same-change** resolution loses latent edit intent under a later rebase; [Jujutsu configuration](https://github.com/jj-vcs/jj/blob/main/docs/config.md) offers `same-change = "keep"` as a conservative alternative.
- [Eg-walker (EuroSys 2025)](https://martin.kleppmann.com/2025/04/02/eg-walker-collaborative-text.html) has an artifact and comparative benchmarks proving efficient causal collaboration for **text**, not arbitrary whole-source directory/binary/history semantics.

**Disposition:** keep snapshot roots as the source authority for now. Preserve exact *known* structured operation/dependency witnesses when provided, without promising graph-style commutation from every filesystem diff. Do **not** build a Pijul-like alternative store to decide this. Before freezing the signed-conflict format, execute a **small counterexample corpus**: identical-change rebase forward/back, different-order independent hunks, edit/delete and move/edit, conflict resolution followed by rebase, and nested directory conflict. The success condition is honest source/intent retention and explicit ambiguity, **not** matching Pijul's patch identities. A failure may revise AVC's unreleased conflict semantics.

### Merge behavior: peer-reviewed benchmarks already exist

- [Evaluation of Version Control Merge Tools, ASE 2024](https://arxiv.org/abs/2410.09934) tested **16 merge algorithms** and penalized **incorrect clean merges**, not just the number of conflicts. The [replication framework](https://github.com/benedikt-schesch/AST-Merging-Evaluation) contains **6,045 real-world merges** and has been extended for additional algorithms. It is substantially better coverage than AVC's old biased 64-triple sample; its Java/project/test assumptions still constrain generalization.
- [AI Agent Pull Requests on GitHub (July 2026)](https://arxiv.org/abs/2607.04697) mined **33,596 PRs from 2,807 repositories** and replayed **747 coactive pairs**. Reported textual conflicts were **41.7% across-agent versus 19.8% within-agent** in that replay cohort; cross-agent pairs were relatively rare and cannot yield an unconditional population rate. Almost **42% of observed conflicts were structural** (modify/delete or add/add). These are Git/textual conflict signals, not counts of semantic bugs.
- [Git's modern `merge-tree`](https://git-scm.com/docs/git-merge-tree) is already a strong real-world baseline including recursive merge bases. A simple documented `AmbiguousMergeBase` refusal may still be a valid conservative AVC v1 choice, but it is an explicit **product/UX disadvantage**, not an advance over Git.

**Disposition:** use existing public datasets and methods for the **text/structure merge-driver qualification after implementation**, not a bespoke benchmark or new competing history engine. Compare correct clean merges (using available tests/oracles), incorrectly clean output, manual conflicts and resources. Retain small custom test cases only where the published corpora do not exercise typed binary/directory/conditional operations.

### Git partial clones: initial default policy need not be rediscovered

- [Git's partial-clone design](https://git-scm.com/docs/partial-clone) distinguishes missing promised blobs/trees from missing revisions (shallow history). [GitHub's data-driven study](https://github.blog/open-source/git/git-clone-a-data-driven-study-on-cloning-behaviors/) compared full, shallow, blobless and treeless clones across several repositories. Its synthetic test concluded shallow **initial** clone suits disposable CI, repeated **shallow fetches** are expensive, and blobless + sparse checkout is useful for long-lived scoped work. It is workload-specific, not a native AVC performance proof.
- Native BLAKE3 object IDs cannot be deduced from missing foreign Git SHA objects: conversion must read bytes **somewhere**. It need **not** happen on every client. An **optional shared Git→AVC conversion/cache service** could ingest and verify the full selected Git tip once, compute an authenticated native root, then serve selective native source to multiple thin AVC clients. Mononoke's [derived representations and mappings](https://github.com/facebook/sapling/blob/main/eden/mononoke/docs/2.3-derived-data.md) are architectural evidence for amortizing translation, **not** evidence that AVC's exact gateway is implemented or cryptographically proves Git/native equivalence to a client without reading all bytes.

**Disposition:** existing Git docs settle clone-mode trade-offs sufficiently to choose ordinary policies. No need to benchmark depth-one versus blobless in the absence of an AVC implementation. AVC-specific follow-up is to verify exact Git foreign/import mapping, measure one representative **full tip conversion** versus foreign partial mode, and determine whether a **cached remote conversion service** is worth the hosted complexity when demand exists. Native clients must never mislabel unverified foreign content as locally complete.

### What genuinely still needs AVC tests

**Essential:** exact v1 object/typed conflict conformance and property counterexamples; incremental radix edit/verification cost; crash-safe SQLite-store admission/GC and backup; foreign Git round-trip correctness; native Merkle proof authorization/closure handling; one realistic end-to-end parallel-source task compared with mature Git+jj once the AVC task actually works.

**Not essential as new tests:** proving that checkout-free source edits exist; replaying hundreds of thousands of existing merges in a new custom harness; implementing Pijul's entire causal algebra only to compare; repeating GitHub's generic shallow/partial clone study; measuring a nonfunctional AVC against feature-complete competitors.

**Remaining uncertainty:** no controlled published study was found that compares **AVC's exact chosen signed-conflict + snapshot-root representation** against Pijul under equal workload, implementation quality and durability. We should not invent such a result. Its *specific* correctness needs independent implementation tests, while broad architectural priority can be decided from existing research.

## 13. First native qualification and demonstrated corrections (November 5, 2026)

**Implemented, not frozen:** the new Rust codec and separately authored Python encoder/decoder agree on **35 canonical objects / 23 entry points** and reject **50 malformed corpora**. Neither imports the old v0 implementation or vectors. Rust-generated 400-binding maps also pass the Python full contextual decoder and match its independent full-map builder. A separate Rust rebuild oracle checks 2,500 deterministic incremental edit steps, split/collapse, prefix terminals, long names, relocation bounds and exact old-value witnesses. These are bounded executable checks, not a universal format proof.

An adversarial review exposed a **real false-clean cancellation** in the draft: given unresolved base `C = X + Y − Absent`, independently resolving to X and Y computes `X + Y − C = Absent`. A directory version resurrects the removed base directory even though neither side selected it. The new regression failed before correction. The chosen correction is a typed **UnresolvedBase refusal after outer equality/base rules**, not an invented resolved baseline or another nested conflict grammar. The trade-off is explicit manual handling of divergent resolutions. This differs from the already documented identical-clean-change intent loss, which remains a disclosed snapshot limitation.

Two related corrections now have executable tests and one normative owner in [format.md](format.md): root conflicts forbid Absent on **both signs** (empty source is a map), and conflicting file content retains the independently resolved executable bit on every derived signed File term. The latter regression also failed before correction. Only previously admitted invalid root-conflict examples were removed/repinned; no released bytes or compatibility commitments exist. Region-0/path versus region-1/root placement is checked through owning references, not just standalone object hashes.

Recorded relocation composition uses actual validated operation witnesses, not inferred move authority from equal hashes. Interacting move/edit, divergent-move or move/delete candidates conservatively retain **whole-source signed alternatives**; ordinary disjoint edits still compose. The initial implementation deliberately does not guess a remap or split correlated resolution across independent paths. Snapshot-only merge remains path-based and cannot claim unavailable move intent. This can impose whole-root resolution/review cost; a narrower remapper is future work, not proof that arbitrary delete/add pairs were renames.

The text driver now pins patience/Myers tie-breaking, retained CR/LF/CRLF tokenization and insertion-boundary rules. Small exhaustive checks independently compare Myers shortest paths, reconstruct input pairs and check side symmetry including budget refusal. Work exhaustion returns Pending rather than selecting a different alignment or manufacturing a semantic conflict. Passing these cases does not replace the established merge evaluation corpus or establish program correctness.

A local Git fixture exercises a **real blobless/no-checkout clone**, changes a Git tree while reusing an unfetched foreign Blob OID, and confirms that no native source root or working files were fabricated. This is the narrow Stage 1A boundary check, not a Git adapter, large-Git conversion measurement or new clone-policy benchmark. Existing Git/Pijul/Jujutsu research still supplies the broader prior-art evidence.

### Pure-engine cost probe, not a VCS speed claim

`cargo run --release --locked --example source_cost -- 10000 [shared]` constructs one 10,000-binding directory, changes one file, checks the exact one-path diff, then independently re-verifies the result. On an Apple M3 Max, arm64 macOS 26.7.2, Rust 1.99.1, using the source engine at commit `44f1b2f`, two preliminary warm-process invocations per shape measured:

| Names | Build | One edit | Merkle diff | Full verify | New objects / canonical payload bytes |
| --- | --- | --- | --- | --- | --- |
| short common prefix | 65.5–71.5 ms | 11.8–13.6 µs | 18.9–20.3 µs | 0.94–1.01 ms | 5 / 1,417 |
| 220-byte common prefix | 72.2–92.3 ms | 13.0–13.5 µs | 142–146 µs | 2.98–3.21 ms | 5 / 1,637 |

These timings exclude disk/SQLite, cloning, cold object acquisition, filesystem capture and durability. All old in-memory construction objects remain retained during the probe; it is not an allocation/RSS or sustained-churn benchmark. The five new objects include the replacement Blob. The initial long-prefix diff expands compressed prefixes nibble by nibble; these measurements expose that cost, not justification for changing the canonical leaf threshold. Node/byte counts establish structural sharing for this workload, **not** superiority over Git, Jujutsu, Pijul or a different map layout.

### Stack, storage and real-entry-point checks

Valid deep radix/source inputs overflowed the initial recursive engine on a 2 MiB debug thread stack. Source update/build, collection, metrics, verification and diff now use explicit heap stacks; bounded deep-radix and exact-path-limit fixtures pass in debug and release without shrinking the format's accepted paths. These are regression bounds, not an unlimited resource claim.

The experimental SQLite/raw-object repository adds actual two-connection CAS/dedup, immutable lost-response receipts, exact-closure export/import, corruption/missing-object refusal and process termination before/after SQLite commit. Two storage review findings were reproduced before correction: a failed final repository-directory sync could be bypassed by reopening, and an identical commit between separate receipt/selection reads could make CLI request preparation falsely stale. Every recognized open now completes the installation barrier; preparation uses one SQLite read snapshot. A permission-failure regression and a controlled real-WAL interleaving pin these cases.

The real CLI test writes source larger than the inline threshold, exports it, checks the binary stream with the independently authored Python bundle parser, imports into another store and materializes a fresh directory. Additional tests preserve executable files, literal symlinks and empty directories, refuse existing destinations and symlink parents, and exercise anchored handles during name replacement. The first source slice passed 92 Rust tests in debug and release on arm64 macOS 26.7.2; its independent Python suite passed 49 tests. Linux/macOS CI is configured separately; local results do not stand in for an unrun platform.

Further Stage 2 review found a distinct failure: if both COMMIT and destructor ROLLBACK fail before execution, the same handle can read its private uncommitted receipt and falsely return success on retry. A denied-COMMIT/ROLLBACK regression reproduced that result while an independent connection still selected the old root. All public operations now reject a non-autocommit handle with `RecoveryRequired`; dropping/reopening is required. Actual SQLite page-quota exhaustion, denied mutation boundaries and post-commit WAL-hook errors also preserve departed source and reconcile exact retries.

Recovered WAL visibility is not durability. SQLite writes complete commit frames before final sync; recovery can read them without syncing. A shared checked FULL-checkpoint fence now gates reopen and receipt acknowledgement; a pinned older reader reproduces incomplete backfill and requires `DurabilityPending`, not a receipt. A separate exec'd POSIX lock probe also proved the old raw main-database open/close released SQLite's locks; SQLite now exclusively owns those descriptors. These conclusions were checked against bundled SQLite 3.53.2 and its [checkpoint contract](https://sqlite.org/c3ref/wal_checkpoint_v2.html), [transaction error semantics](https://sqlite.org/lang_transaction.html#response_to_errors_within_a_transaction) and [POSIX-close warning](https://sqlite.org/howtocorrupt.html#posix_advisory_locks_canceled_by_a_separate_thread_doing_close_). The availability trade-off is explicit: a recognized opener or receipt query may wait/refuse behind a reader, even though ordinary metadata inspection does not alter source selection.

These tests do **not** qualify disk-full at every write/sync, GC/compaction/reader retirement, supported-filesystem power loss or normal workspace recovery—and none of those is promised. The [storage owner](storage.md) distinguishes the bounded implemented subset from future feature lifecycles. (The storage checks in this section exercised physical schema 1, the hybrid store since replaced; see §14.)

## 14. SQLite-only storage decision and equivalent-work control (November 6, 2026)

**Decision: physical schema 2 stores every bounded canonical payload in one SQLite WAL/FULL store; the schema-1 hybrid is replaced, not kept as a second backend.** This is the experiment record; [storage](storage.md) owns the resulting contract. Canonical v1 IDs and the `AVCEXP01` stream are unchanged by the physical choice.

**Question and variants.** At the bounded model (16 MiB payload / 256 MiB closure / 100k objects), does the hybrid justify its physical complexity? Both variants are the same hardened base — `588614a` including the `6ba661a` guard/fence repair and the fixture pin `fc3245a`, plus the equivalent-work probe `773885e`. The control used a **disposable source variant**, not committed as production code and not the permanent cleanup: inline threshold raised to the 16 MiB payload maximum, objects schema accepting only `BLOB NOT NULL` rows, `SCHEMA_VERSION = 2`. Same `Repository` API, same limits, same durability settings (WAL + `synchronous=FULL` + macOS `fullfsync`/`checkpoint_fullfsync` verified on open; checked `FULL` checkpoint fence on open and receipt acknowledgement). Common debug/release builds, cross-language Python vectors and the quota/rollback-failure/checkpoint-fence/POSIX-lock fault tests pass on both variants. Two raw-file tests (sealed framing and no-clobber installation) and the missing-external-file damage case were inapplicable to the disposable control. The permanent implementation removes obsolete machinery/tests and retains corruption, missing-row and readmission-refusal coverage without ignored assertions.

**Method.** Seven interleaved repetitions per variant and workload with alternating order — 28 runs, one process per run on fresh stores. Workload bytes are deterministic xorshift content, identical in every run and both variants (asserted per workload by content fingerprint). Conditions: 2026-11-06 UTC, Apple M3 Max 128 GiB, arm64 macOS 26.7.2, APFS 82% full (346 GiB free), Rust 1.99.1, SQLite 3.53.2. Workloads: **small-churn** — 200 files (64 B–4 KiB), 30 acknowledged commits each replacing 20 files; **binary-churn** — 8 files × 4 MiB, 10 acknowledged commits each replacing 2 files (28 blobs constructed; 26 admitted, the two files first replaced before any commit).

**Medians across repetitions** (ms). `commit` is the acknowledged `commit_source` round trip; `read` is full verified load plus an exact byte check after every commit; `export` is the complete object-only stream; `import` is **fresh-store object-stream admission only** — verified reload was sampled separately (28.2/3.5 and 100.5/67.8 ms for hybrid/control), and **no filesystem materialization was measured**; `reopen` is open plus the recovery fence on a closed store. Reported bytes sum closed-store file lengths, not allocated filesystem blocks, and include earlier roots retained by receipts. Export/import transfers only the final source closure, not that retained history.

| workload | variant | commit p50 | commit p95 | commit total | read p50 | export | import | reopen | closed file bytes | files |
| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| small-churn | hybrid | 122.7 | 146.8 | 4675 | 23.2 | 15.6 | 1103.4 | 6.9 | 1.4 MB | 313 |
| small-churn | SQLite-only | 8.0 | 8.9 | 249 | 3.1 | 4.0 | 18.2 | 6.4 | 1.6 MB | 1 |
| binary-churn | hybrid | 107.7 | 186.0 | 1162 | 100.9 | 130.8 | 265.3 | 5.0 | 109.1 MB | 27 |
| binary-churn | SQLite-only | 76.8 | 131.1 | 832 | 73.5 | 102.0 | 212.1 | 5.4 | 109.2 MB | 1 |

**Findings.** SQLite-only reduced median commit, read, export and import times in both workloads. The hybrid separately installs each large payload with checked file/directory syncs and verification; the control admits payload rows in its SQLite transaction. File counts fall from 313 → 1 and 27 → 1. Closed-store file bytes are **not** better: the SQLite-only small-churn store is ~200 KB *larger* (1.6 vs 1.4 MB, SQLite page overhead) and binary is 109.2 vs 109.1 MB. Reopen is not uniformly faster either (5.4 vs 5.0 ms for binary churn). The safety surface shrinks: no raw file framing/headers, no atomic no-clobber hard-link installer, no staged/sealed directory-sync ordering, and durable-data-before-durable-reference is one SQLite transaction. A single store file simplifies inspection but is **not** by itself a backup: an active WAL may own commits not present in the main file.

**Limits on claims.** These are historical control measurements, **not** measurements of the final reimplemented schema-2 backend; the permanent cleanup removes the threshold machinery entirely and differs from the disposable control patch. One macOS/APFS machine where `F_FULLFSYNC` penalizes per-file syncs hardest (the gap on Linux is unmeasured); single process, no concurrent load. Nothing here speaks to Linux performance, RSS, power loss, GC, streaming beyond the bounds, or competitor systems. It is an equivalent-work control comparison, not a competitor benchmark.

**Reproduction.** The [28 per-run JSON records](evidence/storage-control-2026-11-06.jsonl) preserve fingerprints, individual samples and summaries; the [historical control patch](evidence/storage-control-2026-11-06.patch) preserves all source/test adjustments. Apply it only to `773885e` with `git apply --unidiff-zero`; reverse application was checked against the measured control tree. Use the historical probe at that commit for both variants, not today's implementation. Its control changes two constants and the schema predicate as below. For common safety checks only, the disposable control excluded the two raw-file tests and the missing-external-file damage case, adjusted placement assertions, and expected SQL rollback rather than orphan raw files. These are historical comparison adjustments, not ignored production tests:

```diff
-pub const INLINE_BYTES: usize = 1024;
+pub const INLINE_BYTES: usize = MAX_OBJECT_BYTES;   // every payload inline
-const SCHEMA_VERSION: i64 = 1;
+const SCHEMA_VERSION: i64 = 2;                      // stores not interchangeable
-    CHECK((length <= 1024 AND payload IS NOT NULL AND length(payload) = length) OR (length > 1024 AND payload IS NULL))
+    CHECK(payload IS NOT NULL AND length(payload) = length)
```

Build the release probe with `cargo build --release --locked --example storage_cost` for each variant, then run `AVC_STORAGE_COST_REV=773885e ./target/release/examples/storage_cost small-churn 1 hybrid` (use the corresponding control revision label and `binary-churn` workload). Repeat seven times per variant/workload, alternating variant order, and aggregate medians of each run's JSON summaries. Run the common safety checks in debug and release separately; historical raw-layout assertions do not apply to the control.

The permanent schema-2 implementation additionally bounds SQLite row materialization and checks direct retained dependency rows. A failed-before-fix regression demonstrated that re-admission could otherwise silently repair a deleted object row; it now refuses without changing selection or issuing a receipt. A real CLI check also opened a schema-1 store with the historical implementation, verified schema-2 refusal left its files unchanged, and explicitly transferred its source through a byte-identical export/import/materialization round trip. These implementation checks are separate from the historical timings.
