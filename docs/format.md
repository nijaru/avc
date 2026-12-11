# AVC v1 canonical source format and merge semantics

**Status:** unreleased implementation contract, updated 2026-11-09. The Rust source engine and independent Python codec now exercise this grammar; no interop deployment or format freeze exists. The v1 **logical rules and initial byte grammar** below are the implementation target. If executable conformance finds a flaw before any public repositories are written, revise this single document and regenerate vectors coherently; after release, version and migrate rather than silently rewriting identities. See [design](design.md) for authority boundaries, [storage](storage.md) for durable implementation and [sync](sync.md) for partial clients.

## A. Rules common to every object

- All canonical fields are byte sequences; no Rust struct layouts, JSON, machine endianness, filesystem inode metadata, storage compression, or local path encoding participates in object identity.
- Typed ID: `ObjectId = (kind: u8, hash: [u8;32])`. `hash = BLAKE3("AVC-OBJECT\0v1\0" || kind || u64le(payload_byte_length) || canonical_payload)`. The prefix is the literal ASCII bytes and two NUL bytes indicated. This plain BLAKE3 domain separation is chosen over keyed hashing because the domain includes an unambiguous object kind and version. The digest is **not** an authentication or availability guarantee.
- Wire reference: exactly 33 bytes (`kind || digest`). CLI external spelling: `avc1-kXX-<64 lowercase hexadecimal digest digits>`; `XX` is two lowercase hex digits of the actual kind. Abbreviations are lookup-only and must be unambiguous. No other case, padding or omitted kind is canonical.
- Codec integers: `u8`, `u16le`, `u32le`, `u64le`, `i64le`, and `i16le` as fixed-width little-endian fields. `bytes32` means `u32le(length) || length bytes`, subject to the field's cap. Boolean is exactly 0/1. `ref` is the 33-byte typed ID.
- A tag is exactly one byte. Unknown kinds, tags, unused flag bits, trailing bytes, duplicate map keys, unsorted canonical lists, out-of-range values, malformed length, or nonzero nibble padding must be refused, not coerced.
- A full object decoder re-encodes to the *identical bytes* and checks the typed ID. The physical store may compress, split, pack, and move those bytes without changing the logical ID. A store holding a root must protect all **owning edges** below it.
- Object kinds for initial v1: `0x01 Blob`, `0x02 MapLeaf`, `0x03 MapBranch`, `0x04 Conflict`, `0x05 Revision`. Reserved kinds are invalid until introduced through explicit versioning. No separate `State`, universal `Provenance`, or canonical Patch object.
- All algorithms that traverse untrusted input have caller-configurable resource limits and bounded streaming where feasible; failure to meet a limit yields **no authoritative result**. Never normalize a malformed object into a different ID.

## B. Blob and tree entries

`Blob(0x01).payload = raw bytes`. Its identity is over *exact* bytes, including NUL, CRLF, and encoding. It can represent a file or symlink-target payload; the consuming entry determines interpretation. A Blob may be large; physical chunking never changes its BlobId.

The canonical `Entry` descriptor used in directory maps or conflicts is:

| Tag | Fields | Meaning |
| --- | --- | --- |
| `0x01` | `ref(Blob 0x01) || bool executable` | Regular file; no hidden extra modes |
| `0x02` | `ref(Blob 0x01)` | Symlink target bytes; never follow at source decode |
| `0x03` | `ref(MapLeaf 0x02 or MapBranch 0x03)` | Directory, including empty |
| `0x04` | `ref(Conflict 0x04)` | Unresolved value at this exact path |
| `0x00` | no bytes | **Absent**, legal only inside a conflict expression or a conditional witness; not an ordinary stored directory binding |

A source root is a typed directory map reference, or a region-1 `Conflict` reference whose **every positive and negative term is a Directory**. Absent is forbidden on either sign at a source root: empty source is an empty MapLeaf, not a missing root. Entry tag `0x04` may reference only a region-0 Conflict; only a source-root reference may use region 1. Empty source root is an empty MapLeaf. Source root identity is its typed object reference; no wrapper is created merely to repeat it.

Path components are **raw bytes**, not slash-delimited normalized Unicode. Each basename must have 1–255 bytes, not include NUL or `/`, and not equal `.` or `..`. The logical source path has at most 256 components and 4096 bytes including `/` separators. Duplicate names are invalid; names sort by unsigned byte lexicographic order, independent of OS Unicode rules. A platform that cannot represent or distinguish names (case folding, normalization, reserved names) must refuse materialization rather than rewrite them silently. Special files, hard-link identity, ACLs, xattrs, ownership, file timestamps, and device nodes are not in v1 source and require explicit refusal or disclosure at import.

## C. Canonical directory maps

The source namespace is a **hierarchy of per-directory persistent path-compressed nibble-radix maps**. Each directory map binds *one basename* to its typed Entry; it does not flatten path separators across directories. Keys are each basename's high/low 4-bit nibbles, in unsigned-byte lexical order. A map node's suffixes are relative to the prefix already consumed by its ancestors; a MapId alone is not an authority to interpret a name without its complete map-root context.

**Fixed initial leaf rule:** if the complete key set for the current radix subtree contains **0–32 immediate directory entries**, represent it as one sorted leaf. If it contains **33 or more**, represent it as a branch at the *longest common remaining nibble prefix* of those keys. For each nonterminal key, partition on the next nibble (0–15) and recurse. A key that ends at the branch's common prefix is its single terminal; that terminal must end on a complete byte boundary. Do not emit empty child groups or redundant one-child branches. These conditions select one representation independent of insertion order. The 32-entry choice is an initial **format constant** rather than a measured universal optimum.

**MapLeaf 0x02 payload:**

```text
u8 key_count                               # 0..32
repeat key_count in full recovered unsigned-byte name order:
    u16le remaining_nibble_count           # 0..510
    ceil(remaining_nibble_count/2) bytes   # high nibble first, unused last nibble zero
    Entry
```

An empty directory is the one-byte MapLeaf payload `00`. A recovered complete key must end at an even nibble count and pass basename/path checks in the accumulated parent context. Leaf suffix keys must be unique, sorted by complete names, and each reconstructed key must belong to its immediate parent partition.

**MapBranch 0x03 payload:**

```text
u32le immediate_entry_count                 # 33..u32::MAX; TOTAL basename bindings in this radix subtree
u16le common_remaining_nibbles             # 0..510
ceil(common_remaining_nibbles/2) bytes     # prefix nibble packing
u8 terminal_present                        # 0 or 1
Entry if terminal_present=1
u16le child_bitmap                          # nonempty group nibbles, 0..15
for each set bit in ascending order:
    ref(MapLeaf 0x02 or MapBranch 0x03)
```

Require at least two outcomes from terminal plus child groups. Here `immediate` means bindings of this **directory**, not merely this node's direct terminal/child count: sum the terminal plus every child's total directory-binding count. Exact maximal prefix and 33+ count are part of canonicality. The `immediate_entry_count` is authenticated as a field within the hashed node. A *trusted validated* child count permits incremental branch→leaf normalization without visiting every descendant; imported unverified counts are never trusted on their own.

Each map node also has a **derived verified metadata cache** (not hashed): exact immediate binding count, maximum relative component depth, and maximum relative path byte length through all file/symlink/conflict alternatives under it. These summaries may be reused only if computed from the exact validated owning closure and codec version; otherwise verify recursively. An ID-valid radix fragment is not thereby valid at every placement: recovered basename, accumulated prefix length/parity and partition checks must hold at **each** placement, including shared node IDs. Only a complete validated directory root establishes context-independent source bounds. A subtree move can check new path bounds via these summaries but is not assumed O(1) when summaries are unavailable.

**Incremental editing:** a batch changes exact witnessed paths in a verified root. Clone just affected leaf/branch nodes and directory ancestors; reuse untouched IDs, split/collapse deterministically at the 32-entry rule. Commit one verified resulting root or nothing. Do not reconstruct the whole flat directory map. Diff compares IDs first and expands only changed subtrees or differing radix partitions; a threshold change may require a bounded local reconciliation but cannot drop entries. Refuse cyclic references, wrong kind, invalid bounds, duplicate or overlapping partitions and source that cannot be traversed safely.

**Qualification:** independently construct the same map from sorted, reverse, random, incremental, split/collapse, and batched edit orders; prove byte-equal roots on identical entry sets, and test very wide directories and long common prefixes. A native comparative benchmark may justify altering the 32-entry rule **before first release**, but the implementation must use one documented rule at a time. No fixed v1 object may silently change its bytes after release.

## D. Normalized typed conflict values

**Chosen v1 model:** a *flat signed multiset of exact source entry values* at the conflicted path, similar to Jujutsu's conflict expression but with conservative resolution. It prevents repeated same-path rebases from nesting an unbounded tree of conflict records.

A conflict has a positive list and a negative list of **Entry-or-Absent terms**. Terms are sorted by their exact canonical descriptor bytes (Absent sorts first), then encoded with multiplicity; there may be no entry of the same value with both signs after normalization. Flatten an input Conflict into signed terms before storage, cancel exactly matching positive/negative terms with equal multiplicity, and reject cyclic or noncanonical signed expressions. Terms at this path must be **resolved entry kinds or Absent**, not another Conflict; a directory term may contain conflicts at *descendant* paths.

**Conflict 0x04 payload:**

```text
u8 region                                  # 0 = path entry, 1 = source-root directory
u8 positive_distinct_count                  # 1..64
repeat sorted unique positive terms:
    u8 multiplicity                         # 1..64
    Entry-or-Absent
u8 negative_distinct_count                  # 0..64
repeat sorted unique negative terms:
    u8 multiplicity
    Entry-or-Absent
```

All term multiplicities sum to **at most 64**; total positive multiplicity minus total negative multiplicity equals **exactly 1**. Duplicate entries of the same sign must be combined into one term with multiplicity. Opposite-sign equal terms must cancel, not coexist. A resulting expression with one positive and no negatives is immediately stored as that normal Entry, never an unnecessary Conflict. When `region=1`, **all terms on both signs must be Directory descriptors**; Absent is invalid even alongside a directory. Root deletion means an empty directory map. A region-1 object is invalid in an Entry binding, and a region-0 object is invalid as a source root. A path conflict's type/mode/binary/absence alternatives are all retained as opaque values; authorship/provenance labels live in revision/operation metadata rather than contaminating source-value identity.

**Three-way combination:** for exact base B, left L, right R, form the algebraic expression `L + R - B`; if any operand is itself a conflict, substitute and flatten its terms (including sign inversion when used as a negative operand). Exact term cancellation is the *only algebraic simplification* **inside an unresolved expression admitted by the merge rules below**. Separately, the ordinary equality/base fast paths in §E deliberately collapse clean source values; they are **not** reversible symbolic algebra. Never automatically discard a nonidentical term via a same-change heuristic. For a small well-defined clean three-way value, the rules in §E may return an exact Entry and the operation retains its input/source comparison metadata separately.

Multiplicity is cancellation bookkeeping, not duplicated user choices: distinct descriptor values are shown once with their coefficients available for inspection. Source equality remains equality of the normalized signed multiset, not equality of its support set. Because the net coefficient is one, the largest realizable total under the 64 cap is 63.

**Unresolved-base guard:** after the outer equality/base fast paths, if B at this exact path is a Conflict, return `UnresolvedBase(ConflictId)` with **no output root**. Do not substitute a negative conflicted base automatically. For example B=`X+Y−Absent`, L=`X`, R=`Y` would cancel to Absent; B=`A+B−C` resolved differently to A/B would resurrect C. Neither side chose that result. Retain exact inputs in the caller's protection domain and require an explicit resolved comparison base or explicit replacement. This deliberately sacrifices automatic composition of divergent resolutions rather than fabricating another baseline or changing the flat byte grammar.

If an expression would exceed the term/resource bound, return `MergePendingTooComplex` and protect its input revisions; **do not invent a resolved value or drop source alternatives**. Incomplete data, I/O, memory, or deadline failure is also pending/aborted, **not** a semantic conflict. Deep directory-valued alternatives are protected through their immutable references; no arbitrary input is copied as marker text.

A conflict is a genuine value: it can appear in an authored revision. Materializing an unresolved conflict into an ordinary filesystem requires a **separate nonauthoritative presentation** (e.g., markers in a temporary file plus an association to its exact original ConflictId). The edited marker file alone is not a valid conflict object; explicit resolution binds a chosen full value to the original conflict version. Git export of unresolved conflicts must refuse or require deliberate explicit resolution, never publish marker text as if it were the native source.

## E. Deterministic merge and evolution

Inputs are **exact immutable revisions/source roots with provably complete ancestry**, not guessed shallow history. When there is exactly one maximal common ancestor, it is the automatic three-way base. **v1 does not fabricate a recursive virtual base** when there are two or more maximal common ancestors: return `AmbiguousMergeBase(base_ids)`, protect the inputs, and offer an explicit `--base REV` chosen from verified common ancestors (with an exact preview and warning that base choice can change the result). Unknown ancestry yields `NeedObjects` rather than an empty root. Future recursive-base automation needs its own versioned algorithm and qualification. Automatic merge never establishes program correctness.

For a fixed base B, left L, right R:

1. If L=R, return that exact value; if L=B, return R; if R=B, return L. **Same-result resolution is intentionally content-correct but can lose latent edit intent** if an earlier change becomes empty after rebase; a later rebase cannot reconstruct that original intent from a source diff alone. Retain the original immutable revision under the operation-log/undo retention policy and show a conspicuous `change became empty` diagnostic. Do not promise automatic reversible rebases of such a no-op unless the original change recipe/source is still available and explicitly selected.
2. If B/L/R are directories, merge child names recursively; if B was absent and L/R are both directories, recursively merge independent child adds. Do **not** implicitly union two replacement directories when B was another entry kind. Delete-vs-modify produces a whole affected subtree conflict.
3. If all three are regular files, merge the **content** and **executable bit** independently. Mode follows exact three-way equality/base rules. If content remains conflicted, construct its signed File terms using the original three BlobIds but **the same resolved executable bit on every positive and negative term** before normalization. These are exact derived component-merge descriptors, not a promise to preserve each original mode as unresolved; original input roots belong in operation retention. Content first tries byte equality/base rules; if disjoint text edits are deterministically nonoverlapping under the selected driver, emit the exact combined bytes. A content-only edit and independent mode-only edit can compose cleanly.
4. Initial text driver: `avc.text.diff3/v1`, fixed byte-preserving line tokenizer (LF, CRLF, bare CR terminators retained), patience anchors over unique lines with bounded Myers fallback for gaps. Compare exact byte lines; no Unicode or newline normalization. Identical hunks coalesce. Disjoint replacements and insertions at different gaps compose; overlapping unequal hunks, uncertain competing insertions, or edit-vs-deletion of the same range yield typed conflict, not an arbitrary side preference. Driver output depends only on the input bytes and this version's algorithm, not wall-clock, memory availability or randomized tie breaking.
5. Eligible text contents must have valid UTF-8, no NUL and at most 8 MiB per input; executable mode does not affect content eligibility; larger or binary files use exact equality/base rules or an optional explicit external merge that is **not** trusted to define the canonical automatic result. A configured driver can produce a proposed result for review, never silently execute untrusted source-provided code.
6. Incompatible types, symlink targets, binary contents, delete-vs-edit, or unresolved side inputs become a normalized signed conflict as in §D, **except** that a differing unresolved base returns `UnresolvedBase` after the equality/base rules. A missing path may be the legitimately normalized clean result at a nonroot path; it is never a valid source root. File/directory type conflicts preserve whole subtrees, not partial directory unions. Recorded move intent may guide a checked path remap only when base source and target witnesses still match; similarity or exact equal bytes alone are **hints**, not move authority. The initial witnessed-candidate composition implementation conservatively emits a whole-source region-1 signed conflict when a recorded relocation interacts with the other candidate's changed source/destination scope. Disjoint outside edits compose normally. Whole-root resolution is explicit and cannot independently choose mismatched rename/delete path rows. Snapshot-only `merge` does not infer a move from delete/add and makes no move-intent guarantee.
7. Invalid input, missing promisor object, unknown merge ancestry, differing unresolved base, or resource exhaustion never yields a fake clean or conflict result. Preserve exact roots and return typed incomplete/pending status.

**Exact `avc.text.diff3/v1` alignment:** trim equal line prefixes/suffixes within each patience region; find lines unique in both remaining regions, sort their matches by base position, and select the increasing subsequence of side positions using smallest-tail replacement. Recurse into its gaps. Unanchored gaps use exact Myers shortest-edit search, visiting diagonals from negative to positive with deletion preferred on equal predecessor reach. Diff hunks are maximal unmatched gaps between those matched lines. Identical hunks mean identical base half-open range **and exact replacement bytes**, and coalesce once. Nonempty adjacent replacement ranges are disjoint. An insertion's gap is its base line index; unequal insertions at the same index, or an insertion at either endpoint/interior of another side's replacement/deletion, conflict. No cross-gap coalescing or line-ending normalization occurs. Sort input sides lexicographically before computing work so swapping sides cannot change refusal behavior. Bounded work or allocation/output-byte exhaustion returns Pending, never a coarser diff or semantic conflict. Equality/base byte triage and fixed text eligibility precede work limits. `src/text.rs` documents the deterministic work charges; configured budgets bound execution and never select a different successful source value.

A versioned merge **recipe** records input revisions, bases, driver IDs, structural hints, and resulting root; it may be attached to an authored operation as optional metadata but is not an alternative canonical source authority. A source-only history import lacking that evidence can still be merged as source, but cannot claim to recover **intent already discarded by a previous clean resolution**. Changed-path logs and conflict provenance outside the result root cannot by themselves retain private source indefinitely.

Amend/rebase produce a new immutable RevisionId while retaining the relevant logical ChangeId. Split/fold allocate new ChangeIds and record precise mapping, not a timestamp-selected successor. Revert is a new authored inverse-content transformation with exact prior source witnesses; history undo is a local view operation and does not mutate previously authored objects. No tool must claim an old revision has ceased to exist just because a new version of its logical change is selected.

## F. Revision 0x05

Payload (field order is normative):

```text
ref source_root                              # MapLeaf/MapBranch or root Conflict
u8 parent_count_or_import_tag               # 0..16 (authored), 0x80 (Git anchor), 0x81 (Git continuation)
if byte is 0..16:
    repeat byte: ref(Revision 0x05)           # order significant; distinct
if byte is 0x81:
    ref sole_parent(Revision 0x05)           # owning edge
16 bytes ChangeId                            # cryptographically random for new authored changes
bytes32 author_utf8                          # max 4 KiB, valid UTF-8
bytes32 message_utf8                         # max 1 MiB, valid UTF-8
i64le unix_time_nanoseconds                  # UTC; timestamps not trusted for ancestry
i16le original_timezone_offset_minutes       # -1439 .. 1439
if byte is 0x80 or 0x81:
    32 bytes BLAKE3(exact raw Git commit payload)
```

For a **Git import**, do **not** assign an arbitrary random ChangeId: the same exact Git commit, current source and ordered native parents converge to the same native RevisionId. The import's 16-byte ChangeId is the first 16 bytes of `BLAKE3("AVC-GIT-ANCHOR\0v1\0" || u8 git_hash_algorithm || u8 raw_oid_length || raw_git_commit_oid)`, with algorithm 1=Git SHA-1 (20 bytes), 2=Git SHA-256 (32 bytes). Its Revision author is the exact Git author identity rendered as valid UTF-8 `Name <email>` (otherwise refuse native import), message is exact valid UTF-8 Git message (otherwise refuse), timestamp is Git **committer seconds × 1,000,000,000**, timezone is Git committer timezone offset minutes (refuse out-of-range). Original Git object header/author and committer metadata remain in foreign mapping for later round trips. These fixed choices are **not** a statement that Git ancestry is complete; remote URL does not enter canonical RevisionId. An initial native root not imported from Git uses a new cryptographically random ChangeId.

A zero-parent revision is an explicit native history root. Both import tags require a source map and commit to the SHA-1 adapter's exact raw commit payload. Other tags are reserved and refused. `0x80` is an **import anchor** with no native parents; original Git parents remain opaque at this boundary. `0x81` is an **imported continuation** with one owning native parent. The original Git commit must have exactly one parent, equal to the deterministic policy-1 projection of that native parent. History admission and Git export require matching [retained origin evidence](storage.md#experimental-selected-history-stream) and verify that edge. Different native views of the same Git commit need not have equal native IDs. Authored revision bytes are unchanged. A native revision cannot refer to a foreign Git OID as if it were an AVC RevisionId. Order of multiple parents is intentional first-parent order followed by other parents; parent references are owning edges, unique and acyclic. Changing message/author/parents changes RevisionId; stable ChangeId supports history editing without mutating the old revision.

Immutable detached signatures, external attestations, review/test approvals, and generated changed-path summaries are outside RevisionId. The revision cannot gain new canonical parents after its hash is published; foreign history expansion must make distinct native history views, not silently change a revision.

## G. API invariants and availability

The native core API works entirely against immutable refs:

```text
read(root, path, policy) -> Known(value) | Absent(proven) | Promised | Denied | Unavailable | Corrupt
edit(base_root, [Put/Remove/Move with exact expected prior values])
    -> PreparedRoot(root, verified_boundary) | Stale | Conflict | NeedObjects | Refused
diff(base_root, other_root, policy) -> path changes or typed Incomplete
merge(base, left, right, driver) -> Clean(root) | Unresolved(root) | Pending(inputs, reason)
```

A complete local authority verifies the required owning closure before acknowledging a durable root. A **native thin client** may recompute a *candidate root* using an authenticated complete base root, complete validated Merkle path proofs, sibling commitments and checked edits even when sibling blobs are absent. It must mark that root **conditionally verified against the base holder's promise**, not locally fully hydrated; the full remote must validate changed dependencies and own the complete closure before publication. This is different from a **foreign Git** partial tree, for which missing native BlobIds have not been computed.

Unsupported operating systems must refuse to materialize names/metadata they cannot preserve. Hash validity is distinct from origin authenticity, access authorization, local availability, consistency across multiple refs and executing source safely.

## H. Conditional edits and structural operations

All edit APIs operate on an **exact immutable base root** plus typed expected values, not live filesystem paths. Every action is explicitly `Put(path, expected Entry-or-Absent, new Entry)`, `Remove(path, expected Entry)`, `CopySubtree(source EntryRef, destination, expected_destination)`, or `MoveSubtree(source_path, destination, expected_source, expected_destination)`. An expected value is checked against the pinned source value, not an approximate mtime or rename heuristic. A failed witness refuses the *entire* candidate. Path components must pass the source and platform/security constraints independently.

**Structural phase:** resolve every move/copy source from the **original base**, validate its immutable value and all destination preconditions, and stage the resulting assignments. Treat moves as simultaneous: remove all move sources first, then install staged destinations; a sibling swap `a→b, b→a` can succeed with exact witnesses. Reject duplicate sources, duplicate destinations, destination/source aliasing that has no unambiguous simultaneous meaning, move-into-own-descendant, ancestor/descendant overlapping structural requests, and implicit overwrites of a changed destination. A nonempty target may be replaced only with its exact expected prior value and an explicit overwrite policy. No result of one structural operation becomes an *implicit* source for another.

**Leaf phase:** optional file/entry edits may target the **post-structural** candidate using explicit expected values against that computed view. Apply disjoint leaf edits as one unordered batch. Reject overlapping path updates, edit-under-deleted-directory, conflicting directory ancestry and any ambiguous ordering; if a caller wants sequential transformations, submit two separately verified candidates with exact intermediate roots. A recorded move may explain later merge/rebase path mapping, but raw matching bytes do not prove move intent.

Validate all changed/nested path lengths, directory cycle/alias constraints and owning closure before emitting the new source root. A reused subtree's depth/maximum relative path summaries may prove relocation bounds **only when verified for that exact referenced subtree**. Otherwise visit its descendants, or return `NeedObjects`/`Pending`; never claim O(1) relocation or silently truncate deep names. No failed stage publishes a partial tree root.

A native thin client can prepare the same transformation from authenticated path membership/absence proofs and untouched sibling commitments, but the result remains **conditionally rooted** until a complete holder validates and protects dependencies. An ordinary uncontrolled filesystem scan is **not** a source-level expected-value witness without pinned bytes and explicit observation scope.

## I. Format conformance before a stable release

### Cross-path uncertainty (open freeze gate)

Keep signed path terms and the conservative whole-source fallback for interacting witnessed relocations today. Do not encode a new component kind on the strength of the [reference experiment](research.md#correlated-conflict-experiment) alone.

Use one discriminating case: two checked moves of `src/p` to `lib/p` and `pkg/p`, plus independent edits to unrelated files. Preserve exactly the two destination choices, not independent switches that permit both or neither. Both unrelated edits must remain readable and editable without choosing a destination. Repeat after rebase and resolution, and after transferring the source without private operation records. Test the same snapshots without witnesses separately: matching bytes cannot establish a move.

Prefer a derived view if the existing canonical source can reproduce those choices and edits after reopening without hidden evidence. If losing the view changes legal resolutions, the information belongs in protected source, not a cache. Require a counterexample to the simpler representation before changing the grammar. A replacement must specify canonical grouping and ordering, ownership, bounded composition without enumerating independent choices, and exact refusal on budget exhaustion. Check divergent resolutions, mode changes, directory barriers and repeated composition against the existing regressions. Update codec, independent vectors, verification and transfer together before admitting new bytes.

Do not freeze revision bytes until the [Git continuation design gate](git.md#design-gate-continue-shared-history) can preserve exact foreign identity and native ancestry across independent stores. This gate does not change the object encodings specified here.

Before this v1 encoding is labeled stable: implement an independent reference encoder/decoder; pin empty map, one file, wide directory, split/collapse, symlink, conflict, revision and long-name byte vectors; compare against the Rust engine; run randomized insertion orders and independent flat-tree oracles; fuzz bounded invalid lengths/tags/path and hash collisions; and prove a real interop round trip (export/import/restore across stores and both codecs). This stable-release gate is cross-implementation conformance and interop, not an exhaustive every-device/every-fault hardware matrix. Fault-case coverage extends with each feature lifecycle (GC checks only when deletion exists) and hardware power-loss behavior is outside the format contract. A demonstrated defect in this unreleased grammar should be corrected explicitly rather than hidden behind reader fallbacks.