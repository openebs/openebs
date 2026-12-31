pub mod hostpath;
pub mod lvm;
pub mod zfs;

use byte_unit::Byte;
use k8s_openapi::api::core::v1::PersistentVolume;

/// Converts bytes into human-readable capacity unit.
pub(crate) fn adjust_bytes(bytes: u128) -> String {
    let byte = Byte::from(bytes);
    let adjusted_byte = byte.get_appropriate_unit(true);
    format!("{adjusted_byte:.2}")
}

/// Finds the PV of a volume managed by the given CSI driver.
/// This goes by the volume handle, because the PV of an imported volume can have any name.
pub(crate) fn find_pv<'a>(
    pvs: &'a [PersistentVolume],
    driver: &str,
    volume: &str,
) -> Option<&'a PersistentVolume> {
    pvs.iter().find(|pv| {
        pv.spec
            .as_ref()
            .and_then(|spec| spec.csi.as_ref())
            .is_some_and(|csi| csi.driver == driver && csi.volume_handle == volume)
    })
}

#[cfg(test)]
mod tests {
    use super::find_pv;
    use k8s_openapi::api::core::v1::PersistentVolume;
    use kube::ResourceExt;
    use serde_json::json;

    fn pv(name: &str, driver: &str, volume_handle: &str) -> PersistentVolume {
        serde_json::from_value(json!({
            "apiVersion": "v1",
            "kind": "PersistentVolume",
            "metadata": { "name": name },
            "spec": { "csi": { "driver": driver, "volumeHandle": volume_handle } }
        }))
        .unwrap()
    }

    #[test]
    fn finds_pv_by_volume_handle() {
        let pvs = [
            pv("pvc-1", "zfs.csi.openebs.io", "pvc-1"),
            pv("other-driver-pv", "local.csi.openebs.io", "fio-vol"),
            // The names used in the volume import guide of zfs-localpv.
            pv("fio-vol-pv", "zfs.csi.openebs.io", "fio-vol"),
        ];
        let find =
            |volume| find_pv(&pvs, "zfs.csi.openebs.io", volume).map(|pv| pv.name_unchecked());

        assert_eq!(find("pvc-1").as_deref(), Some("pvc-1"));
        assert_eq!(find("fio-vol").as_deref(), Some("fio-vol-pv"));
        assert_eq!(find("fio-vol-pv"), None);
    }
}
