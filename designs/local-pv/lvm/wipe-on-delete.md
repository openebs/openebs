---
oep-number: OEP 4393
title: Clear the data of a LocalPV-LVM volume on delete
authors:
  - "@imusmanmalik"
owners:
  - "@tiagolobocastro"
  - "@abhilashshetty04"
editor: TBD
creation-date: 2026-12-28
last-updated: 2026-12-28
status: provisional
---

# Clear the data of a LocalPV-LVM volume on delete

## Table of Contents

* [Table of Contents](#table-of-contents)
* [Summary](#summary)
* [Motivation](#motivation)
    * [Goals](#goals)
    * [Non-Goals](#non-goals)
* [Proposal](#proposal)
    * [User Stories](#user-stories)
      * [Story 1](#story-1)
      * [Story 2](#story-2)
    * [Implementation Details/Notes/Constraints](#implementation-detailsnotesconstraints)
    * [Risks and Mitigations](#risks-and-mitigations)
* [Graduation Criteria](#graduation-criteria)
* [Implementation History](#implementation-history)
* [Drawbacks](#drawbacks)
* [Alternatives](#alternatives)
* [Testing](#testing)

## Summary

When LocalPV-LVM deletes a thick volume, it runs `wipefs` and `lvremove`. `wipefs` erases the filesystem signature only, so the data blocks stay on the physical volume. A volume that is created later on the same extents can read those blocks through a `volumeMode: Block` claim. On a cluster that several teams share, one team can read the old data of another team.

This proposal adds an optional `wipeOnDelete` parameter. A cluster administrator sets it in the StorageClass for new volumes, or in a VolumeAttributesClass for existing volumes. The driver then clears the blocks of the volume when it deletes it. The default does not change, so current users see no difference in behaviour or in delete time.

## Motivation

LVM does not clear the extents of a logical volume on `lvremove`, and `lvcreate` zeroes only the first 4 KiB of a new volume. A filesystem claim hides the old blocks, because `mkfs` runs first and the filesystem returns only what was written through it. A raw block claim has no such layer. The documentation now states this behaviour (lvm-localpv PR 572), but an administrator has no supported way to prevent it. The only option today is a manual wipe before each delete.

### Goals

- An administrator can make the driver clear a thick volume and its thick snapshots on delete.
- The administrator selects the method, because the correct method depends on the device.
- The setting can be applied to volumes that already exist.
- The default behaviour and the default delete time stay as they are.

### Non-Goals

- Secure erase that resists forensic recovery from the device.
- Clearing a volume when it is created.
- Encryption of volumes.
- Changes to LocalPV-ZFS or LocalPV-Hostpath.

## Proposal

A new parameter `wipeOnDelete` with three values.

- `none` is the default. The driver does not clear the blocks.
- `discard` makes `lvremove` discard the extents of the volume. It is fast. It clears the data only on devices that return zeroes after a discard.
- `zero` makes the driver zero the volume with `blkdiscard -z` before `lvremove`. It works on every device. On a device without write-zeroes support it takes as long as one full write of the volume.

The parameter is accepted in two places.

```yaml
apiVersion: storage.k8s.io/v1
kind: StorageClass
metadata:
  name: openebs-lvm
provisioner: local.csi.openebs.io
parameters:
  storage: "lvm"
  volgroup: "lvmvg"
  wipeOnDelete: "zero"
```

```yaml
apiVersion: storage.k8s.io/v1
kind: VolumeAttributesClass
metadata:
  name: openebs-lvm-zero
driverName: local.csi.openebs.io
parameters:
  wipeOnDelete: "zero"
```

The StorageClass value applies to volumes created after it is set. The VolumeAttributesClass value overrides it for one volume and can be set on a volume that already exists.

### User Stories

#### Story 1

A platform team runs one cluster for several product teams, and some workloads use raw block volumes. The platform team sets `wipeOnDelete: "discard"` in the StorageClass, because the nodes have NVMe devices that return zeroes after a discard. A deleted volume of one team is not readable from a new volume of another team.

#### Story 2

An administrator has volumes that were created before the parameter existed, on disks where a discard does not clear the data. The administrator creates a VolumeAttributesClass with `wipeOnDelete: "zero"` and sets its name in `volumeAttributesClassName` of the claims. Those volumes are zeroed when they are deleted.

### Implementation Details/Notes/Constraints

- `LVMVolume` and `LVMSnapshot` get an optional `spec.wipeOnDelete` field. The controller copies the value from the StorageClass parameters at create time. A snapshot takes the value of its origin volume.
- `ControllerModifyVolume` accepts `wipeOnDelete` from a VolumeAttributesClass and updates the field.
- For `discard`, the node agent adds `--config devices/issue_discards=1` to `lvremove`. The driver image has its own LVM configuration, so the host setting does not apply.
- For `zero`, the node agent runs `blkdiscard -z` on the device before `lvremove`. `blkdiscard` opens the device exclusively, so a volume that is still in use is not zeroed and the delete is retried.
- A thick snapshot holds old blocks of its origin in its own extents. With `zero`, the driver zeroes those extents when the snapshot is deleted, and it refuses to delete a volume that still has snapshots, because `lvremove` would remove them without zeroing.
- Snapshot creation and the zeroing delete of the same origin are serialized.
- The parameter is rejected together with `thinProvision: "yes"`. A new thin volume reads zeroes for blocks that it did not write, so the problem in the summary does not apply to it.
- On a device without discard support, `lvremove` with `issue_discards=1` succeeds and the data stays. Delete does not fail.

### Risks and Mitigations

- `zero` is slow on devices without write-zeroes support, and it writes one full pass over the volume on flash. The parameter is opt-in, and the documentation states the cost and names `discard` as the value for flash that returns zeroes after a discard.
- A long zeroing holds one reconcile worker of the node agent. Open question for the owners. Options are to accept it, to limit the number of concurrent zeroing operations, or to leave `zero` out of the first release.
- `discard` does not clear the data on a device that does not return zeroes after a discard, or that has no discard support. The documentation states it. The driver can also log a warning and record an event when the physical volume reports no discard support.
- An administrator can expect `wipeOnDelete` to be a secure erase. The documentation and the Non-Goals say that it is not.

## Graduation Criteria

- The parameter is released with the default `none`, and delete time with the default is unchanged.
- BDD tests cover each value for a volume and for a thick snapshot.
- No regression reports on delete for one minor release.

## Implementation History

- 2026-12-22 Documentation of the behaviour, lvm-localpv PR 572.
- 2026-12-22 Implementation proposed, lvm-localpv PR 573.
- 2026-12-28 OEP created.

## Drawbacks

- One more StorageClass parameter to document and to support.
- With `zero`, delete time depends on the volume size and on the device.

## Alternatives

- Clear the volume at create time. Every new volume pays the cost, also when the extents were never used, and data stays on the device between delete and the next create.
- Use `lvcreate --zero y`. It zeroes only the first 4 KiB of the volume.
- VolumeAttributesClass only, with no StorageClass parameter. An administrator then has to set a class on every claim, and a claim without it is not cleared.
- Documentation only. The administrator has to wipe each volume by hand before delete.
- Discard for thin volumes. `blkdiscard` on a thin volume before `lvremove` returns its blocks to the physical volume, which a plain `lvremove` does not do. It can be added as `wipeOnDelete: "discard"` for thin volumes in this OEP or in a later one.

## Testing

- A thick volume with each value. Write a marker, delete the volume, create a new volume on the same extents, read the marker range through a block claim. Expect the marker for `none`, and zeroes for `zero`. Expect zeroes for `discard` on a device that returns zeroes after a discard.
- A thick snapshot with `zero`. Expect its extents to be zeroed on delete, and expect the delete of the origin to be refused while the snapshot exists.
- A VolumeAttributesClass on an existing volume. Expect the new value in `LVMVolume` and the matching behaviour on delete.
- `wipeOnDelete` together with `thinProvision: "yes"`. Expect the create request to be rejected.
- `discard` on a device without discard support. Expect the delete to succeed.
- `zero` on a volume that is still open. Expect the delete to be retried and the volume to stay.
