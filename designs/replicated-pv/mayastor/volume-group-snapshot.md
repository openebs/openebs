---
oep-number: OEP 3904
title: Add Volume Group Snapshot Feature to OpenEBS Mayastor
authors:
  - "@tiagolobocastro"
  - "@Abhinandan-Purkait"
owners:
  - "@tiagolobocastro"
  - "@Abhinandan-Purkait"
editor: TBD
creation-date: 06/04/2025
last-updated: 21/12/2026
status: provisional
---

# Add Volume Group Snapshot Feature to OpenEBS Mayastor

## Table of Contents

- [Summary](#summary)
- [Motivation](#motivation)
  - [Goals](#goals)
  - [Non-Goals](#non-goals)
- [Proposal](#proposal)
  - [Overview](#overview)
  - [User Stories](#user-stories)
  - [Implementation Details/Notes/Constraints](#implementation-detailsnotesconstraints)
    - [What the current code gives us](#what-the-current-code-gives-us)
    - [Components](#components)
    - [How a group snapshot is cut](#how-a-group-snapshot-is-cut)
    - [Timing: one ceiling](#timing-one-ceiling)
    - [Pre-checks](#pre-checks)
    - [Concurrency](#concurrency)
    - [Failure, core restart and HA](#failure-core-restart-and-ha)
    - [Network partitions](#network-partitions)
    - [csi-node changes](#csi-node-changes)
    - [Single-volume snapshots move into the core agent](#single-volume-snapshots-move-into-the-core-agent)
    - [CSI surface](#csi-surface)
    - [io-engine changes](#io-engine-changes)
    - [Control-plane API, store and configuration](#control-plane-api-store-and-configuration)
    - [Upgrades](#upgrades)
  - [Risks and Mitigations](#risks-and-mitigations)
  - [Open items to settle during review](#open-items-to-settle-during-review)
- [Graduation Criteria](#graduation-criteria)
- [Implementation History](#implementation-history)
- [Drawbacks](#drawbacks)
- [Alternatives](#alternatives)
- [Infrastructure Needed](#infrastructure-needed)
- [Testing](#testing)
- [References](#references)

## Summary

This OEP adds CSI volume group snapshots to OpenEBS Mayastor. One request snapshots several volumes
so that the member snapshots are consistent with each other in write order: no write lands on any
member between the first and the last member snapshot.

The core agent runs every snapshot "cut", group or single, under one time limit, the *ceiling*.
Each member's file system is frozen and its nexus paused, every member snapshot is taken, and then
everything is released. A failure, the ceiling running out or a core restart before all member
snapshots exist undoes the attempt, and the CSI retry starts a fresh one.

The design changes no HA code. io-engine gains a nexus pause by *pause id*. csi-node learns to
refuse unmount and expand while a file system is frozen.

## Motivation

Mayastor supports snapshots of single volumes. Applications that spread their data over several
volumes, such as a database with data and WAL on separate volumes, or a clustered service with one
volume per member, need all of those volumes captured at the same point. Snapshotting them one after
another gives each volume its own instant, and a restore can then mix states that never existed
together.

Kubernetes has made volume group snapshots generally available. Mayastor does not support them yet,
so users have to stop their applications or accept snapshots that do not match each other.

### Goals

- Implement the CSI GroupController service with the `CREATE_DELETE_GET_VOLUME_GROUP_SNAPSHOT`
  capability.
- Write-order consistency across members: no write reaches any member between the first and the last
  member snapshot.
- Clean file systems: freeze every published file-system member before its snapshot.
- All or nothing: a group either has every member snapshot or fails, and the error names the member
  and the step that failed.
- Recover from a core agent restart, an io-engine restart or a node loss at any point, without leaving
  a frozen file system or a paused nexus behind (one accepted exception is described under
  [Risks and Mitigations](#risks-and-mitigations)).
- Keep the time applications are stopped bounded, and well under the 120 s NVMe limits.
- Run single-volume snapshots through the same code path, so single and group snapshots share one
  lock, one freeze rule and one recovery path.
- Support file-system and raw block members, published and unpublished, in the same group.

### Non-Goals

- Application-level quiesce hooks (commands run inside pods before and after the snapshot).
- Best-effort or partial groups.
- Restoring a group as a unit. Restore stays per member, with a normal CreateVolume from a member
  snapshot.
- Long-lived consistency groups that volumes join and leave. A group exists only for the snapshot.
- Changes to HA switchover.
- A user-facing API to pause or resume a nexus.

## Proposal

### Overview

The core agent becomes the single owner of every snapshot cut. It keeps the cut's progress in etcd,
so a restarted core knows what to undo or finish. No node keeps a timer, a lease or an owner record.

| Topic | Proposal |
|---|---|
| File-system freeze | Kept, for group and single snapshots |
| Who runs the cut | The core agent only. No leases, node timers or owner records |
| Partial groups | All or nothing. The error names the volume that blocked the group |
| Single-volume snapshots | The freeze moves from the csi-controller into the core agent, same code path as groups |
| Clock | One ceiling: default 90 s, configurable, capped at 100 s. Every call's deadline is the time left |
| Core restart before commit | Revert and fail the attempt; the CSI retry starts a fresh one |
| CSI reply | Success at commit, when every member snapshot exists |
| Volume guards during release | Dropped once every member answers the first release round, or after 10 s; release keeps retrying without them |
| File system already frozen by another tool | Thaw, then freeze again, so the group owns the freeze |
| Deleting one member snapshot | Refused with `INVALID_ARGUMENT`; delete the whole group |
| Retry order | The member that failed the previous attempt is tried first, alone |
| HA | No change. Worst wait is about 110 s at the default ceiling, 120 s at the cap |
| Group pause | A pause by id in io-engine, so a resume never cancels someone else's pause |

### User Stories

#### Story 1

As a user running a database with its data and WAL on two volumes, I want one snapshot of both, so
that a restore of both volumes recovers cleanly.

#### Story 2

As a user with an application spread over several volumes, I want one VolumeGroupSnapshot to give me
write-order consistent snapshots of all of them, without adding freeze hooks to my pods.

#### Story 3

As a user, I want to delete a volume group snapshot, and all its member snapshots, when I no longer
need it.

#### Story 4

As an operator, I want a failed group snapshot to tell me which volume failed and at which step, on
the VolumeGroupSnapshot object itself.

### Implementation Details/Notes/Constraints

#### What the current code gives us

Three numbers set the limits: SPDK stops answering keep-alive after a subsystem has been paused for
120 s, the host's NVMe I/O timeout is 120 s, and HA retries a republish every 10 s. The rest follows
from how the nexus pause and the volume guard work today. File references are to the io-engine and
control-plane develop branches, and to the SPDK that io-engine pins.

| Fact | What it means for the design | Where |
|---|---|---|
| A paused nexus queues I/O; it does not reject it. io-engine pauses with `KEEP_ADMINQ`, so admin commands and keep-alive are still served | Hosts stay connected through a short pause; queued memory is bounded by queue depth (reasoned, to be measured) | io-engine `subsys/nvmf/subsystem.rs`; SPDK `lib/nvmf/ctrlr.c` |
| After 120 s paused, SPDK clears `KEEP_ADMINQ`; keep-alive then queues and the host drops the connection | The ceiling must stay well under 120 s | SPDK `lib/nvmf/nvmf_internal.h`, `lib/nvmf/ctrlr.c` |
| The host's NVMe I/O timeout is 120 s (chart `ioTimeout` 110 s plus 10 s) | The same bound, from the host side | chart `values.yaml` |
| The nexus pause is counted. Child add, remove and fault, snapshot and shutdown all share the counter | The group pause must carry its own pause id, or its resume could end another pauser's pause | `nexus_io_subsystem.rs`, `nexus_bdev_children.rs` |
| A resume that arrives while the pause is still running hits a debug assert | The core never sends a resume while that member's pause call is outstanding | `nexus_io_subsystem.rs` |
| `create_snapshot` checks the nexus is Open, pauses, snapshots and resumes. Inside an outer pause it nests | The cut reuses today's snapshot call; the group pause keeps the nexus paused around it | `nexus_bdev_snapshot.rs` |
| Shutting down a paused nexus works | HA moves and volume deletes work during and after a cut | `nexus_bdev.rs` |
| Pause state is not exposed over gRPC | Pre-checks need io-engine to report it (see [io-engine changes](#io-engine-changes)) | io-engine gRPC API |
| Every replica must be healthy to snapshot, in the core agent and in io-engine | No best effort; a rebuild that starts mid-cut fails the cut | `snapshot_helpers.rs`, `snapshot_operations.rs` |
| A volume's nexus is recreated only under the volume guard; the nexus reconciler skips owned nexuses | An io-engine restart mid-cut is safe: no nexus, no writes, until the guard is released | `reconciler/nexus/mod.rs`, `reconciler/volume/nexus.rs` |
| HA republish waits 1 s for the volume guard, then fails. HA retries every 10 s (18 times), then every 30 s | HA's delay is how long the cut holds guards, plus up to 10 s | `operations_helper.rs`, `ha/cluster/switchover.rs` |
| csi-node takes a per-volume try-lock on publish, unpublish, stage, unstage, expand and inside the freeze task; busy returns `ABORTED`. The freeze runs in a spawned task, so it finishes even if the call is cancelled | No new lock in csi-node; refusing unmount while frozen is a new check | `csi-driver/src/limiter.rs`, `node.rs`, `fsfreeze/mod.rs` |
| Freeze treats `EBUSY` as success; thaw repeats `FITHAW` until `EINVAL` | Today's release already ends another tool's freeze | `fsfreeze/bin/ioctl.rs` |
| A single snapshot today: the csi-controller freezes with no core lock, then the core agent takes the volume guard for the snapshot only | It can race a group cut; moving the freeze into the core agent removes the race | csi `controller.rs`, core `volume/service.rs` |
| The csi-controller calls REST with a 30 s timeout; the snapshot sidecar's timeout is 1 min | The cut cannot run inside one CSI call | csi `controller/main.rs` |
| The core agent's io-engine client sets a fixed timeout per message type, at least 30 s for nexus calls | Deadlines taken from the ceiling need a per-call timeout | `grpc/src/context.rs`, `controller/io_engine/client.rs` |

#### Components

| Component | Change |
|---|---|
| io-engine | Nexus pause by pause id; pause state and pause ids in nexus info |
| core agent | Group snapshot record and state machine; runs single snapshots through the same path; reaches csi-node for freeze and thaw |
| REST and OpenAPI | Group snapshot resource; freeze option on single snapshots |
| csi-controller | GroupController service; passes the freeze option to the core agent instead of calling csi-node |
| csi-node | Thaw and refreeze a foreign freeze; remembers what it froze; refuses unmount and expand while frozen |
| kubectl plugin | Lists group snapshots and pending releases; shows nexus pause ids |
| Helm chart | Snapshot CRDs and sidecars that support group snapshots; new core flags; `Recreate` strategy for the csi-controller |

#### How a group snapshot is cut

A cut moves through these phases. Each phase is saved in etcd before its work starts, so a restarted
core agent knows exactly what to finish or undo. The *commit point* is the save of `Releasing`: before
it everything is undone, after it everything is finished.

```mermaid
stateDiagram-v2
    [*] --> Pending
    Pending --> Quiescing: guards taken, pre-checks pass
    Pending --> Failed: pre-check fails or core restarts
    Quiescing --> Cutting: every member frozen and paused
    Quiescing --> Reverting: failure, ceiling runs out or core restarts
    Cutting --> Releasing: commit, every member snapshot exists
    Cutting --> Reverting: failure, ceiling runs out or core restarts
    Releasing --> Created: every member released
    Reverting --> Failed: every member released, member snapshots deleted
    Created --> [*]
    Failed --> [*]
```

1. **Pending.** The CSI name maps to one record, keyed by a UUID derived from the name. The core
   agent locks every member's volume guard in sorted order, runs the [pre-checks](#pre-checks) and
   assigns each member a snapshot id.
1. **Quiescing.** The core agent freezes file systems, then pauses nexuses.
   - Freeze comes first because it flushes dirty pages through the nexus; a paused nexus would block
     that flush.
   - The member that failed the previous attempt is frozen first, alone. If it fails again, the cut
     stops before touching the others.
   - The rest are frozen in parallel. Raw block and unpublished members have no file system to freeze.
   - Every published member's nexus is then paused with the group's pause id, in parallel.
     Unpublished members have no nexus and take no writes.
1. **Cutting.** The core agent takes every member snapshot in parallel, with today's io-engine snapshot
   call (or on the replicas directly for an unpublished volume). Every member is quiet before the first
   snapshot, so no write lands on any member between the first and the last snapshot. That is the
   write-order guarantee the CSI spec asks for.
1. **Commit.** When every member snapshot exists, the core agent saves phase `Releasing`. From here
   the CSI call returns success.
1. **Releasing.** The core agent resumes every pause, then thaws every file system, so storage is
   ready before applications write again. Once every release call has been answered, has failed to
   reach its node, or 10 s have passed, the core agent drops the volume guards. Members that did not
   confirm are retried in the background until they do. Then the group is `Created`.

Any failure before commit, or the ceiling running out, sends the cut to **Reverting**: the same
release as above, plus deleting the member snapshots already taken. The group ends `Failed`, and the
error names the member and the step that failed. A CSI retry with the same name starts a fresh attempt.

One rule protects io-engine and csi-node: the core agent never sends a release to a member while that
member's freeze or pause call is still outstanding. It waits for the answer or a transport failure.
Every call's deadline is the time left on the ceiling, so the wait is bounded.

```mermaid
sequenceDiagram
    participant S as snapshot sidecar
    participant C as csi-controller
    participant K as core agent
    participant N as csi-node (app nodes)
    participant E as io-engine (nexus nodes)
    S->>C: CreateVolumeGroupSnapshot(name, volumes)
    C->>K: create or find group (REST)
    par core agent runs the cut
        Note over K: Pending: guards in sorted order, pre-checks
        K->>N: FreezeFS (file-system members)
        K->>E: PauseNexusIo(pause_id = group/attempt)
        K->>E: CreateSnapshot (every member, in parallel)
        Note over K: commit: save Releasing
        K->>E: ResumeNexusIo(pause_id = group/attempt)
        K->>N: UnfreezeFS
        Note over K: guards dropped, Created
    and csi-controller polls
        C->>K: get group (every 500 ms, up to 20 s)
    end
    C-->>S: committed: success, same snapshot ids on every retry
    Note over C,S: still running after 20 s: ABORTED, and the sidecar retries
```

#### Timing: one ceiling

One clock, the ceiling, bounds a cut from `Pending` to commit. The default is 90 s, set by a core agent
flag and capped at 100 s. With the 10 s first release round, a pause ends by 110 s, before SPDK's
120 s pause timer and the host's 120 s I/O timeout. These bounds hold while the core agent is
running and the nodes answer its release calls.

- **Every call's deadline is the time left on the ceiling.** There is no separate per-volume
  snapshot deadline or pause-call timeout.
- **When the ceiling runs out**, the core agent stops waiting and reverts. Its calls end on the same
  deadline, so the release follows the rule above.
- **io-engine does not cancel a snapshot it has started.** The ceiling bounds the group's pause.
  io-engine's own pause inside the snapshot call lasts until that call ends, as it does for single
  snapshots today. A member snapshot that completes after the revert has no snapshot record left,
  and the existing garbage collection of unknown replica snapshots removes it.
- **First release round: 10 s.** Each resume and thaw call gets 10 s. When every call has answered
  or 10 s have passed, the core agent drops the guards.
- **After that, release has no deadline.** It retries in the background with backoff until every
  member confirms, with a metric and an alert while it lasts.
- **What the ceiling cannot fix:** a freeze stuck in the kernel cannot be cancelled. The ceiling
  still lets every other member revert and resume.
- **Longest time applications are stopped**, with the core agent running and the nodes answering:
  the ceiling plus the first release round, about 100 s at the default ceiling and 110 s at the
  cap. Normal cuts depend on member count and node latency, and will be measured in tests.
- **If the core agent is down mid-cut**, nothing is released until it restarts and recovers the cut
  (see [Failure, core restart and HA](#failure-core-restart-and-ha)). A file system stays frozen
  for that long. A nexus paused past 120 s loses its host path, and HA moves it once the core agent
  is back. An app node that cannot be reached is covered under
  [Risks and Mitigations](#risks-and-mitigations).

**CSI and REST.** The snapshot sidecar times out a call after 1 min, and the csi-controller's REST
client after 30 s. So the cut never runs inside one CSI call:

1. The csi-controller starts the cut with a REST request, then polls the group every 500 ms for up to
   20 s.
1. If the cut is still running, it returns `ABORTED`. The sidecar retries the same name with backoff
   (1 s rising to 5 min).
1. A retry finds the same record and polls again. After commit it returns success with the same
   snapshot ids every time.

**HA wait.** HA's republish fails while the cut holds the guards: at most the ceiling plus the 10 s
first release round. HA's next retry comes within 10 s, so HA waits about 110 s at worst at the default
ceiling, 120 s at the cap.

#### Pre-checks

Pre-checks run under the volume guards in `Pending`, before anything is frozen. Each failure names the
member and the reason, and the message shows in the VolumeGroupSnapshot's status and as an event on its
content object. A failed pre-check has started nothing, so none of them returns `ABORTED` (see
[CSI surface](#csi-surface)).

| Check | Why | CSI code on failure |
|---|---|---|
| The same name is already used with other volumes or parameters | The name is the idempotency key | `ALREADY_EXISTS` |
| Every member exists and is not being deleted | Nothing to snapshot | `NOT_FOUND` |
| Member count at or under the limit (core flag, default 16) | Bounds the parallel calls and the stop time | `FAILED_PRECONDITION` |
| io-engine on every nexus node supports pause by id | An io-engine not yet upgraded | `FAILED_PRECONDITION` |
| Published member: nexus Open or Online, not shutting down, faulted, frozen or already paused | io-engine refuses a snapshot otherwise; HA may be moving it | `FAILED_PRECONDITION` (retried) |
| Every replica healthy, no rebuild running | A snapshot needs every replica | `FAILED_PRECONDITION` (retried) |
| Published file-system member: its app node (csi-node) is registered | The freeze needs a target | `FAILED_PRECONDITION` (retried) |
| Group with a published file-system member: csi-node on its app node supports the frozen-volume rules | A csi-node not yet upgraded | `FAILED_PRECONDITION` |
| The member is not in another cut, group or single, that is unfinished (any phase other than `Created` or `Failed`) | Guards are dropped during release, and a core restart loses them until the old cut is recovered | `FAILED_PRECONDITION` (retried) |

#### Concurrency

- **Guards in sorted order.** Every cut locks its members' volume guards sorted by volume id, so two
  overlapping groups cannot deadlock. The loser waits 1 s, gets `FAILED_PRECONDITION` and the
  sidecar retries.
- **Single snapshots** take the same guard through the same core path, so a single snapshot and a
  group never overlap on one volume.
- **After release is sent** the guards are free. HA republish, volume delete and resize can run. New
  cuts on those volumes are refused until the release confirms.
- **Delete or move during background release:** release treats a missing nexus or an unstaged file
  system as already released.
- **Unpublish, unstage and expand** on a frozen volume are refused by csi-node (see
  [csi-node changes](#csi-node-changes)).

#### Failure, core restart and HA

Before commit every failure reverts; after commit every failure is retried until the release lands.
The core agent and etcd are the only owners of that decision.

| Phase when it happens | Core agent restarts | csi-node or io-engine fails | Nexus node dies (HA) |
|---|---|---|---|
| `Pending` | Nothing was done; the attempt is marked `Failed` | Pre-check fails, `FAILED_PRECONDITION` | Whoever holds the guard first wins; the other retries |
| `Quiescing` | `Reverting`: release every member, then `Failed` | The call fails or runs out of ceiling, then revert. An io-engine restart drops the nexus and its pause; the guard stops it coming back, so no writes | Republish is refused while guards are held; HA retries every 10 s and proceeds after the revert |
| `Cutting` | `Reverting`: release, delete the member snapshots taken, then `Failed` | The snapshot fails (a rebuild or a lost replica counts), then revert | As above |
| `Releasing` | Continue the release, then `Created`. A record saved as deleting finishes the release and the delete instead | Retried in the background without guards; alert while it lasts | Republish shuts the old nexus (this works when paused; the pause dies with it) and builds an unpaused one |
| `Reverting` | Continue the revert, then `Failed` | As `Releasing` | As `Releasing` |

**HA needs no change.** Republish already shuts down the old nexus, and that works on a paused nexus,
so HA never has to know about groups. It only waits while a cut holds the guards.

#### Network partitions

A partition is the one failure where a call can be neither answered nor known to have failed. The
core agent treats a call that runs out of ceiling as over, and releases. The cases:

| Partition | What happens | How it ends |
|---|---|---|
| Core agent to app node, before the freeze is sent | The freeze fails to connect | Revert; nothing was frozen |
| Core agent to app node, after the freeze, before the thaw | The file system stays frozen; the thaw is retried in the background | Thawed when the network heals, or by a manual unfreeze (see [Risks and Mitigations](#risks-and-mitigations)) |
| Core agent to nexus node, after the pause, before the resume | The nexus stays paused; the resume is retried in the background | Resumed when the network heals. Past 120 s the host path fails and HA moves the nexus; the old nexus and its pause go together |
| App node to nexus node (data path) during the freeze | The freeze flushes through the nexus and cannot finish | The ceiling runs out and the cut reverts; HA handles the path as today |
| Core agent to etcd | A phase cannot be saved | See open item 10 |
| Core agent to a node while a freeze or pause is in flight | A *stale call*: the request is still on its way when the core agent gives up and releases | See below |

**Stale calls.** The worry is a freeze or pause that arrives after its own thaw or resume, and then
stays with nobody left to release it. A late pause would end after 120 s through HA; a late freeze
would need a manual unfreeze. Two things stand in the way:

- **One connection keeps order.** A request sent later on the same connection never overtakes an
  earlier one. A stale freeze then runs before its thaw: the thaw finds the volume lock busy, is
  retried and thaws. A stale pause runs before its resume, and the resume waits for it.
- **A closed connection's request is not run.** When the core agent gives up on a call and closes
  that connection, the server drops the request when it finally arrives.

Both were tried with a test server built like csi-node (the same gRPC library, the freeze in a
spawned task, a per-volume lock), a blocked network or a stalled server, and a freeze that timed
out before the heal. With a closed connection the stale freeze never ran; on one connection it ran
before the thaw. Every run ended thawed. The same holds for a stale thaw or resume from an earlier
attempt: a new cut starts only after the previous release is confirmed, and the pause id carries
the attempt.

This is a small number of runs, not a proof, so a test with a real partition is in the plan. If a
stale call is ever seen, the options are, cheapest first:

1. The core agent resumes any pause id that belongs to no running cut; nexus info already reports
   the ids.
1. io-engine remembers the pause ids it has resumed and refuses a later pause with one of them.
1. `FreezeFS` and `UnfreezeFS` carry the same `<group snapshot uuid>/<attempt>` id, and csi-node
   refuses a freeze whose id it has already thawed.

None of them is part of this proposal. See open item 12.

#### csi-node changes

csi-node keeps its two existing calls, `FreezeFS` and `UnfreezeFS`, and gains three rules.

**How the core agent reaches csi-node.** csi-node already registers itself as an app node, and the
csi-controller already looks it up for single snapshots. The core agent uses the same registry behind a
small quiesce interface (freeze, unfreeze), so the transport can change later without touching the cut.

1. **Already frozen (`EBUSY`).** csi-node thaws (`FITHAW` until `EINVAL`), then freezes again, so the
   group owns the freeze. The cost is that another tool's freeze ends early, and its own unfreeze later
   fails with `EINVAL`; today's release already has that effect. The user docs will say not to combine
   other fsfreeze hooks with group snapshots.
1. **Remember what it froze.** csi-node keeps an in-memory set of the volumes it froze, set on freeze
   and cleared on thaw. A `FreezeFS` for a volume already in the set returns success without a thaw, so
   a retry never lets writes through mid-cut. Only `EBUSY` on a volume outside the set counts as a
   foreign freeze.
1. **Refuse unmount and expand while frozen.** `NodeUnpublishVolume`, `NodeUnstageVolume` and
   `NodeExpandVolume` on a frozen volume return `ABORTED` at once, and kubelet retries after the cut.
   - **Why.** Losing the mount removes the path the core agent needs to thaw. On older kernels an
     unmount of a frozen file system blocked until thaw. On a current kernel (6.8, ext4 and xfs) it
     returns at once, and the file system stays frozen with no mount left to thaw it through.
   - **How csi-node knows.** It asks the kernel instead of trusting the set: under the per-volume
     lock it tries `FIFREEZE`. `EBUSY` means frozen, so the call is refused. If the freeze
     succeeds, the file system was not frozen; csi-node thaws it straight back and carries on. The
     check survives a csi-node restart and a manual unfreeze.

**Controller unpublish during a cut** waits 1 s on the volume guard, fails, and the external-attacher
retries. No deadlock is expected, because kubelet's node unpublish comes first and is itself refused;
a test covers it.

**A csi-node restart while frozen** loses the set but not the refusal, because the refusal asks the
kernel. Unmount and expand stay refused until the core agent's release thaws the file system; a test
covers it.

Raw block volumes are never frozen; the core agent skips `FreezeFS` for them.

#### Single-volume snapshots move into the core agent

A single CreateSnapshot becomes a cut of one volume inside the core agent. Single and group snapshots
then share one guard, one freeze rule and one recovery path.

- **The csi-controller** stops calling csi-node. It passes the VolumeSnapshotClass `quiesceFs` value
  (default: freeze) to the core agent with the snapshot request.
- **The core agent** takes the volume guard, runs the pre-checks, freezes the file system if the
  volume is published and a freeze is asked for, takes the snapshot and thaws, under the same
  ceiling and release rules as a group.
- **No pause id for one volume.** io-engine's snapshot call already pauses, snapshots and resumes
  the nexus by itself.
- **Recovery.** The core agent saves a one-member cut record before the freeze, so a restart thaws
  the file system. The record is hidden from the group APIs and removed once the release confirms.
- **CSI and REST.** The same start-then-poll as a group, because a slow freeze can outlast the 30 s
  REST timeout. A retry finds the one-member record by snapshot id and polls it; it never starts
  a second cut.
- **What users see:** nothing new. Freeze errors now come from the core agent and name the step.

#### CSI surface

The csi-controller adds the CSI GroupController service with
`CREATE_DELETE_GET_VOLUME_GROUP_SNAPSHOT`. Member snapshots follow the spec strictly: they carry the
group id everywhere and cannot be deleted alone.

| Call | Behaviour |
|---|---|
| CreateVolumeGroupSnapshot | Starts or finds the cut by name, then polls for up to 20 s. Still running: `ABORTED`. Committed: success with the group id and every member snapshot (`ready_to_use` true, group id set), the same ids on every retry. Failed: the attempt's error; the next call with that name starts a fresh attempt |
| GetVolumeGroupSnapshot | Committed: the group. Still running: `ABORTED`. Unknown id or being deleted: `NOT_FOUND` |
| DeleteVolumeGroupSnapshot | Deletes every member snapshot, then the record. Unknown id: OK. A snapshot id that belongs to another group: `INVALID_ARGUMENT`; ids already gone are fine. While cutting: `ABORTED`. During background release the record is first saved as deleting, then the snapshots go at once and the record goes when the release confirms |
| DeleteSnapshot on a member | `INVALID_ARGUMENT`: "part of group `<id>`, delete the group" |
| ListSnapshots | Members report their group id |
| CreateVolume from a member snapshot | Normal restore, one member at a time |

**Error codes.** `ABORTED` means one thing: this group's cut is still running. The snapshot sidecar
treats `ABORTED`, `UNAVAILABLE` and `RESOURCE_EXHAUSTED` as "may still be in progress": it keeps its
being-created mark on the content object, and a delete of the group snapshot waits for that mark to
go. So every case where nothing is running or left behind returns a final code:

- A failed pre-check, a busy volume guard or a reverted attempt (the ceiling ran out, a node was
  unreachable, no space): `FAILED_PRECONDITION`.
- Problems in the request itself: `INVALID_ARGUMENT` or `ALREADY_EXISTS`.

The sidecar retries a final code with the same backoff, so transient problems still clear by
themselves, and the user can delete a group snapshot that keeps failing.

**Events.** The sidecar records every CSI error as a Warning event on the VolumeGroupSnapshotContent
and in its status, and the snapshot controller copies the message into the VolumeGroupSnapshot's
`status.error`. Our message is written for that place: "volume `<id>` failed at `<step>`: `<reason>`".
Retries are visible to users with no new component.

**After success there is no CSI call to carry an event.** A release still pending shows as a core
agent metric and alert, and in the kubectl plugin's group listing.

**Failed records** hold only metadata after the revert. They are kept for 24 h for troubleshooting,
then removed, unless a retry resets them first.

#### io-engine changes

io-engine gets one new idea, a nexus pause by pause id, and more fields in nexus info. The snapshot
call does not change. The develop branch has no nexus pause or resume RPC today, so both calls are
new API.

- **Pause id.** The core agent uses `<group snapshot uuid>/<attempt>`. The attempt keeps a stale
  resume from an earlier attempt away from the pause of a retry. io-engine treats the id as an
  opaque string.
- **Pause by id.** `PauseNexusIo{nexus_uuid, pause_id}` adds one count the first time an id is seen;
  the same id again returns success without a second count.
- **Resume by id.** `ResumeNexusIo{nexus_uuid, pause_id}` drops that id's count only. An unknown id
  returns success, so retries and stale resumes are harmless. Another pauser's count is never
  touched.
- **A resume while the pause is still running** waits for the pause to finish, then resumes, instead
  of hitting the debug assert. The core agent's ordering rule already avoids this; io-engine handles
  it anyway.
- **Nexus info reports pause state and pause ids.** The core agent's pre-check uses this to refuse
  an already paused nexus, and the kubectl plugin shows it for debugging.
- **Pause ids live in memory.** An io-engine restart drops the nexus and its pauses together, and
  the volume guard stops the nexus coming back during the cut.
- **No lease or timer** in io-engine.

#### Control-plane API, store and configuration

- **Store.** A group snapshot record in etcd holds the CSI name, the member volumes and their
  snapshot ids, the phase, the attempt, the member that failed last and a deleting mark. Before the
  first freeze it also saves each member's app node and nexus. Release and recovery use those saved
  targets, so a volume that moves or is deleted after the guards drop is still thawed on the right
  node. Single-volume cut records use the same type and are hidden from the group APIs.
- **gRPC and REST.** A group snapshot resource with create-or-find, get, delete and list. The
  single-snapshot request gains the freeze option.
- **Core agent flags.** The ceiling (default 90 s, capped at 100 s) and the member limit (default
  16).
- **Observability.** A metric and an alert while a release is pending; the kubectl plugin lists
  group snapshots with their phase and pending releases.

#### Upgrades

- **io-engine without pause by id.** The core agent checks that each nexus node's io-engine supports
  pause by id. A group whose nexus sits on an io-engine without it is refused with
  `FAILED_PRECONDITION`. Single snapshots need no pause id and keep working on older io-engines.
- **New csi-controller, old core agent.** The csi-controller must keep today's freeze path until it
  knows the core agent does the freeze. An old REST server ignores an unknown parameter on today's
  snapshot request rather than rejecting it, so the check has to be explicit, for example the group
  snapshot endpoint answering. See open item 11.
- **csi-node without the frozen-volume rules.** csi-node reports the capability when it registers
  as an app node. A group with a file-system member on a csi-node without it is refused with
  `FAILED_PRECONDITION`. Single snapshots still freeze through an older csi-node, as they do today.
- **Old and new csi-controller together.** Today's csi-controller thaws after every single-snapshot
  call, retries included, outside the core agent's guard, and that thaw could end a group's freeze.
  The chart runs the csi-controller as a rolling update without leader election, so the two can
  overlap. The chart switches that Deployment to the `Recreate` strategy, so an old csi-controller
  never runs next to a new one.
- **Capability last.** The csi-controller advertises the group capability only once every part above
  is in place, so the snapshot sidecar never sees a half-built feature.

### Risks and Mitigations

| Risk | Mitigation |
|---|---|
| The core agent loses contact with an app node after freezing it. With no node timers, that file system stays frozen until the network heals | Documented recovery: `fsfreeze --unfreeze <mount>` on the node. The nexus side heals itself: after 120 s paused, SPDK stops answering keep-alive, the host path fails and HA moves the nexus. See open item 9 |
| Thaw and refreeze ends another tool's freeze early | User docs warn against combining other fsfreeze hooks with group snapshots. See open item 2 |
| An unmount of a frozen file system blocks on older kernels, and on current ones leaves it frozen with no mount | csi-node asks the kernel and refuses unmount while frozen, also after a restart; test on the supported kernels with xfs and ext4 |
| A freeze stuck in the kernel cannot be cancelled | The ceiling still reverts and resumes every other member |
| HA waits up to about 110 s (120 s at the cap) while a cut holds the guards | Inside the NVMe limits; documented. See open item 4 |
| I/O queued in a paused nexus uses memory | Bounded by queue depth; measured in tests |
| etcd is unreachable mid-cut, so a phase cannot be saved | See open item 10 |

### Open items to settle during review

Each item has a proposal, so the review can agree or change it.

| # | Question | Proposal |
|---|---|---|
| 1 | Member snapshots: strict (no delete alone, group id reported) or relaxed (delete alone allowed, ListSnapshots without the group id)? | Keep strict |
| 2 | Thaw and refreeze ends another tool's freeze early. Is a docs warning enough, or should an existing freeze count as done and be left alone at release? | Thaw and refreeze, with the docs warning |
| 3 | The core agent calling csi-node: is the app-node registry behind a small quiesce interface the right abstraction? | Yes; no extra pod |
| 4 | HA gets no change and may wait during a cut: about 110 s at the default ceiling, 120 s at the 100 s cap. Acceptable? | Yes; republish already shuts a paused nexus |
| 5 | A release still pending after success: are a metric, an alert and the plugin listing enough, or should the csi-controller also post Kubernetes events? | Metric, alert and plugin listing |
| 6 | Defaults: ceiling 90 s (cap 100 s) and up to 16 members. Allow a per-class override? | These defaults; no per-class override yet |
| 7 | Code returned for unpublish, unstage and expand while frozen | `ABORTED`, which kubelet retries |
| 8 | Single snapshots save a one-member cut record, a few extra etcd writes each. Acceptable? | Yes; it is what makes the thaw survive a core restart |
| 9 | A core agent cut off from an app node leaves its file system frozen until the network heals. Is `fsfreeze --unfreeze` on the node enough, or should the plugin get a command? | Docs for now; a plugin command later if asked |
| 10 | etcd unreachable mid-cut, so a phase cannot be saved: what does the core agent do? The risky case is a commit save whose result is unknown | Release is the same action for commit and revert, so always release what was frozen and paused. The commit and revert saves are compare-and-swap writes on the record's revision (the store already has one), so only one of them can land, even if a timed-out save arrives late. Delete member snapshots only once the revert save is confirmed; if it loses to the commit, the record is `Releasing` and finishes as `Created`. CSI success only after the commit save is confirmed |
| 11 | How does a new csi-controller detect an old core agent that would silently ignore the freeze option? | An explicit check, such as the group snapshot endpoint answering; until then keep today's freeze path |
| 12 | A freeze or pause that arrives after its own release, when a partition heals (see [Network partitions](#network-partitions)). Close it by design, or accept it? | Accept it: connection order and closed connections cover it in our tests. Add a partition test; pick one of the listed options only if it is ever seen |

## Graduation Criteria

- **provisional to implementable:** the open items above are settled and recorded in this document.
- **implementable to implemented:** every test under [Testing](#testing) passes in CI, the kernel
  tests are done, the user docs are published, and the csi-controller advertises
  `CREATE_DELETE_GET_VOLUME_GROUP_SNAPSHOT`.

## Implementation History

- April 2025: provisional OEP merged with the overview sections ([#3896](https://github.com/openebs/openebs/pull/3896)).
- December 2026: the proposal rewritten in full after a proof of concept and a design review.

## Drawbacks

- New API surface: a group snapshot resource in REST and gRPC, two new io-engine RPCs, and a new
  record type in etcd.
- The core agent now calls csi-node directly, a new dependency direction.
- In the worst case a cut stops application I/O for the ceiling plus 10 s, and for longer if the
  core agent is down or a node cannot be reached.
- Strict member snapshots cannot be deleted one by one; the whole group has to be deleted.

## Alternatives

| Alternative | Why not |
|---|---|
| Keep the group logic in the csi-controller | It would have to keep persistent state of its own; the core agent already has etcd, the volume guards and the reconcilers |
| Leases or self-unfreeze timers on the nodes | More owners and more failure modes; the core agent and etcd are the one owner |
| Owner ids, owner records and a final ownership check | Only needed with several owners, and there is one. The io-engine pause id only keeps the group's pause apart from io-engine's own pausers |
| Separate timers per step | One ceiling covers every step with one setting |
| Best-effort partial groups | The CSI spec asks for write-order consistency or failure |
| Snapshot the members one after another | Does not meet the write-order guarantee |
| Drop the freeze and ask users to quiesce their applications | Puts the burden on users, and Kubernetes has no application quiesce hooks yet |
| A proxy component between the core agent and csi-node | An extra pod with no other user |
| Finish a cut after a core restart instead of reverting | Revert is one rule and costs one retry |

## Infrastructure Needed

- CI nodes with xfs and ext4 on the supported kernels, for the frozen-unmount test.

## Testing

Every failure row above gets a test, and one test needs the supported kernels.

**Rust cluster tests (deployer)**

- [ ] Happy path: three members on two nodes with writers running; every member restore passes an
      ordering check.
- [ ] One group with an unpublished member and a raw block member.
- [ ] A stuck freeze (fault injection): revert within the ceiling plus a few seconds; every other
      member resumed and thawed.
- [ ] Core restart in each phase (`Pending`, `Quiescing`, `Cutting`, `Releasing`, `Reverting`): the
      expected end state, no frozen file system, no pause left.
- [ ] io-engine restart mid-cut: revert; the nexus comes back after the guards drop.
- [ ] Rebuild starting mid-cut: revert.
- [ ] Nexus node down mid-cut: revert; HA republish succeeds within about 110 s.
- [ ] Network drop while a freeze is in flight, and while a pause is in flight, then heal: no file
      system left frozen and no pause left.
- [ ] App node unreachable during release: guards dropped, HA moves the nexus, the release confirms
      after the network heals.
- [ ] Two overlapping groups, and a single snapshot on a shared volume: one wins, the other gets
      `FAILED_PRECONDITION` and then succeeds.
- [ ] A group whose pre-check keeps failing can be deleted.
- [ ] Pause by id: a group pause plus a child-fault pause on one nexus; the group resume leaves the
      other pause; a stale resume, including one from an earlier attempt, is harmless; a resume
      during a pause waits.
- [ ] The pre-check refuses a nexus that is already paused.
- [ ] Old io-engine: a group is refused with `FAILED_PRECONDITION`; a single snapshot still works.
- [ ] Old csi-node: a group with a file-system member is refused; a single snapshot still works.
- [ ] A commit save that times out: the late save and the revert cannot both land.

**BDD scenarios**

- [ ] Same name and volumes: the same snapshot ids every time; same name with other volumes:
      `ALREADY_EXISTS`.
- [ ] DeleteSnapshot on a member: `INVALID_ARGUMENT`; a repeated DeleteVolumeGroupSnapshot: OK.
- [ ] Unpublish, unstage and expand during a freeze: `ABORTED`, then success after the cut.
- [ ] A foreign freeze (`EBUSY`): thawed and frozen again; the cut succeeds.
- [ ] csi-node restart while frozen: unstage is still refused; the core agent's release thaws it.
- [ ] A manual unfreeze during a cut: unstage works again without the core agent.
- [ ] A slow single-snapshot freeze: the CSI retries poll the same cut.
- [ ] Group delete during background release, with a core restart: no record left behind.
- [ ] Controller unpublish during a cut: retried, no deadlock.

**Kernels and chart**

- [ ] Unmount of a frozen file system on the supported kernels, xfs and ext4.
- [ ] The snapshot sidecar and snapshot-controller that the chart ships.

## References

- [CSI spec](https://github.com/container-storage-interface/spec/blob/master/spec.md): the group
  snapshot section, DeleteSnapshot errors, `Snapshot.group_snapshot_id`
- [KEP-3476 volume group snapshot](https://github.com/kubernetes/enhancements/tree/master/keps/sig-storage/3476-volume-group-snapshot)
- [Kubernetes-CSI Driver Developer Guide](https://kubernetes-csi.github.io/docs/)
- [Mayastor io-engine](https://github.com/openebs/mayastor) and
  [Mayastor control plane](https://github.com/openebs/mayastor-control-plane)
- Unmount of a frozen file system: [LKML thread](https://lists.openwall.net/linux-kernel/2007/06/20/1),
  [later LKML thread](https://lkml.org/lkml/2023/9/6/784)
