---
oep-number: OEP 4382
title: Mayastor replica scaling with VolumeAttributesClass
authors:
  - "@mowangdk"
owners:
  - TBD
editor: TBD
creation-date: 2026-12-16
last-updated: 2026-12-16
status: provisional
see-also:
  - https://github.com/openebs/openebs/issues/4382
  - https://github.com/openebs/openebs/issues/4380
  - OEP 4208
---

# Mayastor replica scaling with VolumeAttributesClass

## Table of Contents

- [Summary](#summary)
- [Motivation](#motivation)
  - [Goals](#goals)
  - [Non-Goals](#non-goals)
- [Proposal](#proposal)
  - [User Stories](#user-stories)
  - [Kubernetes Workflow](#kubernetes-workflow)
  - [Atomic Replica Scaling](#atomic-replica-scaling)
  - [Implementation Details](#implementation-details)
  - [Risks and Mitigations](#risks-and-mitigations)
  - [Open Questions](#open-questions)
- [Graduation Criteria](#graduation-criteria)
- [Implementation History](#implementation-history)
- [Drawbacks](#drawbacks)
- [Alternatives](#alternatives)
- [Testing](#testing)

## Summary

This proposal lets application owners change a Mayastor volume's replica
count by selecting a [VolumeAttributesClass (VAC)][vac] on a bound PVC.
CSI sends one absolute target to Core, which commits the change atomically
while preserving the volume ID, capacity and data.

## Motivation

StorageClass `repl` applies at creation. Today, changing an existing volume
requires a volume handle and [REST][rest] or CLI calls
[one replica at a time][validation]. A failed 1 → 3 sequence can leave two
copies. Mayastor CSI currently omits the [capability][caps]
and leaves [`ControllerModifyVolume`][stub] unimplemented.

### Goals

- Apply an absolute count to one PVC using existing placement and safety checks.
- Keep the original count until commit. Recover interrupted work and allow
  retries without an intermediate PVC edit.

### Non-Goals

Capacity changes, automatic scaling, read policy changes, a new Kubernetes
controller and continuous reconciliation of out-of-band CLI edits are out of scope.

## Proposal

### User Stories

1. **Availability.** As a workload's availability requirements grow,
   its owner increases the replica count of an existing volume from
   one to three without affecting other volumes using the same
   StorageClass.
2. **Read bandwidth.** Add copies for a reporting run and measure throughput.
   [`RoundRobin`][reads] can distribute reads. `LocalPreferred` may keep
   reads local. Speedup depends on the workload.
3. **Cost.** Reduce a reproducible dataset to one copy. Pool space becomes
   reusable after cleanup. Savings depend on billing and capacity reclamation.

### Kubernetes Workflow

Use Kubernetes 1.34+ with VAC v1, compatible [resizer][resizer] and
[provisioner][provisioner] images, [chart updates][images] and [RBAC][rbac]
to read VACs and patch PVs and PVC status. Enable [volume health][watcher]
(`agents.core.volumeHealth`) and leave `--extra-modify-metadata` disabled.

An administrator creates two classes. Their parameters are immutable.

```yaml
apiVersion: storage.k8s.io/v1
kind: VolumeAttributesClass
metadata:
  name: mayastor-repl-3
driverName: io.openebs.csi-mayastor
parameters:
  repl: "3"
---
apiVersion: storage.k8s.io/v1
kind: VolumeAttributesClass
metadata:
  name: mayastor-repl-1
driverName: io.openebs.csi-mayastor
parameters:
  repl: "1"
```

The `orders` PVC is bound to a published Mayastor volume with one replica
and no VAC. Its owner requests three copies.

```sh
kubectl patch pvc orders --type=merge -p '{"spec":{"volumeAttributesClassName":"mayastor-repl-3"}}'
kubectl get pvc orders -o yaml
```

The resizer passes the volume handle and class parameters to CSI. Wait for
`status.currentVolumeAttributesClassName` to match the request and
`status.modifyVolumeStatus` to clear. Once the team accepts the loss of
redundancy, a second edit requests one copy.

```sh
kubectl patch pvc orders --type=merge -p '{"spec":{"volumeAttributesClassName":"mayastor-repl-1"}}'
```

**Cancellation.** For an `Infeasible` request, [restore the previous VAC][pvc-cancel]
or choose a valid one. If no class has ever been applied, clearing the first
rejected reference can [stop retries without a CSI call][retry]. It does
not restore StorageClass defaults. [An applied VAC cannot be cleared][vac-validation].
Editing a PVC during `InProgress` cannot guarantee cancellation of an
accepted change.

### Atomic Replica Scaling

The proposed Core operation `ScaleVolume(volume_id, target_replicas)`
sets an absolute replica count for one volume. It has five guarantees.

1. **Atomicity.** Commit the target count and retained replicas together.
   Neither 1 → 3 nor 3 → 1 commits an intermediate count of 2.
2. **Idempotency.** A repeated target joins the active operation, including
   during recovery. When idle, verify an already satisfied target and
   return success without changing replicas.
3. **Concurrency.** Check active work first. Reject a conflicting target
   even if it matches the original count. Let the accepted operation finish.
4. **Recovery.** If a change fails before commit, restore the original
   protection before reporting failure. After commit, repair toward the
   committed target. A timeout alone never determines the outcome.
5. **Completion.** Report success only when the requested replicas are
   attached, healthy and synchronized, with no rebuild outstanding.
   Never remove the only up-to-date copy.

| Change | Before commit | After commit |
| --- | --- | --- |
| 1 → 3 | A serves writes while Core rebuilds B, then C. Verify all three are current. | Confirm the three live copies before returning success. |
| 3 → 1 | Choose A as survivor. Keep all three copies current and attached. | Recheck A before each removal. Confirm B and C are detached and disowned. [Physical cleanup][cleanup] may finish later. |

### Implementation Details

**Core.** Initially accept only healthy, published volumes. Reuse the
scheduler to check topology, capacity and [affinity][affinity] for the full
target. Keep [snapshot checks][validation] for additions and reject reductions
with snapshots. Serialize conflicting rebuilds, moves, snapshots and direct
REST or CLI changes.

Reuse Core's [timeout handling][timeouts] and [volume reconciler][volume-loop].
A CSI deadline can expire while Core continues working. After a restart,
Core must recover the commit decision, check [live membership][health] and
resume only unfinished work, even with [self-healing disabled][self-heal].
A delayed operation must never reverse a confirmed result or remove a
replacement survivor. Defer destructive work whenever safety is uncertain.

For example, if C fails to rebuild during 1 → 3, the committed count stays
at 1. Retries join recovery until Core verifies the original protection.
A later request for 3 can then start a fresh attempt without another PVC edit.
If Core committed 3 but lost the reply, it verifies or repairs the three copies.

**CSI.** Advertise `MODIFY_VOLUME` only when Core supports atomic scaling
and health reporting. Each [`ControllerModifyVolume`][modify] call submits
at most one request to Core. The external-resizer handles [retries][requeue]
and [PV and PVC updates][status]. Accept only `mutable_parameters.repl`,
a positive decimal integer in the [API range][rest]. At [creation][create],
VAC `repl` overrides StorageClass `repl`. Preserve defaults without a VAC.

| Outcome | CSI response |
| --- | --- |
| Verified success or verified no-op | `OK` |
| Missing, unsupported or invalid parameters | `INVALID_ARGUMENT` before mutation |
| Missing volume or unsupported feature | `NOT_FOUND` or `UNIMPLEMENTED`, respectively |
| Conflicting operation | `ABORTED` |
| Admission blocked or safe rollback complete | `FAILED_PRECONDITION` with the reason and committed count |
| Deadline expired or Core unreachable | `DEADLINE_EXCEEDED` or `UNAVAILABLE`, respectively |

Reserve `INVALID_ARGUMENT` for invalid input. A rebuild failure must never
be reported as [`Infeasible`][errors].

### Risks and Mitigations

- A [resizer restart][resizer-restart] can replay a timed-out scale-down
  after the owner selects a higher count. Verify Core health and PVC status
  before relying on redundancy. Use admission policy to restrict scale-down.
- Repeated rebuilds consume capacity and bandwidth. Honor rebuild limits
  and expose failure reasons.

### Open Questions

- Should Core expose a new endpoint or extend the existing PUT while
  preserving legacy behavior?
- When can [unpublished volumes][offline] or reductions with snapshots be
  supported safely?

## Graduation Criteria

**Provisional → Implementable**

- Maintainers agree on the replica scaling API, atomicity and
  recovery semantics.
- Open design questions are resolved.

**Implementable → Implemented**

- Atomic replica scaling is implemented in Core and exposed
  through CSI ControllerModifyVolume.
- End-to-end tests cover scale-up, scale-down, idempotency and
  failure recovery.
- Required CSI sidecar and RBAC changes are merged.
- User documentation includes VAC examples and supported
  volume states.

## Implementation History

- 2026-12-15 — [#4380][issue] followed [mayastor#2103][previous].
- 2026-12-16 — Defined atomic scaling and recovery using the native VAC workflow.

## Drawbacks

Rebuilds may outlast a CSI call. Temporary copies consume space until
cleanup or recovery finishes.

## Alternatives

Looping over [single-step changes][steps] can commit an intermediate count.
Committing the target before rebuild would overstate protection.

## Testing

Run 1 → 3 → 1 under writes. Verify checksums, volume identity, capacity and
unaffected sibling PVCs. Check the committed count and actual replica membership.

- **Retries.** Request 3 twice during rebuild, then request 1. Verify that the
  duplicate joins and the conflict returns `ABORTED`. Lose the success reply
  and retry after restart. Verify no extra rebuild or intermediate commit.
- **Recovery.** Fail the second rebuild, retry during rollback, then retry
  after recovery. Lose a commit reply and verify forward progress. Delay
  writes or removals across failover. Fail the survivor during the last
  detach and verify that the only current copy remains safe.
- **Lifecycle.** Unpublish during scaling, then republish or delete. Verify
  safe resumption or cleanup without requiring republish.
- **VAC.** Clear an invalid first VAC and restore a previously applied class.
  Change the target during a timeout, restart the resizer and interrupt
  PV/PVC updates. Verify that a retry of the old target cannot create
  overlapping changes. Confirm the final explicit target in Core and the PVC.
- **Compatibility.** Verify placement, snapshot restrictions, creation
  defaults, VAC precedence and rejection of unsupported configurations.
- **Workloads.** Compare read throughput, latency and pool usage at one
  and three replicas under the same read policy.

[issue]: https://github.com/openebs/openebs/issues/4380
[vac]: https://kubernetes.io/docs/concepts/storage/volume-attributes-classes/
[rest]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/rest/openapi-specs/v0_api_spec.yaml#L1975-L1999
[validation]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/volume/specs.rs#L1173-L1203
[caps]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/csi-driver/src/bin/controller/controller.rs#L923-L935
[stub]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/csi-driver/src/bin/controller/controller.rs#L1202-L1207
[reads]: https://github.com/openebs/mayastor/blob/34ea4a749722fbe9b96b9262c546575f0108ee3e/io-engine/src/bdev/nexus/nexus_channel.rs#L218-L251
[resizer]: https://github.com/kubernetes-csi/external-resizer/blob/v2.0.0/README.md#L30
[provisioner]: https://github.com/kubernetes-csi/external-provisioner/blob/v6.0.0/README.md#L32
[images]: https://github.com/openebs/mayastor-extensions/blob/319e2b89fa812462d401bea3315c8ea8c17561b2/chart/values.yaml#L514-L528
[rbac]: https://github.com/openebs/mayastor-extensions/blob/319e2b89fa812462d401bea3315c8ea8c17561b2/chart/templates/mayastor/rbac/rbac.yaml#L48-L73
[watcher]: https://github.com/openebs/mayastor-extensions/blob/319e2b89fa812462d401bea3315c8ea8c17561b2/chart/templates/mayastor/agents/core/agent-core-deployment.yaml#L81-L82
[pvc-cancel]: https://github.com/kubernetes/kubernetes/blob/v1.34.0/staging/src/k8s.io/api/core/v1/types.go#L613-L625
[retry]: https://github.com/kubernetes-csi/external-resizer/blob/v2.0.0/pkg/modifycontroller/modify_volume.go#L56-L109
[vac-validation]: https://github.com/kubernetes/kubernetes/blob/v1.34.0/pkg/apis/core/validation/validation.go#L2526-L2539
[cleanup]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/volume/operations_helper.rs#L427-L459
[affinity]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/controller/scheduling/volume.rs#L483-L549
[timeouts]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/controller/registry.rs#L529-L572
[volume-loop]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/controller/reconciler/volume/mod.rs#L24-L48
[health]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/volume/registry.rs#L129-L177
[self-heal]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/controller/reconciler/volume/hot_spare.rs#L51-L75
[modify]: https://github.com/container-storage-interface/spec/blob/v1.12.0/spec.md#L1670-L1711
[requeue]: https://github.com/kubernetes-csi/external-resizer/blob/v2.0.0/pkg/modifycontroller/controller.go#L244-L258
[status]: https://github.com/kubernetes-csi/external-resizer/blob/v2.0.0/pkg/modifycontroller/modify_status.go#L83-L109
[create]: https://github.com/container-storage-interface/spec/blob/v1.12.0/spec.md#L777-L782
[errors]: https://github.com/kubernetes-csi/external-resizer/blob/v2.0.0/pkg/modifycontroller/modify_volume.go#L165-L185
[resizer-restart]: https://github.com/kubernetes-csi/external-resizer/blob/v2.0.0/pkg/modifycontroller/controller.go#L131-L146
[offline]: https://github.com/openebs/openebs/blob/develop/designs/replicated-pv/mayastor/offline-volume-rebuild.md
[previous]: https://github.com/openebs/mayastor/issues/2103
[steps]: https://github.com/openebs/mayastor-control-plane/blob/7bd8b63b39aa02228f8e579d0452e6e9ae57a8e4/control-plane/agents/src/bin/core/volume/operations_helper.rs#L364-L459
