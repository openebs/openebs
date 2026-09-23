---
oep-number: OEP 4245
title: OpenEBS Enhancement Proposal of Mayastor DiskPool Drain
authors:
  - "@abhilashshetty04"
owners:
  - "@abhilashshetty04"
editor: "@abhilashshetty04"
creation-date: 2026-06-23
last-updated: 2026-12-23
status: implementable
---

# Online Pool Drain

## Table of Contents

- [Summary](#summary)
- [Motivation](#motivation)
  - [Goals](#goals)
  - [Non-Goals](#non-goals)
- [Proposal](#proposal)
  - [User Stories](#user-stories)
  - [Implementation Details/Notes/Constraints](#implementation-detailsnotesconstraints)
- [Future Improvements](#future-improvements)
- [Testing](#testing)

## Summary

Pool Drain allows administrators to move all storage resources off a DiskPool before decommissioning
a pool or node, while the pool (and its node) stay **online** and continue serving I/O throughout.
Every volume replica residing on the pool is migrated to eligible pools while respecting topology
constraints; once the pool's replica allocation reaches zero the pool transitions to a `Drained`
state.

The feature will be modeled on the existing **node drain** and will reuse the existing
replica creation, removal and rebuild mechanisms. Migration will preserve full volume redundancy by
default by over-replicating a volume by one for the duration of each rebuild rather than the
faster-but-degrading approach of removing a replica and letting a hot-spare rebuild from a reduced
copy set. It will be exposed across the stack — REST (`PUT /pools/{id}/drain`), gRPC, and
`kubectl mayastor drain pool <id>` — and driven asynchronously by dedicated reconcilers over a
persisted drain state machine, with abort support, progress visibility, a cluster-wide cap on concurrent drains,
an optional forced-eviction policy for replicas that have no valid destination, and an explicit policy for
snapshots left behind.

## Motivation

Today OpenEBS Mayastor supports volume scale-up, volume scale-down, and replica rebuilds, and the
control plane can **cordon** a pool (block new replicas) and **drain a node** (move volume targets
off a node). However, there is no mechanism to evacuate an entire pool — to move all existing
replicas off one pool to other pools so the pool can be retired or serviced.

This is required for administrators wishing to decommission storage, replace hardware, remove a
node, or rebalance capacity. Pool Drain automates the process while maintaining volume availability,
leaving existing rebuilds undisrupted, and preserving topology constraints.

### Goals

- Drain a pool while it stays **online** with **no data unavailability** for the volumes whose
  replicas are migrated.
- Support evacuation of every volume scenario: single-replica published, multi-replica, unpublished,
  and degraded volumes.
- Provide **abort** support to cancel a queued or in-progress drain.
- Provide **progress visibility** for a drain. This expose initial/current pool statistics and list of
  replica being migrated currently.
- Rate-limit concurrent pool drains **cluster-wide** to avoid oversubscribing rebuild bandwidth.
- Rate-limit concurrent replica evacuation per pool so that one pool does not oversubscribe rebuild limit.
- Optionally **unsafe-rebuild-otherwise-evict** takes duration, we try to create a spare until the duration elapse.
  once it elapses, we destroy the replica if its not a last online replica on the volume.
- Provide **unsafe-evict** which allows user to opt-out safe over-replicating way of drain. Pools move into
  `Drained` faster. It cannot be combined with **unsafe-rebuild-otherwise-evict**. Scheduler
  will try to find new pools for the lost replica while volume is in Degraded state.
  Note: Unsafe evict won't remove child behorehand if its the last `Online` replica on Volume.
- Expose **`--snapshot-policy ignore`** (the default) to evacuate replicas only, leaving the pool's snapshots as they
  are. Allocation cannot reach zero, so the pool settles in the `PartiallyDrained` state.
- Expose **`--snapshot-policy accept-loss`** to destroy the snapshots left on the pool once every replica has
  been evacuated, so allocation reaches zero and the pool reaches `Drained`.
- Allow updating the existing drain spec if pool is not already in `Draining` or in the terminal state (`Drained`,
  `Cancelled` or `AwaitingCleanup`)

### Non-Goals

- **Snapshot evacuation** (moving snapshots with their replicas to another pool) is out of scope for
  Phase 1. Phase 1 only moves replicas; snapshots are either left behind or destroyed per the chosen
  policy. True snapshot evacuation is deferred to Phase 2 which will commence after Phase 1 is code complete.

## Proposal

A drain request lands the pool in a persisted `Queued` state and immediately self-cordons the pool
(blocking new replicas, snapshots, and restores from landing on it). A dedicated reconciler on pool
module will promote queued pools to `Draining` in FIFO order, up to a configurable `--max-concurrent-pool-drain`.
A dedicated pool-drain reconciler then migrates every replica off draining pool up to `--pool-replica-move-limit`
at a time. It requests a replica move on the owning volume, thus triggering a full rebuild.
When the rebuild completes, associated volume replica from the `Draining` pool is removed. When
the pool's replica allocation reaches zero, the pool transitions to `Drained` or `PartiallyDrained`
(when we have to dequeue the pool if we can't make progress on the drain procedure).

The drain state machine has the phases:

- `Queued` — admitted, self-cordoned, awaiting a concurrency slot. The pool with the longest time
  elapsed in the queue is picked first.
- `Draining` — actively migrating replicas.
- `Drained` — replica allocation reached zero (terminal).
- `PartiallyDrained` — no further progress can be made for now, with the reason reported alongside:
  snapshots intentionally left behind (`SnapshotsRetained`), the pool is offline (`OfflinePool`) or its
  import is cordoned by the user (`ImportCordoned`), or only single-replica volumes are left on an unsafe
  drain (`SingleReplicaEviction`). Not terminal: the pool is queued again once the reason is gone.
- `Cancelled` — a transient cleanup phase entered when a drain is cancelled. The drain is **retained** on
  the pool throughout cleanup — not cleared up front — so the pool stays discoverable and self-cordoned
  while the drain's changes are unwound; only once cleanup completes is it replaced by the user's own
  cordon, if any. Unlike `Drained` this is not a retained terminal state (see *Cancel support*).
- `AwaitingCleanup` - When all replicas are evacuated from the volume ownership perspective, drain does
   have anything to do more. We are just waiting on replicas to be garbage collected.

**Pre-requisites:** the pool must not already be in `Draining` or any of the Terminal (`Drained`, `Cancelled`
or `AwaitingCleanup`) state.

Blocking on `Cancelled` means a fresh drain cannot start until the previous drain's cleanup has fully
completed, which serializes the two and prevents a new drain's moves from being confused with the
cancelled drain's leftovers.

### User Stories

#### Story 1 — Decommission a node's storage

An administrator needs to remove a node from the cluster. This feature will be tied with node drain
feature but not in the scope of Phase 1. Administrator can drain each pool on the node with
`kubectl mayastor drain pool <id>`. Each pool's replicas are migrated to other pools elsewhere in the
cluster with full redundancy maintained throughout. They poll `kubectl mayastor get drain pool <pool-id>`
and watch the replica count fall to zero, at which point the pool reports `Drained` and the node can be safely removed.

#### Story 2 — Service/Replica a node disk

An administrator needs to remove the disk as its containeing multiple critical alerts for io errors.
This allows users to migrate all resource off of the pool while Application IO remains unaffected.

### Implementation Details/Notes/Constraints

#### Evacuation strategy: over-replicate vs fast-remove

For a multi-replica volume we could simply remove the replica from the draining pool, which would
trigger a full rebuild elsewhere instantly — pool allocation would drop quickly and the pool would
reach `Drained` fast. The drawback is that we lose a data copy and the volume runs **Degraded** for
the duration of the rebuild, which is an availability/durability regression.

Instead, drain temporarily **over-replicates** the volume: add a spare replica on an eligible pool,
wait for its rebuild to complete, then remove the replica on the draining pool. The volume's configured
replica count does not change, and the user cannot change it while this is in progress (see *Replica count
changes during a move*).

Because the spare is *above* the volume's configured replica count, the drain must be able to tell that
the extra replica is one it created. This will be tracked as a **replica move** on the volume,
naming the *moving replica* (the one on the draining pool) and the *spare* (the extra one). The moves will be
persisted with the pool's drain record, so they survive a restart. The spare itself will also be persisted as
being a spare for that move, so one which did not make it into the drain record (e.g. the core agent
crashed in between) is adopted rather than leaked. The existing replica count reconcilers need changes to
cooperate with the move.

#### Proposed reconciler changes

Pool drain will be asynchronous, carried out by reconcilers like most async operations in the core agent.
The feature needs a few new reconcilers and some changes to existing ones, under a single, deliberate rule:
**the hot-spare replica count reconcilers should be the only place that adds or removes a replica or a nexus
child for a move.** They own child add/remove today and will additionally need to take the move into account.

**Reconcilers to add**

- **Queue-promotion reconciler.** Looks at the `Queued` pools, counts the pools already `Draining`, and
  promotes in FIFO order by request time up to `--max-concurrent-pool-drain`.
- **Pool-drain (evacuation) reconciler.** Advances each `Draining` pool based on what it still holds:
  - Volume replicas left: starts moves, within `--pool-replica-move-limit`. Only volumes which are `Online`
    and have no move in flight are picked. If the drain is unsafe (either evict option) and only
    single-replica volumes are left, the pool settles at `PartiallyDrained` with `SingleReplicaEviction`.
  - Only replicas no longer owned by a volume left: `AwaitingCleanup`.
  - Only snapshots left: enacts the snapshot policy, so it never races the moves — either destroys the
    pool's snapshots (pool becomes `Drained`), or leaves them (pool settles at `PartiallyDrained` with
    `SnapshotsRetained`).
  - Nothing left: `Drained`.
  - Pool is unavailable (e.g. its node is offline): `PartiallyDrained` with `OfflinePool`.
- **Awaiting-cleanup reconciler.** Moves an `AwaitingCleanup` pool to `Drained` once it is empty.
- **Partially-drained reconciler.** Puts a `PartiallyDrained` pool back to `Queued` once what blocked it
  is gone: the pool is back, the drain is no longer unsafe, or snapshot loss was accepted.
- **Cancelled reconciler.** Waits until no volume with a replica on the `Cancelled` pool has a move left,
  then drops the self-cordon, restores the user's cordon and clears the drain record (see *Cancel
  support*).

On start, the moves of every `Draining` and `Cancelled` pool will be restored from their drain records.

**Changes required in existing reconcilers**

- **Hot-spare replica count reconcilers (volume and nexus).**

  (1) **Self-heal bypass:** volumes with self-heal disabled are skipped today. A volume with a move must
  not be, so that a drain — an administrator-initiated evacuation, not opt-in self-healing — moves replicas
  regardless of the volume's self-heal policy.

  (2) **Effective count:** both reconcilers target the configured replica count today. While a move which
  wants a spare is in flight, they should target one more, so the extra copy is created, attached, and
  rebuilt rather than pruned as excess.

  (3) **Driving the move:** before comparing counts, the volume reconciler should check the participants of
  the move. It should end the move if the moving replica is gone, forget a spare which is no longer part of
  the volume so a fresh one gets placed, and start unwinding the move when the drain was cancelled or the
  spare's own pool entered a drain. Once the volume has its effective count, it should ask the replica
  removal scheduler which replica to remove.

- **Offline rebuild.** A volume with a move should not be skipped for having self-heal disabled, and a spare
  which needs rebuilding should skip the grace period. Disabling the offline rebuild feature will **not** be
  bypassed: the move of a previously published but currently unpublished volume will then not progress until
  the volume is published. The cluster-wide rebuild limit and the offline rebuild limit will still apply —
  drain rebuilds queue behind the same rebuild budget as any other.

#### Drain lifecycle and policy flags

The per-replica evacuation flow below answers "how is *one* replica moved". At the pool level, the
policy flags (`--snapshot-policy`, `--unsafe-rebuild-otherwise-evict`) operate at two
different altitudes: the snapshot policy never rejects a request — if not set it defaults to
`ignore` — and decides only the **terminal state** (`Drained` vs
`PartiallyDrained`), while `--unsafe-rebuild-otherwise-evict`
fires only at the per-replica "no eligible destination" branch. The flow chart below shows how
they thread through the lifecycle.

```mermaid
flowchart TD
    Start[Drain pool requested] --> Q[Queued + self-cordon<br/>snapshot policy recorded,<br/>ignore if no flag given]

    Q --> Slot{Concurrency slot free?<br/>FIFO by request time}
    Slot -- No --> Q
    Slot -- Yes --> Dr[Draining]

    Dr --> Loop{Replicas remaining?}
    Loop -- Yes --> Claim{Volume already mid-move?}
    Claim -- Yes --> Foreign{Replica is the spare<br/>of that in-flight move?}
    Foreign -- No --> Wait[Wait — stay Draining<br/>deferred behind in-flight move] --> Loop
    Foreign -- "Yes, already Online" --> Keep["Spare is kept, moving replica is removed<br/>and the owning drain's move ends"] --> Loop
    Foreign -- "Yes, not Online" --> Resp["Spare is removed,<br/>owning drain places a fresh one elsewhere"] --> Loop
    Claim -- No --> Single{Unsafe drain and<br/>single-replica volume?}
    Single -- Yes --> Skip["Replica is not moved<br/>PartiallyDrained (SingleReplicaEviction)<br/>once only such volumes are left"]
    Single -- No --> Unsafe{"--unsafe-evict set?"}
    Unsafe -- Yes --> Direct["Start move without a spare<br/>moving replica is evicted, move ends"] --> Loop
    Unsafe -- No --> Mark["Start move, spare wanted"]
    Mark --> Attempt["Record time of first attempt<br/>Placement attempt"]
    Attempt --> Place{"Spare placed?"}
    Place -- Yes --> Reb{Spare still part<br/>of the volume?}
    Reb -- "Yes (rebuilding/done)" --> Move[Rebuild → remove moving replica<br/>→ move ends] --> Loop
    Reb -- "No — spare dropped mid-rebuild" --> Reset["Forget the spare, a fresh one is wanted<br/>time of first attempt is kept"] --> Attempt
    Place -- No --> Once{"--unsafe-rebuild-otherwise-evict elapsed<br/>and enough other healthy replicas?"}
    Once -- No --> Wait2[Keep trying to place<br/>stay Draining] --> Attempt
    Once -- Yes --> Force["Moving replica is evicted, move ends<br/>accept transient degrade"] --> Loop

    Loop -- No --> SnapLeft{Snapshots left on pool?}
    SnapLeft -- No --> Drained[Drained — allocation = 0]
    SnapLeft -- "--snapshot-policy accept-loss" --> Destroy[Destroy snapshots] --> Drained
    SnapLeft -- "--snapshot-policy ignore<br/>(default)" --> Partial[PartiallyDrained<br/>snapshots remain, pool online]
```

#### Cancel support

There is no dedicated abort command — a user cancels a drain by uncordoning it with the drain scope
(`uncordon pool <id> --drain`), which moves the pool to `Cancelled` and drives the undo of the drain's
changes on affected volumes (if any): already-evacuated replicas stay evacuated, ongoing unrelated
rebuilds are not changed, and each volume left with an extra replica by an in-flight move is brought
back to its configured replica count.

**The spare is removed, unless it is needed to replace an unhealthy replica.** While all the other replicas
are healthy the volume does not need the extra copy, so the spare is removed whatever its state, even if it
is already `Online`, and the moving replica stays where it is. If one of the other replicas is unhealthy, the
spare is the better copy: it is not given up even while it is still rebuilding, and once it is `Online` the
unhealthy replica is removed instead. If the spare came `Online` before the cancel was processed, the move
may already have completed as usual, in which case there is nothing left to undo.

The replica to remove is picked by the replica removal scheduler:

| Replicas other than the spare | Spare not `Online` | Spare `Online` |
|---|---|---|
| All healthy | Remove the spare, keep the moving replica | Remove the spare, keep the moving replica |
| Exactly one unhealthy (moving or unrelated) | Remove nothing, wait for the spare | Keep the spare, remove the unhealthy replica |
| More than one unhealthy | Remove nothing, wait | Remove nothing, wait until only one or none is unhealthy |

- When the unhealthy replica is the moving one, removing it completes the move.
- When the unhealthy replica is an unrelated one, the spare takes its place and the moving replica stays on
  the pool whose drain was cancelled.
- With more than one unhealthy replica we cannot tell which would return first, so none is picked until
  enough of them recover or get rebuilt.

If the spare was never placed, no longer exists, or the volume is already at (or below) its replica count,
there is nothing to remove and the move simply ends. The same is true if the moving replica was already
removed. In every case a kept spare becomes an ordinary replica.

The abort does not remove any replica itself: it flags the move of each affected volume as cancelled, and
the count reconciler does the removal and then ends the move. The end of the move is the completion
signal; the spare being gone is not, as it may be kept. Once no affected volume has a move left, the drain
record is cleared and the drain's cordon released. While an abort is waiting on a spare or on unhealthy
replicas, the pool therefore stays `Cancelled` and self-cordoned, and a new drain of it is not admitted.

**Releasing the cordon restores the user's cordon.** The drain's self-cordon is dropped, and the user's
cordon is **restored**, not dropped, including any changes the user made to it mid-drain. A pool the user
cordoned before draining is therefore still cordoned after the abort, exactly as the user left it.

**Uncordoning a non Draining pool with --drain is a release, not an abort.** `uncordon pool <id> --drain` on a pool
that is already `Queued`, `Drained`, `AwaitingCleanup` or `PartiallyDrained` has nothing to unwind — every move is complete — so it
skips the `Cancelled` phase and releases the drain immediately: the user's cordon is restored as above
and the drain record is cleared. This is how a drained pool is reopened for scheduling, for example
to restore from snapshots a `PartiallyDrained` pool retained.

#### Evacuation candidates

The reconciler enumerates every replica on the draining pool and evacuates it according to the owning
volume's scenario.

**Published volume, single- or multi-replica.** Add a spare on an eligible pool, let it fully rebuild,
then remove the child on the draining pool. The volume never drops below its configured redundancy.

**Degraded volume.** The same flow, but it must not disrupt an existing rebuild or cost the volume an
`Online` copy:

- **Wait** until the volume is `Online` before starting a move — do not stack a second rebuild on an
  already-degraded volume. Our own rebuilding spare is not such a reason; the
  draining-pool child may be removed as long as enough other copies are healthy to
  satisfy the volume's replica count.

**Unpublished volume.** There is no live nexus to rebuild through, so the split is by **target
history**, not replica count:

- **Ever published:** the volume holds data that must be preserved, so it is evacuated **exactly like
  a published volume** and with the same policy flags — only over the temporary nexus that the existing
  offline-rebuild mechanism provides, and regardless of replica count.
- **Never published:** there is no data to rebuild, so the spare counts as healthy as soon as it is placed
  and the draining-pool replica is removed without a rebuild.

**Snapshot replicas.** Snapshots cannot be migrated in Phase 1 and a moved replica leaves its snapshots
behind on the pool. by default, we will assume `ignore` if none specified.

- `--snapshot-policy accept-loss` — move all replicas, then destroy the snapshots left on the pool; allocation
  reaches zero and the pool reaches `Drained`.
- `--snapshot-policy ignore` — move all replicas and leave the snapshots; the pool reaches `PartiallyDrained` with
  `SnapshotsRetained` as the phase reason, Pool stays online serving them, and can be uncordoned and restore
  from later. Because allocation stays non-zero, destroying the pool still fails (*"still in use, consider
  draining it first"*) until the user re-drains with `--snapshot-policy accept-loss`.

(A volume with multiple replicas keeps its snapshot on the other replicas. The platform does support restoring volume from fewer
replica snapshots if volume restore policy is `besteffort`)

#### Unplaceable replicas and forced eviction

A replica may have **no eligible destination** — there may be no other pool with enough free space, a
matching cluster size, or a placement that satisfies the volume's topology / anti-affinity
constraints. The spare then never gets placed, and the volume keeps the pool in `Draining`
indefinitely. To bound this, the user can opt into forced eviction with `--unsafe-rebuild-otherwise-evict`, a **duration**:
rebuild the spare elsewhere if a destination exists, until we elapse the specified duration. If its passed as 0,
one attempt will be made to create spare. If the attempt fails then the moving replica is removed rightaway.

The time of the first placement attempt is recorded on the move itself, so each move is judged
independently. Placement is retried on every reconcile.

- **Placed:** the spare is rebuilt, and on completion the moving replica is removed and the move ends. No
  eviction.
- **Not placed:** whatever the reason of the failure, once the duration has elapsed since the first attempt
  (or right away if it is 0) the moving replica is evicted and the move ends.

The time of the first attempt is not reset when a spare is lost or replaced, so the duration covers the
whole move rather than each spare.

As a hard safety rule an eviction only takes place while at most one healthy copy would be missing from the
volume's replica count afterwards, and the volume must be `Online` for a forced eviction. This applies to
both eviction paths: forced eviction after a failed placement (`--unsafe-rebuild-otherwise-evict`) and
direct eviction (`--unsafe-evict`). An eviction does **not** require that a placement candidate exist for
the recreate; the caller has already accepted a degraded (and possibly open-ended, until a destination
frees up) rebuild.

**Single-replica volumes are never moved by an unsafe drain.** If either option is set, their replicas are
skipped altogether, without even attempting to place a spare. Once they are all that is left, the pool
settles at `PartiallyDrained` with `SingleReplicaEviction`. Re-submitting the drain without the unsafe
options queues the pool again and moves them safely.

By default (when neither `--unsafe-rebuild-otherwise-evict` nor `--unsafe-evict` is set) the design never
degrades a volume to make progress at all: a pool with an unplaceable replica stays `Draining` until
the user either frees a destination or aborts. The two options are mutually exclusive, a request with both
is rejected.

**Direct unsafe eviction (`--unsafe-evict`).** For users who explicitly accept the durability
trade-off, a separate option skips the safe over-replicate flow entirely and evicts replicas
**directly** — removing the child on the draining pool and letting the normal rebuild machinery
recreate it elsewhere degraded. It is offered as an opt-in escape hatch to drain faster or to make progress
when over-replication is undesirable. On the plugin it will be a **hidden** flag, fully functional for power
users who know it but omitted from `--help` and the generated CLI docs; on the REST/gRPC API it will be a
normal, documented option.

#### Spare fails mid-rebuild

A move can be interrupted after the spare is placed but before its rebuild
completes: the spare replica's node or pool goes down while the child is still rebuilding. Because a
rebuilding child carries **no rebuild/write log**, the nexus does not wait for it to return — it is
dropped from the nexus outright, and even if that exact replica later came back it would need a
*fresh full rebuild*, not a log-based catch-up. Critically, this is **not** a loss of redundancy: the
spare is the extra, over-replicated copy, and all the original copies (including the moving replica)
stayed `Online` throughout. Only the in-flight over-replication attempt was lost.

The move therefore recovers by **forgetting the lost spare** rather than waiting on the dead child. Once the
faulted child has been removed and the spare is no longer a replica of the volume, a **fresh spare —
possibly on a different eligible pool** — is placed, starting a new full rebuild. No new phase is needed;
the move simply falls back to "not placed yet", and volume health keeps following the nexus status as it
would for any rebuild. If the drain was cancelled meanwhile, the move ends instead.

#### The spare's own pool enters a drain

A spare is placed on an eligible, uncordoned pool — but nothing stops *that* pool from being drained
afterwards. (The reverse ordering cannot happen: the self-cordon is applied at admission, i.e. already
in `Queued`, so placement never picks a pool whose drain has been requested.) When pool B's drain is
admitted, any spare it hosts for pool A's drain is flagged for replacement; the count reconciler does the
same if that was missed, e.g. after a restart. What happens next depends on the state of the spare:

- **Spare not `Online`:** the spare is removed and pool A's move places a fresh one on another eligible
  pool. Waiting for it instead would waste a full rebuild, as pool B's drain would evict it once it came
  `Online` anyway.
- **Spare `Online`:** the rebuild is already complete, so the spare is kept and the moving replica is
  removed, completing pool A's move as usual. As with any move, this waits until the volume has enough
  other healthy copies. The former spare is now an ordinary replica on pool B, which pool B's drain
  evacuates with a move of its own.

#### Replica count changes during a move

A user request to change a volume's replica count, up or down, is rejected while the
volume has a move in flight, whatever the state of the spare. The rejection is a retriable-failed
precondition.

The way out is to wait for the move to finish or cancel the drain (`uncordon pool <id> --drain`).

**Admission and races.** The check runs under the same volume lock the drain and count reconcilers hold when
changing the move, so a move cannot start or end between the check and the scale operation.

**Replica churn not driven by the user** — a replica faulting and being removed mid-move — still happens.
If the volume drops below its replica count, replacing the lost copy takes precedence over placing the
spare, and the moving replica is removed only once there are enough other healthy copies.

#### Flow chart for evacuation

```mermaid
flowchart TD
    A[Replica selected for evacuation] --> B{Volume published?}

    %% ---------------- Unpublished ----------------
    B -- No --> C{Ever published?<br/>has target history}
    C -- No --> C1[volume count reconciler:<br/>add spare on eligible pool &<br/>remove draining replica — no rebuild]
    C -- Yes --> CD2[Start a move regardless of replica count;<br/>offline-rebuild only brings up temp nexus;<br/>count reconcilers add the spare,<br/>then remove draining replica]

    %% ---------------- Published ----------------
    B -- Yes --> H{Volume healthy?}
    H -- Yes --> SU[Add spare replica]
    SU --> RB[Full rebuild]
    RB --> SD[Count reconciler removes draining replica<br/>and the move ends]

    H -- No --> UR{Degradation is our drain spare<br/>rebuilding? Move in flight}
    UR -- No --> W1[Unrelated/pre-existing degradation —<br/>wait until volume healthy]
    W1 --> H
    UR -- Yes --> ON{Enough other healthy copies?}
    ON -- No --> W1
    ON -- Yes --> RM[Remove the child on the<br/>draining pool — done]
```

#### Progress visibility

A drain spans many reconciler ticks and minutes of rebuild, so users will get read-only visibility via a
`GET /pools/{id}/drain` API and the `kubectl mayastor get drain pool <pool-id>` command. Progress is the
pool's usage captured when it entered `Draining`, compared against its live usage on each query, which
keeps the reconciler free of progress bookkeeping.

#### Concurrency limits

Draining many pools at once would oversubscribe rebuild bandwidth and risk availability, so drains
will be rate-limited cluster-wide via a configurable `--max-concurrent-pool-drain` (default 3). A request is
admitted into `Draining` only when the number of pools already `Draining` is below the limit; queued
pools are promoted in FIFO order by request timestamp, which guarantees no queued pool is starved.
The cluster-wide rebuild backpressure remains a finer second line of defense that throttles
individual rebuilds.

A second flag, `--pool-replica-move-limit` (default 2), bounds how many replicas a **single** draining pool may
be moving at once. Both will be global core-agent flags applied uniformly — neither is a per-pool value
stored with the drain.

Without the per-pool limit a single busy pool could start moves for all its replicas at once and, since the
rebuild limit is global, starve every other pool's rebuilds.

#### Drain state and cordon

The following will be persisted on the pool, so a drain resumes where it left off after a restart:

- **The request:** when it was made, the drain policy (snapshot policy and the unsafe options), and the
  user's own cordon, if any.
- **The drain record:** the phase and its reason, the pool usage when it entered `Draining`, and the moves
  in flight — for each the volume, the moving replica, the spare if placed, and when placement was first
  attempted.

A pool is either cordoned or draining. Pools which are cordoned before an upgrade will not be affected.

A draining pool carries two cordons: the user's and the drain's own fixed self-cordon. A resource is blocked
if **either** blocks it. The self-cordon blocks new replicas, snapshots, and restores (nothing new should
land on a pool being emptied) but deliberately not imports: a draining pool must still be importable so it
can be brought back online after a node/engine restart and continue serving I/O while it drains. The user's
cordon retains full say over imports, so the drain never *relaxes* a user-imposed import block. If such a
pool goes offline mid-drain, it ends up in `PartiallyDrained` with `ImportCordoned` as the reason.

#### Move serialisation

A volume carries **at most one** move at a time, and this is what serialises drain moves for a volume. If a
move for the volume is already in flight, the drain reconciler **defers** the replica and retries once the
in-flight move has ended.

A move ends right after the replica picked by the scheduler is removed, or once the moving replica is found
to no longer be part of the volume. The exception is a spare removed because its own pool is draining, where
the move continues with a fresh spare. A cancelled move may end by removing the spare or an unrelated
unhealthy replica, leaving the moving replica in place (see *Cancel support*).

Over-replication is not specific to pool drain. It may be used in future by features like capacity
rebalancing, moving volumes to a specific type of pool or converting volumes between thick and thin.

#### API and UX surface

- **REST**: `PUT /pools/{id}/drain` will request a drain with the given policy (snapshot policy,
  unsafe-rebuild-otherwise-evict, unsafe-evict) and return the pool. `GET /pools/{id}/drain` will return the
  phase and reason, baseline versus live usage, and every in-flight move (volume, moving replica, spare,
  time of the first placement attempt, and why it is being unwound, if so), so a user can see *why* a
  drain is not progressing. Wherever a pool is returned (e.g. `GET /pools`) it will carry a compact version:
  phase, reason, baseline usage and the number of replicas being moved.
- **gRPC**: a new call on the pool service to drain a pool, returning the pool. The drain progress will be
  part of the pool's information, so the existing call to get pools will serve it.
- **kubectl plugin**: `drain pool <id>` (with `--snapshot-policy`, `--unsafe-rebuild-otherwise-evict` and
  the hidden `--unsafe-evict`) and `get drain pool <pool-id>`; a drain will be cancelled with
  `uncordon pool <id> --drain`.
- **Volume replica count**: changing it (REST `PUT /volumes/{volume_id}/replica_count/{replica_count}`,
  plugin `scale volume`) will fail while the volume has an in-flight drain move — see *Replica count changes during a move*.
- **DiskPool CR**: no change required for the feature to function. The number of replicas and snapshots
  are not currently on the CRD and could be surfaced on its status as an optional follow-up.

## Future Improvements

- **Allow other pools on the draining pool's node as placement candidates**: When the intent is to
  retire a single pool rather than its whole node, another pool on the *same* node is a legitimate
  destination for the over-replicated replica. Phase 1 conservatively excludes the draining pool's
  node from placement; relaxing this to permit sibling pools on the same node is deferred until
  Phase 1 is complete. It must be done carefully to respect the volume's node anti-affinity — two
  replicas of the same volume must never land on the same node.
- **Future selective-drain modes** (not in Phase 1): drain a single replica by `VolumeId`; target all
  replicas whose `VolumeSpec` matches a pattern (e.g. `thin`, topology, encryption); or target volumes
  above a size threshold (e.g. greater than 30 GiB). These would let users rebalance subsets of a
  pool rather than evacuating it entirely.
- **Limit drain initiated rebuilds**: With flaky networks rebuilds can be unstable. Since drain procedure
  depends on Full rebuild we probably should limit them as they can become bottleneck for the rebuilds
  meant to fix usual degradation.
  Possible ways:
   - Have a separate rebuild limit for drain

## Testing
