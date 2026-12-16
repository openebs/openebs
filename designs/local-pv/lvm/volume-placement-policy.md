---
oep-number: OEP 4371
title: Group-aware volume placement for LVM LocalPV
authors:
  - "@duanhongyi"
owners:
  - "@abhilashshetty04"
editor: TBD
creation-date: 2026-12-07
last-updated: 2026-12-07
status: provisional
see-also:
  - https://github.com/openebs/lvm-localpv/issues/553
---

# Group-aware volume placement for LVM LocalPV

## Table of Contents

* [Summary](#summary)
* [Motivation](#motivation)
  * [Goals](#goals)
  * [Non-Goals](#non-goals)
* [Local PV scheduling semantics](#local-pv-scheduling-semantics)
* [Proposal](#proposal)
  * [User Stories](#user-stories)
    * [Story 1: Spread erasure-coded drives across physical disks](#story-1-spread-erasure-coded-drives-across-physical-disks)
    * [Story 2: Co-locate a WAL with its data volume](#story-2-co-locate-a-wal-with-its-data-volume)
  * [Implementation Details](#implementation-details)
    * [API](#api)
    * [Data flow](#data-flow)
    * [Policy semantics](#policy-semantics)
    * [Edge cases](#edge-cases)
  * [Risks and Mitigations](#risks-and-mitigations)
* [Graduation Criteria](#graduation-criteria)
* [Implementation History](#implementation-history)
* [Drawbacks](#drawbacks)
* [Alternatives](#alternatives)
* [Testing](#testing)

## Summary

LVM LocalPV currently picks a volume group (VG) for each new volume by sorting VGs by
free space ascending (least-free bin-packing). This is good for capacity utilisation but
harmful for workloads that need their volumes on **different physical disks of the same
node** — erasure-coded or replicated stores such as RustFS, SeaweedFS, Garage, or a
multi-`path.data` Elasticsearch node. On a one-disk-per-VG deployment, all of a
StatefulSet's drive PVCs can end up on the same physical disk, silently destroying the
fault-tolerance the storage engine is built around.

This OEP introduces **group-aware placement**: a PVC declares a placement group and one of
four policies (`affinity-required`, `affinity-preferred`, `anti-affinity-required`,
`anti-affinity-preferred`) via two annotations. The CSI controller resolves the
declaration from the PVC and freezes it into `LVMVolume.Spec.Placement`; the node agent
then filters/scores VG candidates by the group's existing volumes. One StorageClass serves
all policies, and PVCs without the annotations keep today's behaviour unchanged.

## Motivation

The VG-selection problem was raised in [lvm-localpv#553](https://github.com/openebs/lvm-localpv/issues/553):
least-free bin-packing packs new volumes onto the fullest VG. For erasure-coded storage
this is a failure-domain bug, not a tuning preference. A RustFS erasure set of 8 drives
configured as 4 data + 4 parity tolerates 4 simultaneous drive failures — but only if the
drives are on distinct physical devices:

| 8 drive PVCs land on | one disk failure destroys | survives? |
| --- | --- | --- |
| 8 distinct disks | 1/8 of the shards | yes |
| 1 disk (today's default) | 8/8 of the shards | **no — total data loss** |

The same "one PVC per spindle" shape appears in SeaweedFS (`-dir` lists), Garage
(`data_dir` per disk), Elasticsearch/OpenSearch (`path.data`), Kafka (`log.dirs`), HDFS
DataNodes, and ClickHouse multi-disk policies. Today the only way to guarantee it is
hand-tuned disk layout or per-disk StorageClasses.

### Goals

- Declare per-volume placement with **two PVC annotations**, no per-policy StorageClass.
- Four policies with explicit required/preferred semantics, analogous to Pod
  affinity/anti-affinity but scoped to **VGs on the same node**.
- Freeze the declaration into `LVMVolume.Spec.Placement` at provision time (immutable).
- Fully backward compatible: no annotations → existing least-free behaviour.
- Decision is made on the node agent, which reads real-time VG capacity via
  `ListLVMVolumeGroup(true)`. ([lvm-localpv#556](https://github.com/openebs/lvm-localpv/pull/556)
  makes the LVMNode CR fresh on every create/delete/resize, so a controller-side decision
  becomes viable in the future; the policy engine is a pure function over
  `(candidates, placement, occupancy)`, so moving the decision point would not change the
  policy semantics.)

### Non-Goals

- Node selection is unchanged by default (the existing `scheduler` StorageClass parameter
  stays untouched); the optional `node-pinning` annotation only narrows the candidate set
  when explicitly requested. Placement is node-local VG selection, not cross-node
  scheduling.
- Cross-group instance pairing (e.g. "WAL-A with data-A"); a group is one peer set.
- Physical-disk mapping beyond the VG (VG = disk is an operational convention).
- A hard anti-affinity guarantee across agents under cache lag (best-effort by design).

## Local PV scheduling semantics

LVM LocalPV volumes are node-local: a volume is created in a VG on a specific node, and
the pod using it can only be scheduled to that node. Node selection is therefore a pod
scheduling concern, not a storage one:

- Multiple volumes of one pod are always on the same node.
- A StatefulSet that wants single-node multi-disk pins its pods with
  nodeSelector/affinity; the provisioner then creates all its volumes on that node
  (WaitForFirstConsumer).
- This OEP only decides **which VG on the already-chosen node**. Node pinning, if needed,
  is achieved with existing pod scheduling primitives, not a storage-layer mechanism.

The two binding modes differ in who picks the node:

- **WaitForFirstConsumer**: the pod scheduler picks the node; the provisioner creates the
  volume there. Same-node groups are achieved with pod nodeSelector/affinity.
- **Immediate**: the CSI controller's scheduler picks the node at provision time, so
  same-group claims can land on different nodes. For that case the optional
  `openebs.io/node-pinning: "true"` annotation pins the group to the node of its first
  volume: the controller looks up the group's existing volumes (LVMVolume informer) and
  restricts the candidate nodes to that owner node.

## Proposal

### User Stories

#### Story 1: Spread erasure-coded drives across physical disks

A user runs a RustFS StatefulSet with 8 drive claims on a node that has 8 disks, one VG
per disk (`lvmpv-s0..s7`). Every claim carries:

```yaml
annotations:
  openebs.io/placement-group: rustfs-a
  openebs.io/placement-policy: anti-affinity-required
```

With `anti-affinity-required`, each volume lands on a VG the group does not already use.
If the node has fewer disks than drives, the extra claims stay Pending with a
`ResourceExhausted` event instead of silently collapsing the failure domain.
(`anti-affinity-preferred` is best-effort: it prefers the least-used VG and may co-locate
a volume with a group member when no empty VG exists — it never fails the claim.)

#### Story 2: Co-locate a WAL with its data volume

A store wants its write-ahead log on the same disk as its data (RustFS WAL, Kafka log
dirs, embedded DBs). The WAL claim shares the group's name and declares
`affinity-required`, so it is placed on a VG that already hosts a group peer on that node
instead of consuming a separate spindle.

### Implementation Details

#### API

Three PVC annotations (kebab-case, `openebs.io/` prefix, matching the project's style):

| Annotation | Value |
| --- | --- |
| `openebs.io/placement-group` | group name (DNS-1123 label, ≤63 chars) — required |
| `openebs.io/placement-policy` | `affinity-required`, `affinity-preferred`, `anti-affinity-required`, `anti-affinity-preferred` — required |
| `openebs.io/node-pinning` | `"true"` — optional, default off; pins the group to the node of its first volume (Immediate mode) |

The controller freezes them into a new immutable field:

```go
Placement *PlacementInfo `json:"placement,omitempty"`
```

```go
type PlacementInfo struct {
    Group       string `json:"group"`                 // DNS-1123 label, ≤63
    Policy      string `json:"policy"`                // enum of the four values
    Namespace   string `json:"namespace"`             // the claim's namespace
    NodePinning bool   `json:"nodePinning,omitempty"` // pin group to the first volume's node
}
```

`Namespace` is recorded because all LVMVolume CRs live in the driver namespace; groups
are isolated per `<claim-namespace>/<group>`. The earlier proposal's optional
`placement-role` annotation was dropped: it was only a peer-counting filter and cannot
express "WAL with data"; distinct group names cover decoupled scopes more explicitly.

#### Data flow

1. external-provisioner calls `CreateVolume` with PVC name/namespace
   (`--extra-create-metadata`, already shipped).
2. The CSI controller resolves the PVC through the existing PVC informer, validates the
   annotations (`InvalidArgument` for bad values), and freezes them into the CR.
   Resolution runs only on a genuine create: an existing volume is returned untouched, and
   a rescheduled volume keeps the placement of its previous CR (the PVC is not re-read).
3. On the node agent, `getVgPriorityList` keeps the existing regex / thin-pool / capacity
   filters, then counts same-group peers via a field index on the dynamic informer
   (keyed by `<claim-namespace>/<group>`) plus in-memory reservations and tombstones, and
   filters or reorders candidates per policy.

#### Policy semantics

| Policy | Behaviour |
| --- | --- |
| `affinity-required` | Only VGs hosting a same-group peer on the same node; none → `ResourceExhausted`, PVC Pending. |
| `affinity-preferred` | Prefer VGs with a same-group peer; otherwise any eligible VG. |
| `anti-affinity-required` | Only VGs with no same-group peer (24h deletion tombstones count); none → `ResourceExhausted`, PVC Pending. |
| `anti-affinity-preferred` | Prefer the VG with fewest same-group peers (live + tombstones). |

All placement paths share one comparator: score descending, then free space descending,
stable. Only the no-placement path keeps least-free.

#### Edge cases

- **First volume of a group** (no members anywhere): any eligible VG by most free space.
- **Peers only on other nodes**: `affinity-required` fails loudly and reschedules; it does
  not degrade to "any VG" (VG names are node-local).
- **Same-node unassigned peers**: a deterministic oldest-first leader
  (`creationTimestamp`, then UID) proceeds; newer peers wait/retry — no livelock.
- **Concurrent creation**: per-group lock + reservations; cross-agent cache lag stays
  best-effort.
- **Reschedule**: placement carried over from the old CR; node re-selection unchanged.
- **Snapshot restore**: inherits the source's placement for peer accounting, but the VG
  stays the source's (thin restore constraint); conflicting group/policy declarations are
  rejected with `InvalidArgument`.
- **Deletion**: a tombstone keeps the VG occupied for anti-affinity for 24h.

### Risks and Mitigations

- **Concurrent same-group creation could over-pack a VG.** Mitigated by a per-group lock
  and reservations; documented as best-effort across agents.
- **Mixed-version clusters.** Upgrade protocol: CRDs first, then all controller + node
  agent pods, then use the annotations; older components ignore placement and may erase
  `spec.placement` on full-object updates.
- **Any PVC writer controls placement** (no per-annotation RBAC). Documented; multi-tenant
  clusters should restrict these annotations via admission policy and use PVC quotas.
- **In-memory tombstones are lost on agent restart** and not recorded on force-delete.
  Documented best-effort.

## Graduation Criteria

- Unit tests for annotation validation, the policy engine, occupancy, tombstones,
  reservations, and the fail-closed wiring.
- Six e2e scenarios in `tests/placement_test.go` (CI/minikube).
- User guide `docs/placement.md` and CRD updates in all three artifacts (deploy/yamls,
  operator YAML, Helm chart).
- Upgrade protocol documented.

## Implementation History

- 2026-12-07: Tracking issue openebs/openebs#4371; implementation PR
  openebs/lvm-localpv#557 opened (unit tests + lint green; e2e pending CI approval).

## Drawbacks

- Placement is node-local; cross-node group affinity is not a goal.
- Concurrency is best-effort despite the lock.
- Tombstones are in-memory, not durable.

## Alternatives

- **StorageClass parameters**: per-class, cannot express per-claim policy (the same
  application may need data anti-affinity and WAL affinity).
- **One StorageClass per policy**: operational burden, and still cannot express group
  membership.
- **Decide in the controller**: the controller only has the 60-second LVMNode CR snapshot;
  the node agent reads real-time VG capacity.
- **A new CRD for placement groups**: unnecessary; two annotations + one CR field suffice.

## Testing

- Unit tests: `TestResolveVolumePlacement`, `TestRestorePlacement`,
  `TestApplyPlacementPolicy`, `TestBuildPeerStats`, `TestPlacementMemory`,
  `TestGroupLockTable`, `TestReadOccupancy`, `TestEvaluatePlacement`,
  `TestEmptyVgStatusError`, `TestWithPlacement`, informer/index construction tests.
- E2E: anti-affinity basic, tombstone migration, exhausted (replicas > disks), two-VG
  replacement Pending, concurrent best-effort, no-annotation regression.
- Local verification: `go test ./pkg/...`, build, `go vet ./tests/...`, e2e binary
  compile, `gofmt`, `golangci-lint` (0 issues).