# AVC native synchronization and partial repositories

This document owns native object availability, remote requests and publication. The complete-history workflows and known-base exchanges below are implemented. Partial clones, general object negotiation, and path-restricted services are targets. Canonical source and proof rules live in [format](format.md), durable local ownership in [storage](storage.md), and [foreign Git interoperability](git.md) has its own adapter boundary. Native source control does **not** require a server.

**Available offline:** `history receive` admits a complete, pinned native history bundle into an explicit name under its local generation. It requires shared native ancestry and commits the objects and receipt together without moving selection or writing files. See the [independent return workflow](ux.md#return-a-finished-native-revision). This offline command does not use the network service described below.

## Share between independent local projects

On Linux and macOS, a trusted local AVC project can hold a team's published refs. Its working files and authored selection are separate from those refs. Use a path on a local filesystem, not a store shared over a network filesystem.

```sh
# In a project with an authored commit, create the shared main ref.
mkdir ../shared
avc --repository ../shared --experimental init
avc --experimental push ../shared

# Clone the shared main ref into a new editor folder.
avc --experimental clone ../shared ../colleague

# In a clone, after someone else pushes:
avc --experimental pull ../shared

# To review without moving the branch or files:
avc --experimental fetch ../shared --into incoming/main
avc ref show incoming/main
```

These commands default to `--ref main`. Clone publishes a complete, no-clobber project and attaches the named branch. It does not copy the peer's other refs, private receipts, or working files. Push sends the current authored revision, not saved drafts or on-disk edits. Fetch changes only the chosen local ref; push changes only the chosen peer ref. Both can create a name or fast-forward an existing one, and neither can overwrite a Git-tracked ref. Divergence is not resolved automatically.

The receiver verifies the complete owning graph and any retained Git-origin evidence without running Git. For an existing name it verifies the retained native history independently, checks both the old generation and revision, and requires the incoming history to contain that revision. Objects, origins, and the ref receipt commit in one transaction. A concurrent update fails the lease rather than losing a commit. A same-tip exchange records another generation.

Push and fetch print the exact request before moving a ref. After an uncertain response, inspect `avc receipt KEY` **in the receiving project**. To retry explicitly, use the same receiver, name, and `--revision ID --expect GENERATION:REVISION --request-key KEY` (or `--expect absent` for creation). An exact retry verifies the transfer and returns its original receipt without moving the ref again. Fetch checks the observed source generation as well as its revision before exporting. A same-tip update can invalidate that observation. If the source has moved, inspect the receipt instead of replaying against the newer revision.

`pull` records the fetched tip in `incoming/<ref>` by default, then fast-forwards the branch you were working on when the fetch started. It keeps the same folder. If you are already at or ahead of the fetched revision, it does not move the branch. If the branches diverged, the original branch changed during fetch, or incoming files overlap your edits, the fetched ref remains available for review. Plain pull never merges. For divergence, review and [merge](ux.md#merge-in-the-current-directory) the recorded revision, or [replay a linear range of unpublished work](ux.md#atomic-linear-restacking). If you already intend to merge, pass `pull --merge -m MESSAGE` with `--author` or `AVC_AUTHOR`. That still fast-forwards when possible. Otherwise it tries a clean merge on the originally pinned checkout, using the exact fetched revision as the second parent. If merge conflicts or local edits block it, no merge is authored and the fetch remains recorded. Add `--prepare` to `pull --merge` to save a conflicting merge for review, without changing live files or the branch tip. The command prints its preparation key. Use `merge --finish KEY -m MESSAGE` after resolving the saved conflicts; author and message for that commit are supplied at finish. A blocked file move is not a merge conflict. If file moves were interrupted, use the same [resume or abort commands as branch switch](ux.md#switch-branches-in-this-directory).

Use `pull --rebase` instead of `--merge` when the branch has unpublished linear commits. It still fast-forwards or does nothing when possible. On divergence, it finds the unique exact common ancestor, then replays the branch's linear suffix onto the exact fetched revision, retaining each ChangeId and its authoring metadata. Use it only for commits you haven't shared: it checks the fetched ancestry, not what colleagues may have received elsewhere. An ambiguous or incomplete ancestry, nonlinear range, conflict, or obstructing edit leaves the fetched ref available without moving the branch. Add `--prepare` to save a checkpoint at the first conflict, without changing live files or the branch tip. Run `avc diff --saved` to review it, resolve the saved conflicts, then use the printed `restack --here --continue KEY` command. Use `restack --here --cancel KEY` to discard the draft. Without `--prepare`, a conflict leaves no draft and prints a separate `restack --here --prepare` command for the exact range. An edit that blocks installing a clean replay does not create a draft.

An existing ref supplies the base for local fetch and push. On a first pull without an incoming ref, AVC can use the pinned authored revision of the branch you're working on. When the base is an owning ancestor, AVC stages the missing objects and the target's Git origin evidence, not another copy of the retained objects. At the same tip it compares verified history inventories without staging an archive. The receiver still verifies the retained bytes; a damaged base is not repaired by copying over it. With no usable base, clone and initial exchanges can use the complete portable history format. All of these leave a complete local history, not a partial clone, and store no endpoint or credentials.

### Share a fixed revision

Create the tag with `avc --experimental ref tag v1.2 --revision REVISION`. Then push the **local tag's revision**, not the current branch tip, using `avc --experimental push ../shared --ref tags/v1.2`. The same command accepts an explicit authenticated native endpoint and TLS config. Choose a fresh name: publishing to an existing tag fails even when it already points to the same revision. An exact retry with the original request identity can still recover the original result.

For a separate folder at that snapshot, run `avc --experimental clone ../shared ../release-check --ref tags/v1.2`. To keep the label in an existing project without changing its files, use `avc --experimental fetch ../shared --ref tags/v1.2 --into tags/v1.2`. Tags are independent of branch tips, specific to each repository, and are not imported as part of a normal clone of `main`.

### Retire a shared name

Run these commands in the repository that owns the published ref, or use the authenticated peer form below. A colleague's clone has its own refs.

```sh
avc ref show topic
avc --experimental ref retire topic --expect GENERATION:REVISION --request-key close-topic
# To restore the same revision, take the new retired generation from ref show:
avc --experimental ref reopen topic --expect RETIRED_GENERATION:REVISION --request-key reopen-topic
```

Retirement hides the name from `ref list` and stops new fetches and pushes under that name. It leaves the revision, its history, and all existing copies in place. A retired name is not absent: even an old push expecting absence cannot create it. Reopening verifies the retained history before restoring the name at a new generation. This does not delete local branches. Immutable tags and bound Git upstreams cannot be retired.

For a TLS peer, use a client certificate listed in the service's `maintainers` grant. You do not need a local project. Inspect the exact store, generation, and revision before changing the name:

```sh
avc ref show topic --peer "$peer" --tls-config maintainer.json
avc --experimental ref retire topic --peer "$peer" --tls-config maintainer.json \
  --store STORE --expect GENERATION:REVISION --request-key close-topic
```

To reopen, run `ref show` again with `--store STORE`, then use `ref reopen` with the retired generation, the same revision and a new key. On a lost response, repeat the **original** command with the same client certificate, store, name, action, lease and key. A recorded success comes back unchanged even after reopening or another advance. A refusal is not recorded as an outcome; when changing the input, inspect the current state and use a fresh key.

## Share across machines

`avc --experimental serve` serves one repository for native clone, fetch, pull, and push. Use a trusted filesystem on the server; clients do not open the server's database or working files. The service authenticates both ends with TLS 1.3 and HTTP/2. It uses only the specified CA files, and the server grants access to exact client leaf certificates. Readers can list published refs and download any named ref's owning ancestry. Writers can observe a named ref, create or fast-forward untracked native refs, and look up their own publication results. A write-only certificate cannot list refs. Maintainers can inspect live and retired ref leases and retire or reopen native refs. They cannot download or publish history unless separately granted those permissions, and neither readers nor writers can maintain refs unless explicitly listed in `maintainers`. There is no path or per-ref authorization, Git, system credential lookup, redirect, or HTTP/1 fallback.

Supply JSON configuration files explicitly. PEM paths are absolute or relative to the configuration file, and certificates are leaf-first if a chain is needed. Use provisioned certificates with `serverAuth` or `clientAuth` as appropriate; the endpoint's hostname or IP must match the server certificate. Bind only an address intended for the service. For example, this service config binds to loopback:

```json
{
  "listen": "127.0.0.1:8742",
  "tls": {"ca": "team-ca.pem", "certificate": "server.pem", "key": "server.key"},
  "readers": ["colleague.pem"],
  "writers": ["colleague.pem"],
  "maintainers": ["maintainer.pem"]
}
```

The client config contains its own TLS identity and the CA it trusts for the server:

```json
{"ca": "team-ca.pem", "certificate": "colleague.pem", "key": "colleague.key"}
```

```sh
avc --repository /path/to/server/project --experimental serve --tls-config service.json
avc ref list --peer avc+https://127.0.0.1:8742 --tls-config client.json
avc --experimental clone avc+https://127.0.0.1:8742 colleague --tls-config client.json
cd colleague
avc --experimental peer add avc+https://127.0.0.1:8742 --tls-config ../client.json
avc peer show
avc --experimental fetch   # record the incoming tip without touching files
avc --experimental pull    # fetch and advance the attached main branch
# After authoring a commit on main:
avc --experimental push
```

You can list refs before cloning, from outside any project. This shows published names, revisions, and generations, not local editor branches or a proof that the objects are available. Use `clone --store STORE --ref NAME --revision REVISION` to require the listed store and revision. If the list prints `more=yes`, use `--after NAME` with the last returned name and `--store STORE` with the reported store ID. Each page is a separate observation; refs can change between pages.

If a tip is too large for a full native TLS clone, pass a known ancestor revision as a checkpoint:

```sh
avc --experimental clone "$peer" new-project --tls-config client.json \
  --ref main --revision "$tip" --base-revision "$base"
```

The peer checks that the pinned target owns the ancestor before serving its bytes. The ancestor does not need a published ref. Use `--auto-checkpoint` instead if you do not know an ancestor: the peer uses the full archive if it fits, or chooses a first-parent checkpoint whose archive and delta both fit. Use `--base-ref checkpoint` to request a published checkpoint and combine it with `--base-revision` to pin that ref's revision.

Both transfers use the same authenticated store. The full checkpoint archive and the strict delta to the target must each fit the 1 GiB cap. AVC verifies both in a private store and materializes only the target, so an unsuitable checkpoint does not leave a base-only checkout. The automatic search uses one checkpoint, not arbitrary splits or a partial clone; it can refuse histories that have no suitable first-parent split.

`peer add` sets the default endpoint, exact store ID, and remote ref for the branch you're working on. The remote ref defaults to your branch's name; use `--ref NAME` to track a different remote name. Use explicit one-off commands for tags. Linked worktrees can use different defaults. AVC records the absolute path to the TLS config, not the credentials themselves. Keep that config and private key outside tracked source.

`peer show` works offline and prints the current branch's binding and its incoming ref. Renaming a local branch keeps its binding; deleting it drops the binding, not the incoming ref or any remote ref. Use `peer remove` to forget a binding while keeping the branch. Bindings to different stores or refs use different incoming names. Fetch, pull, and push pin their route when they start; removing a binding does not cancel an exchange already in progress.

You can still pass an explicit endpoint, ref and TLS config for a one-off exchange or exact replay. For explicit fetch, supply `--into`. A configured exchange never silently follows another store or falls back to an unpinned request. Configured fetch and pull require a server that confirms its store on the history response.

For disposable [large-blob builds](storage.md#fresh-store-large-blob-experiment), add `"large_blob_history": true` at the top level of **both** the service and client configurations. This selects `AVCHIS04` for native clone, fetch, pull, and push. When a pull already has the exact remote tip, both sides can verify their copies without sending an archive. When the receiver has a verified common base and the peer supports a large delta, only the owning difference is transferred. Other transfers use full archives. A large-profile client does not fall back to a legacy service or use a legacy delta. Use the same profile, transfer mode and certificate for an exact push retry. Leave this setting out for the default protocol.

The listener pins its repository when it starts. A history request observes and pins the named revision and generation. Clients require exact clean authored history before clone or ref publication. Failed reads do not create a checkout or change a ref. Pull can retain an incoming ref when workspace advancement fails, as with local pull.

A network pull offers the prior incoming revision, or the current authored revision on a first pull. At the same tip, it downloads only a verification record. If the offered revision is an ancestor, it downloads only the new objects plus exact Git origins. Both stores still verify their history and origin bytes. The pull records a new incoming ref generation and then tries to advance the branch you are working on. Missing or damaged retained history fails verification; download never repairs it. If the peer does not offer a delta for the pinned tip, pull can use a complete archive. A complete archive does not override an existing incoming ref's fast-forward requirement.

Push submits the authored revision, not working files or saved drafts. When the peer supports delta uploads and its ref is behind, push sends only objects outside the leased revision's owning history, plus exact Git origins. The client refuses if its authored history does not own the leased revision. The server verifies its retained base independently and checks the upload before admitting it. It commits objects and the publication result together, or records a stale lease with the live tip, absence, or retirement observed at rejection. Neither outcome moves the server's selection or working files.

If the response is lost, use the printed store and key with the original endpoint and certificate:

```sh
avc push-status avc+https://127.0.0.1:8742 --tls-config ../client.json --store STORE --request-key KEY
```

A result survives a service restart and subsequent ref updates. No recorded result does not rule out an in-flight push. To replay, pass the original endpoint, TLS config and ref explicitly, with the printed `--store STORE --revision ID --expect LEASE --request-key KEY`. Include `--delta` only if the original push printed it. The replay verifies the same body and returns the recorded result without incrementing the generation again. A changed request, including a switch between archive and delta, needs a new key. Authorization, invalid uploads and internal failures do not become durable CAS outcomes. A loopback regression checks lookup and exact retry after withholding the HTTP/2 reply, closing the client connection, and restarting the service.

Clone, fetch, and pushes that create a ref, repeat the same tip, or target a server without delta support send complete portable archives. Archives and deltas are limited to 1 GiB each. The listener admits four sessions at once and uses anonymous scratch and flow-controlled transfer. The receiver indexes objects in that staged file rather than copying them to a second spool. Leave space for the transfer, any separate Git-origin staging, and the receiver's new database rows. Publications are serialized within one listener; SQLite arbitrates with other processes. Network handshake and stream I/O have 15-second wait bounds and each network session has a five-minute deadline. A blocking worker keeps its session slot until it stops, even if the response is lost. Edit the certificate grants and restart to change access.

## 1. The four independent axes of a clone

A clone chooses (1) exact requested ref/revision, (2) history horizon, (3) which immutable tree/blob/revision objects are locally present, and (4) which files are materialized in a directory. These must never be conflated.

Native default `avc clone URL`: resolve and pin the remote's advertised default ref (or requested ref) at one exact version; obtain its current logical tree and **full ordinary working directory** for typical repositories. Initially fetch **up to 64 first-parent revision metadata records**, not every old blob or every side-branch history. Ancestors outside the fetched horizon remain *promised*, not fabricated roots. A path-scoped or `--no-checkout` clone may skip unrelated current blobs; `--history=all` deepens the requested ancestry; `--full` hydrates **the complete owning closure of explicitly selected refs** and proves offline reconstructability.

These are target network-clone semantics, not the behavior of the complete local clone above. Today's complete-only reader requires referenced dependency rows. Partial metadata must instead carry explicit promises for unavailable source/ancestry; merely omitting blobs from the current store is corruption, not a thin clone. Reuse the same canonical objects and SQLite authority when adding promise-aware reads.

History horizon, per-object size, transfer working memory and total retained history are separate bounds ([storage §4](storage.md#resource-scope-and-repository-incrementality)). Fetching 64 metadata records does not require all of their old source blobs, and a complete history transfer must not inherit a per-source 256 MiB lifetime limit. Declared resource refusal remains valid; silently truncating a complete export or rewriting missing ancestors as roots does not.

For large monorepos, prioritize requested source paths and metadata-first queries; do not require a virtual filesystem, daemon, or whole checkout. For small projects, first useful source and normal editor compatibility matter more than minimizing transferred bytes. An exact pinned ref version never silently changes mid-fetch; an explicit later pull can choose a newer tip.

## 2. Availability and proof states

| State | Interpretation |
| --- | --- |
| `PresentVerified` | Canonical bytes locally present and validated against exact typed ID |
| `Promised` | Referenced by an authenticated native root but not locally held; an authorized holder is declared |
| `Unavailable` | Promisor offline, timed out or unable to serve now |
| `Unauthorized` | Caller cannot access the requested path/object; do not leak neighbors through proofs |
| `AbsentProven` | Complete authenticated membership/absence witness proves the path missing |
| `MissingUnexpected` | Required object missing without valid promise (possible corruption/incomplete custody) |
| `Corrupt` | Hash, kind, canonical decoding, length or proof disagrees |

Authentication of a remote root is **not** local availability of its closure. A thin native client may derive a *conditional candidate* root using an authenticated complete base root, validated path membership/absence proofs, expected-value witnesses and sibling hashes, even though sibling blobs are not local. It must not call the result a fully hydrated local repository. An authorized holder must verify changed dependencies and retain the full closure before publishing the candidate.

A path-restricted principal must **not** receive raw Merkle parent nodes that reveal unauthorized sibling names or values. The holder can instead perform the path-scoped conditional update and return only permitted output. Without authenticated root/proofs, return `NeedObjects` or an explicitly pending edit; never invent a locally complete new root.

### Exercised locally: one witnessed file replacement

`Engine::prove_file_path` returns only the canonical map nodes on the route to an existing regular or executable file. `VerifiedFilePath::verify` checks each node against its expected typed ID, starting at a root pinned independently of the proof. It verifies the binding, not the blob bytes; if the caller reads the file, those bytes must match the binding's blob ID. Given a fully validated base and the exact old binding (including mode), replacing that file preserves all names, radix counts and splits. Rehashing the route yields a `ConditionalFileRoot` without loading sibling blobs or adding partial objects to the engine.

The local gate uses a complete SQLite holder to replay and verify the replacement. A 4,096-file fixture compares thin and full roots, races two disjoint edits through the existing **selection** CAS, and refreshes the losing proof before retry. Corrupt, missing, surplus or mispinned proof nodes cannot yield a candidate; an off-path corrupt blob also prevents the holder from publishing, even with a valid proof. Proof nodes may expose sibling bindings, so this is for callers already allowed to see them. There is no proof wire format, persisted thin state, authorization, thin insertion/removal or named remote publication.

`Engine::prove_absent_path` and `verify_absent_path` prove the first missing component using the same radix route. A prefix mismatch, missing terminal or child, or leaf miss proves absence. An incomplete route returns `NeedObjects` rather than absence; conflicts and non-directory ancestors are also errors. An absence proof does not construct an insertion or show that a resulting tree meets admission limits.

## 3. Native transport

**Implemented complete-history protocol:** TLS-authenticated HTTP/2 `POST /v1/history` takes bounded JSON `{name, revision}` (`revision` is optional) and returns the exact revision and generation in response headers. `POST /v1/ref` returns the nullable tip and store ID. `POST /v1/publish` takes a bounded base64url JSON `avc-intent` header (`store`, `key`, `name`, `revision`, and nullable `expected` revision/generation) and an archive body. Both directions use unchanged `AVCHIS01` or `AVCHIS03` bytes with checked length, completion and owning graph. `POST /v1/publication` takes JSON `{store, key}` for the authenticated writer and returns the recorded result or `not-recorded`.

**Opt-in large-blob archives:** A service with `large_blob_history` enabled also serves `POST /v1/history-large` and advertises `avc-publish-history-v4: 1` in `/v1/ref` replies. Both the response from that history route and a corresponding `/v1/publish` upload use `application/vnd.avc.history.v4` with exact `AVCHIS04` framing. The route rejects legacy delta and `avc-have` offers. It accepts `avc-large-have: REVISION` for an equal-tip check. When it matches the pinned tip, the service verifies the graph and responds with `application/vnd.avc.custody.v4+json`, carrying the same custody fields as the legacy equal-tip reply. The client checks the exact offer, store and named tip, then verifies its complete retained graph under the large-blob limits before applying the local ref lease. Blob records can reach 32 MiB; the existing 1 GiB transfer bound, metadata limits, exact store and tip pins, certificate grants and publication receipts are unchanged. The legacy route and content types retain their previous bounds. In a Git-free loopback test with two distinct 32 MiB blobs in history, the equal-tip response body fell from 67,110,072 bytes to 248 bytes. Both peers still verified the retained history; this counts response body bytes, not elapsed time.

**Verified equal-tip pull:** `POST /v1/history` may carry `avc-have: REVISION`. If it matches the pinned tip, the same request can return JSON `{store, name, tip, custody_v1}` instead of an archive. `custody_v1` is a domain-separated BLAKE3 digest of the authored root, revision, sorted owning object IDs, and sorted exact origin claims (revision, Git commit ID and raw commit digest). Both sides verify the bytes behind those IDs and claims. Source generation is checked before verification, including same-revision ref changes. The destination independently checks its own ref lease; its `sync-history` receipt identifies the local transition, not the remote generation. Explicit fetch replay continues to verify a complete archive.

**Verified known-base pull:** With `avc-have: REVISION` and `avc-delta: 1`, a strict owning ancestor can be the base of a delta, including a merge's second parent. The response `application/vnd.avc.history-delta.v1` carries `AVCDLT01`, exact base/tip/root IDs, an origin tag, an object count, sorted object records for `closure(tip) − closure(base)`, and all target Git origins when the tag is set. It ends with `AVCDEND1` and BLAKE3 over the preceding bytes, including the end marker. Count, lengths, ordering, checksum and EOF are checked. The client verifies the base alone, then verifies the target using only that base plus the pack. It does not use unrelated local rows to fill gaps. Admission checks the destination lease and commits missing bytes, origins and the ref receipt together. This wire envelope is not a new portable archive format or a partial clone.

**Verified known-base push:** `/v1/ref` advertises `avc-publish-delta: 1`. `/v1/publish` accepts the same delta envelope using its delta content type, with `expected` required and its revision equal to the delta base. A received delta is independently qualified against that retained base, even if the ref moved. The checked body digest binds the exact envelope to the publication intent. The store, principal, exact generation lease and atomic durable outcome are unchanged. The client never resends a delta as an archive after a failed or ambiguous response.

**Opt-in large-blob deltas:** A strict known base offered with `avc-large-have` and `avc-large-delta: 1` can receive `application/vnd.avc.history-delta.v2`. Services advertise `avc-publish-large-delta: 1` for uploads. The large envelope uses `AVCDLT02` and `AVCDEND2`; its other fields match `AVCDLT01`, with the 32 MiB limit applying only to Blob records. Receivers verify the retained base independently before using it and check exact difference membership and Git origin evidence. The 1 GiB transfer cap bounds the sent envelope, not the combined retained history. An ordinary fresh clone still needs a complete archive within that cap; a checkpoint clone can split that transfer into a full ancestor archive and a strict delta. In the loopback fixture, a changed-tip response fell from 67,110,072 bytes to 33,554,941 bytes when the receiver already had the parent. In a separate run, two 32 MiB changes advanced stores with 1,056 MiB of distinct blob payloads in their combined history; a fresh clone still refused before creating a destination. An upload retry uses the original profile and framing; a rejected or ambiguous delta is not automatically retried as an archive.

**Verified ancestor checkpoint:** `/v1/history-ancestor` (or `/v1/history-large-ancestor` for the large profile) requires `avc-store` and bounded JSON `{name, tip, ancestor}`. `tip` contains the exact named revision and generation. The reader grant is unchanged. The service verifies the tip's history and sends a full archive for the requested strict owning ancestor, with response headers confirming the store and target pin. It does not serve unrelated retained revisions or accept a ref change as a substitute. The client checks the archive's ancestor revision and then requires a strict delta for the original target pin. An automatic request sends `ancestor: null`. The service uses exact record sizes, including Git origin evidence, to choose the full target or the oldest eligible first-parent checkpoint. Both transfer bodies retain the 1 GiB cap. Ordinary clone and archive framing are unchanged.

**Target object protocol:** TLS-authenticated HTTP/2, versioned control requests, bounded JSON control schema and streamed binary object records. HTTP/3, gRPC or other transports can be added behind the same semantics. The transport does not determine canonical source identities. A record includes protocol version, exact typed ObjectId, canonical uncompressed length, transfer codec, encoded length, checksum and payload; physical batching/packaging is not identity. Verify final decompressed bytes against the ID before admitting them. Partial ranges are not independently whole-Blob-verified unless an authorized proof or complete stream establishes that fact.

Proposed semantic endpoints:

```text
GET  /v1/capabilities                 -> protocol version, object kinds, negotiated bounds
GET  /v1/refs/{name}                  -> exact target RevisionId, generation, auth scope
POST /v1/objects/plan                 -> wanted IDs, known IDs, priorities, bounded batch plan
POST /v1/objects/batch                -> immutable verified frames or typed missing/denied
POST /v1/objects/upload               -> stage/verify new objects, report dependencies
POST /v1/source/read                  -> exact path/range queries without checkout
POST /v1/source/apply                 -> conditional base root plus path witnesses/edits
POST /v1/refs/{name}/compare-and-swap -> expected version, new revision, request ID
```

Clients should batch and prefetch related objects, prioritize the current working set, use bounded parallelism and backpressure, deduplicate requests, and support verified resumable transfers. Reusable transport packs, cache tiers and geometric compaction may improve hosted scale (Pando/Scion principles), but need not become mandatory in local VCS or canonical format. Untrusted length, overlapping range, truncated stream, decompression bomb, hash mismatch or unrecognized object version never yields success.

## 4. Publication and remote consistency

Native objects can upload independently and be cached forever by immutable ID. A remote accepts a ref update only after **it** validates and durably protects the full owning closure, then atomically compare-and-swaps the named ref from `expected_generation` to a new generation. A stale ref returns its current target/version; it does not silently rebase the caller or use last-writer-wins. A destructive rewrite requires explicit permission plus the expected ref lease.

**Exercised locally:** `Repository::receive_file_replacements` takes an exact named tip and generation, witnessed replacements and one authored direct child. The single-file method delegates to it. The holder checks the original history, reconstructs the source, and verifies the child before promoting the same [snapshot to a writer](storage.md#publication-after-verification). Missing objects, the ref advance and a `receive-history` receipt commit together. The client sends no sibling objects, proof nodes or history bundle. Neither selection nor working files move.

The in-process read counterpart, `Repository::prove_ref_files`, checks an exact named revision and generation before reading. The holder verifies the complete retained revision closure on demand, then returns for each file the authored revision, the map nodes on the requested route, and the file bytes. `RefFileProof::verify` checks the revision against an independently obtained ID and checks the binding and blob hash without opening the holder. The proof remains about the same immutable revision if the name moves; publication still checks the lease again. The holder shares verification within the request, not across callers. It does not authenticate the name or generation, and map nodes can reveal sibling names. `Repository::prove_ref_absence` makes the same lease and complete-closure checks and returns the authored revision and absence route, without blob bytes. `RefAbsenceProof::verify` checks that route at the independently pinned revision, even if the name later moves and the path exists at its new tip.

The in-process write path shares the offline receive receipt; it does not attest client-supplied author metadata. Replay must still reconstruct from the original retained base; inspect the receipt by key to reconcile a lost response if reconstruction is no longer possible. It is not a service, wire protocol or path-authorization boundary.

Every publish has an idempotency key tied to its exact principal, target and request; a retry after lost response returns the accepted/rejected prior result, not another mutation. Independent refs may advance concurrently. A read of several refs is **not automatically one coherent repository-wide snapshot**: clients requiring that must request and pin an explicit multi-ref server snapshot token. This consistency guarantee must be documented at each API boundary.

A remote ref's durability/retention policy protects full source and ancestry dependencies. Draft roots may have explicit deadlines. GC/compaction cannot race protected refs, in-flight publications, active readers, remote replicas, or backup leases. Content IDs alone give integrity, not origin authenticity, access permission, encryption or remote availability.

## 5. Checkout-free source APIs

The same Rust source library underlies local CLI, eventual server and agent integrations:

```text
resolve(ref) -> revision+version
read(root,path,fetch_policy) -> Known | AbsentProven | Promised | Denied | Corrupt
diff(left,right,fetch_policy) -> exact changes | NeedObjects
edit(root,[expected old entry -> new entry]) -> candidate root | Stale | NeedObjects
merge(base,left,right,driver_version) -> exact root | Unresolved | Pending
publish(target,expected_version,candidate) -> Accepted | StaleRef | Denied | NeedObjects
```

Nothing requires a checkout or shell. A remote may compute a derived path query, blame or merge base lazily; derived data never authorizes a different canonical source or hides unknown ancestry. Read operations may populate immutable caches when online policy permits, but must not silently author commits, execute source hooks or move refs.

### One snapshot for several proofs

`Repository::prove_ref_files` accepts 1–256 distinct regular files on **one** exact name, revision and generation. This is a read, not a multi-file edit. One caller must be entitled to all returned evidence, including sibling names. Do not wait for unrelated callers to form a batch. Each path is bounded by 256 components and 4096 bytes. The 256 MiB response budget counts each encoded revision, map and file body every time it appears; each requested file is limited to 16 MiB.

1. Bound the path count and total request size and validate all paths before opening the read snapshot. Check the fence and load the pinned revision in that snapshot. A moved name before observation is stale. A move afterwards does not change the meaning of the result.
2. Verify retained ancestry once against the original rows. Keep the current source's own contextual and byte limits distinct from the larger history budget. Accumulate tip accounting during verification or check it separately; dropping `load_root` must not accidentally widen admission. Use transaction-aware helpers rather than nesting public operations that require an idle handle.
3. Trace each path against that same root, checking every requested map ID and final blob. Return the existing standalone proof per path in request order. Bound total response bytes including repeated nodes, reject duplicates and fail the entire request on an invalid binding or budget exhaustion. No proof of absence from an incomplete route.
4. Release the snapshot before returning, waiting for clients or attempting publication. The client verifies each proof independently. No read lease reserves a write. Publication rechecks the exact lease and establishes its own [custody evidence](storage.md#verification-reuse-boundary).

The [production comparison](research.md#named-file-batches-and-publication) measures two file proofs. Absence proofs remain single-path requests.

### First batch: replace existing files on one named tip

Use `VerifiedFilePath::replace_batch` to derive the proposed root and `Repository::receive_file_replacements` to publish it. Supply one exact named lease, one native direct child and one request key. The holder requires 1–256 distinct existing files, each changed in bytes or executable mode. Replacement bodies are limited to 16 MiB each and 256 MiB in total. No creation, moves, partial acceptance, automatic merge, network protocol or persistent thin store.

1. The proposer checks every route against the same pinned revision and root. Each replacement supplies a raw path, exact old file entry (blob and mode), new bytes and mode. Reject duplicate or overlapping paths. Apply all replacements to the original base, combining shared map nodes once; independently patching the root for each proof and keeping the last root loses writes. Bound aggregate paths, proof work and bytes before staging.
2. The holder checks the original retained history without the proposal overlay. Reconstruct the batch from its own base and the supplied replacements, not client-supplied sibling objects. Require a changed root equal to the child's root, the leased revision as sole parent and no Git origin. Use the existing named receive transaction and retry identity. A failed witness or denied receipt admits no partial result.
3. After a lost reply, reconcile the same request against its receipt even if the name has advanced. Never republish to discover the outcome. On a genuinely stale lease, fetch fresh proofs for **all** touched paths. If all old witnesses still match, rebuild on the new parent with a new request key. Otherwise return the mismatches for explicit review with the original proposal intact. A stale witness alone is not a three-way conflict.

This is a local library contract. It does not authorize exposing raw proofs to path-restricted readers or treating the proposal as a backup.

**Failure checks:** disconnect mid-upload, lost response after successful CAS, remote object promised but unavailable, stale expected path while editing, two agents racing a ref, corrupted compressed object, path-scope access denial, and signed/proven source no longer available offline. Each has a typed outcome and retains any already acknowledged input protection.

### Recover a file proposal after a restart

The Rust API can save a proposal without publishing a revision, reserving a name or changing an editor's selection. Use a trusted private directory **outside the checkout**: the file contains replacement bytes, paths, authorship and the request key in plaintext.

1. Call `repo.save_file_proposal(output, name, base, child, files, key)`. The holder verifies the original retained base and reconstructs the exact child. Saving is allowed even if the name moved. The call returns the child ID after installing a complete file without overwriting an existing path. It does not reserve the request key.
2. After restart, `SavedFileProposal::open(output)` checks framing, limits and checksum without a repository. Inspect `name()`, `base()`, `child()`, `request_key()` and `replacements()`. The checksum detects corruption, not substitution by someone who can write the file.
3. Call `proposal.publish(&mut repo)` to submit the original request. The holder checks the repository instance, reconstructs from retained history and applies the normal lease and receipt rules. After a lost reply, retry the same file or check the receipt by key. Publication never deletes the file.
4. For a stale, unaccepted proposal, review a newer lease of the same name. Call `proposal.save_rebased(&repo, new_output, fresh, new_key)` to create a separate proposal. The holder checks the exact newer lease and refuses an already receipted key. Every old blob and mode must still match. A mismatch leaves the original intact and creates no output. Success preserves the change ID, author, message, time and edits. Inspect the new child before publishing it; its lease can already be stale.

This is [local retry storage](storage.md#saved-file-proposals), not a backup or an offline clone. The file does not pin the base, contain its history, or confer access to the repository. The caller owns retention and cleanup.

### Recover an unpublished child without the original repository

While the original holder is available, call `proposal.export_history_file(&repo, archive_path)` and keep the returned child ID separately. This creates a **new private history archive** without publishing, even if the proposal's lease is stale. Choose a trusted directory outside the checkout. Unlike the retry file, this archive discloses all owning native ancestry, including deleted file contents and retained Git origin records.

To recover, initialize a fresh repository and call `fresh.import_history(File::open(archive_path)?, "recover")`. Check that the returned `after.revision` matches the saved child ID. The import selects the child's source and head without materializing files. It does not restore the old repository identity, named ref, lease, request key or receipts. Keep the original retry file if you still need to reconcile publication with the original holder.

### Git smart protocol is a future frontend, not a native storage mode

Once native hosting and conditional ref publication are qualified, an optional Git smart HTTP frontend may share the same **authoritative native refs and objects** through deterministic Git projections and guarded Git push conversion. It does **not** create an independent mutable Git repository, and the native object API remains the preferred feature-complete interface. Native-only refs may contain source/metadata that cannot be exported; a Git-visible ref must enforce exportability **before** any accepted update. See [Git contract](git.md#long-term-git-compatibility-one-engine-multiple-protocols). Derived Git pack/object caches are physical compatibility artifacts, not native source authority.

## 6. Adoption boundary

Git is **not** a native promisor. A Git partial clone may know foreign Git IDs for blobs whose native BLAKE3 hashes cannot be computed without content. The two supported integration modes, import-anchor semantics, foreign ancestry, Git-native partial edits and safe representable export are specified in [git.md](git.md). Do not introduce Git OIDs as hidden native Map IDs.

## 7. Qualification

Release checks include independent native object/proof verification; ordinary and path-scoped clones; a long-lived client deepening its history; full offline hydration/export; two concurrent publishers and retries; a huge current tree accessed without checkout; and a path-restricted caller who must not learn sibling names. Benchmark **first useful operation + later fetch**, not initial bytes alone.

In a Git-free release CLI comparison on an Apple M3 Max, three paired runs per build used separate stores over loopback mutual TLS. The fixture retained four distinct 16 MiB asset versions; the follow-up commit edited a small text file. Each command finished with usable files and preserved an unrelated local edit. The relay counted server TCP payload bytes, including TLS and HTTP/2 framing. Each operation used one connection.

| Operation | Full-archive median (`7102cd4`) | Known-base median | Server bytes, before → after |
| --- | ---: | ---: | ---: |
| First clone | 985 ms | 965 ms | 67,331,476 → 67,331,694 |
| One-edit pull | 780 ms | 468 ms | 67,331,928 → 1,784 |
| Unchanged pull | 718 ms | 224 ms | 67,332,175 → 1,402 |

With four 4 KiB asset versions, pull timings overlapped even though server traffic fell from about 19.6 KB to at most 1.8 KB.

For the push comparison, the cloned editor authored the text edit and then changed the same file again without committing. The timer covered push through the durable response, including both TLS connections for observation and publication. A subsequent pull in the server's editor verified the authored bytes (not the later edit), the unchanged asset, and an unrelated note. Three paired release runs compared full uploads (`8872c71`) with delta uploads:

| Retained assets | Full median | Delta median | Client bytes, before → after |
| --- | ---: | ---: | ---: |
| 4 × 16 MiB | 639 ms | 272 ms | 67,329,891 → 2,597 |
| 4 × 4 KiB | 48 ms | 44 ms | 20,373 → 2,599 |

These are local measurements, not WAN or Git comparisons. Deltas remove the transfer and staging of retained objects; both peers still verify history.

A follow-up reused each canonical decode's identity check during graph traversal and kept already-owned blob buffers from the staging file. In five paired warm release runs with four distinct 16 MiB asset versions, median one-edit pull fell from 454 ms (440–477) at `f145a5b` to 320 ms (317–636); unchanged pull fell from 236 ms (218–392) to 172 ms (160–217). The retained bytes and graph context were still verified, and each pull used one connection with about 1.8 KB or 1.4 KB from the server, respectively. Clone and the smaller fixture did not show a clear improvement.

### Local editor workflow

On the same machine, seven rotated warm release trials timed clone to usable files, a small commit and push, then a second small commit, fetch and replay over two peer commits, and a final push. The native editor ran without Git on `PATH` and used `restack --here`. The mixed editor used AVC against a local bare Git peer. Every trial retained its editor directory and unrelated note and checked the published graph and files. Peer setup, peer edits and those checks were outside the timer.

| Unchanged assets | Native AVC | Mixed AVC/Git | Stock Git 2.56.1 |
| --- | ---: | ---: | ---: |
| 16 × 4 KiB | 496 ms (469–505) | 1,032 ms (991–1,041) | 187 ms (185–200) |
| 16 × 4 MiB | 2.642 s (2.623–2.740) | 6.167 s (6.149–6.201) | 0.463 s (0.451–0.465) |

These are medians (min–max) with complete-history transfers between native local stores. Stock Git used its usual local clone path, which can hard-link objects. The table does not compare equivalent durability guarantees or predict network performance.

With local known-base transfers, seven more paired warm runs cut the 64 MiB native editor loop from 2.627 s (2.608–2.653) to 2.219 s (2.201–2.249). The first commit and push dropped from 568 ms to 368 ms, and the final push from 450 ms to 253 ms. The other editor still made an initial pull after the first push; its separately timed pull went from 537 ms to 412 ms, and a second pull at the same tip from 453 ms to 186 ms. Clone still transfers a full history. The 64 KiB timings overlapped.

A follow-up compared two release builds that both use known-base transfers, before and after reusing the staged archive for verification. With 64 MiB of assets, median clone time went from 781 ms (772–791) to 766 ms (748–810), and the editor loop from 2.249 s (2.236–2.267) to 2.231 s (2.201–2.297). The ranges overlap at both fixture sizes. This removes a full copy of the received object payloads on scratch disk; the timing does not establish a reliable speedup.
