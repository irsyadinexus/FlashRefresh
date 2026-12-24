#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::BTreeSet;

use serde::Deserialize;

use crate::devices::DeviceError;
use crate::model::{DeviceInfo, VolumeInfo};

#[derive(Debug, Deserialize)]
struct LsblkOutput {
    #[serde(default)]
    blockdevices: Vec<LsblkNode>,
}

#[derive(Debug, Deserialize)]
struct LsblkNode {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    fstype: Option<String>,
    #[serde(default)]
    mountpoints: Option<Vec<Option<String>>>,
    #[serde(default)]
    mountpoint: Option<String>,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    start: Option<u64>,
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    ro: Option<bool>,
    #[serde(default)]
    rm: Option<bool>,
    #[serde(default)]
    tran: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    rota: Option<bool>,
    #[serde(rename = "log-sec", alias = "log_sec", default)]
    log_sec: Option<u32>,
    #[serde(default)]
    children: Vec<LsblkNode>,
}

fn clean(value: Option<&str>) -> String {
    value.unwrap_or("").trim().to_string()
}

fn node_mount_points(node: &LsblkNode) -> Vec<String> {
    let mut points = Vec::new();
    if let Some(list) = &node.mountpoints {
        for point in list.iter().flatten() {
            let point = point.trim();
            if !point.is_empty() && !points.iter().any(|existing| existing == point) {
                points.push(point.to_string());
            }
        }
    }
    if let Some(point) = &node.mountpoint {
        let point = point.trim();
        if !point.is_empty() && !points.iter().any(|existing| existing == point) {
            points.push(point.to_string());
        }
    }
    points
}

fn node_path(node: &LsblkNode) -> String {
    node.path
        .as_deref()
        .map(str::trim)
        .filter(|path| !path.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("/dev/{}", node.name))
}

fn is_virtual_name(name: &str) -> bool {
    const VIRTUAL_PREFIXES: [&str; 11] = [
        "loop", "ram", "zram", "dm-", "md", "nbd", "sr", "fd", "mtdblock", "rbd", "drbd",
    ];
    VIRTUAL_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

fn is_critical_mount(mount_point: &str) -> bool {
    matches!(
        mount_point,
        "/" | "/boot" | "/usr" | "/etc" | "/var" | "/run/live" | "/cdrom"
    ) || mount_point.starts_with("/boot/")
        || mount_point.starts_with("/usr/")
        || mount_point.starts_with("/var/")
        || mount_point.starts_with("/run/live/")
        || mount_point.starts_with("/lib/live/")
}

fn subtree_mount_points(node: &LsblkNode, out: &mut Vec<String>) {
    out.extend(node_mount_points(node));
    for child in &node.children {
        subtree_mount_points(child, out);
    }
}

fn subtree_has_swap(node: &LsblkNode) -> bool {
    node_mount_points(node)
        .iter()
        .any(|point| point.eq_ignore_ascii_case("[SWAP]"))
        || node.children.iter().any(subtree_has_swap)
}

fn is_eligible_disk(node: &LsblkNode) -> bool {
    if node.kind.as_deref() != Some("disk") || node.name.is_empty() || is_virtual_name(&node.name) {
        return false;
    }
    if node.ro == Some(true) {
        return false;
    }
    // eMMC presents as mmcblk with rm=0; real SD cards are removable.
    if node.name.starts_with("mmcblk") && node.rm != Some(true) {
        return false;
    }

    let size = node.size.unwrap_or(0);
    if size == 0 {
        return false;
    }

    let usb = node
        .tran
        .as_deref()
        .is_some_and(|transport| transport.eq_ignore_ascii_case("usb"));
    let removable = node.rm == Some(true);
    let usb_non_rotational = usb && node.rota == Some(false);

    if !(removable || usb_non_rotational) {
        return false;
    }
    if subtree_has_swap(node) {
        return false;
    }

    let mut mounts = Vec::new();
    subtree_mount_points(node, &mut mounts);
    !mounts.iter().any(|point| is_critical_mount(point))
}

fn make_volume(node: &LsblkNode) -> VolumeInfo {
    VolumeInfo {
        device: node_path(node),
        label: clean(node.label.as_deref()),
        file_system: clean(node.fstype.as_deref()),
        mount_points: node_mount_points(node),
        lock_paths: Vec::new(),
        offset_bytes: node.start.unwrap_or(0).saturating_mul(512),
        size_bytes: node.size.unwrap_or(0),
    }
}

fn collect_volumes(node: &LsblkNode, out: &mut Vec<VolumeInfo>) {
    for child in &node.children {
        let is_partition = child.kind.as_deref() == Some("part");
        let has_volume_fields =
            child.fstype.is_some() || child.label.is_some() || !node_mount_points(child).is_empty();
        if is_partition || has_volume_fields {
            out.push(make_volume(child));
        }
        collect_volumes(child, out);
    }
}

fn build_device(node: &LsblkNode) -> DeviceInfo {
    let name = node.name.trim();
    let usb = node
        .tran
        .as_deref()
        .is_some_and(|transport| transport.eq_ignore_ascii_case("usb"));
    let bus = if usb {
        "USB"
    } else if name.starts_with("mmcblk") {
        "SD/MMC"
    } else if node.rm == Some(true) {
        "Removable"
    } else {
        "USB"
    };

    let model = node
        .model
        .as_deref()
        .unwrap_or("")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let display_name = if model.is_empty() {
        name.to_string()
    } else {
        model
    };

    let mut volumes = Vec::new();
    collect_volumes(node, &mut volumes);
    if node.children.is_empty()
        && (node.fstype.is_some() || node.label.is_some() || !node_mount_points(node).is_empty())
    {
        volumes.push(make_volume(node));
    }

    DeviceInfo {
        id: name.to_string(),
        name: display_name,
        bus: bus.to_string(),
        size_bytes: node.size.unwrap_or(0),
        sector_size: node
            .log_sec
            .filter(|sector| *sector > 0 && sector.is_power_of_two())
            .unwrap_or(512),
        raw_path: node_path(node),
        volumes,
    }
}

/// Parse `lsblk --json --bytes` output into refresh-eligible devices.
///
/// Only whole disks on removable media or non-rotational USB transport are
/// returned. Internal disks, eMMC, read-only devices, active swap holders,
/// virtual block devices, and anything carrying a critical system mount are
/// excluded.
pub fn parse_lsblk_json(json: &str) -> Result<Vec<DeviceInfo>, DeviceError> {
    let output: LsblkOutput = serde_json::from_str(json)
        .map_err(|error| DeviceError::Enumeration(format!("invalid lsblk JSON: {error}")))?;
    Ok(output
        .blockdevices
        .iter()
        .filter(|node| is_eligible_disk(node))
        .map(build_device)
        .collect())
}

/// Deduplicate and order mount points deepest-first for safe unmounting.
fn unmount_order(device: &DeviceInfo) -> Vec<String> {
    let mut points: BTreeSet<String> = BTreeSet::new();
    for volume in &device.volumes {
        for point in &volume.mount_points {
            let trimmed = point.trim();
            if !trimmed.is_empty() {
                points.insert(trimmed.to_string());
            }
        }
    }
    let mut points: Vec<String> = points.into_iter().collect();
    points.sort_by(|a, b| {
        b.matches('/')
            .count()
            .cmp(&a.matches('/').count())
            .then_with(|| b.len().cmp(&a.len()))
    });
    points
}

#[cfg(target_os = "linux")]
mod platform {
    use std::ffi::CString;
    use std::io;
    use std::os::fd::RawFd;
    use std::process::Command;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::raw::{BlockIo, PreparedDevice};

    // _IO(0x12, 97) from <linux/fs.h>; libc does not export BLKFLSBUF.
    const BLKFLSBUF: libc::c_ulong = 0x1261;

    const LSBLK_COLUMNS: &str =
        "NAME,PATH,LABEL,FSTYPE,MOUNTPOINTS,SIZE,START,TYPE,RO,RM,TRAN,MODEL,SERIAL,ROTA,LOG-SEC";

    pub(super) fn run_lsblk() -> Result<String, DeviceError> {
        let output = Command::new("lsblk")
            .args(["--json", "--bytes", "--output", LSBLK_COLUMNS])
            .output()
            .map_err(|error| DeviceError::Enumeration(format!("could not run lsblk: {error}")))?;
        if !output.status.success() {
            return Err(DeviceError::Enumeration(crate::devices::command_failure(
                "lsblk", &output,
            )));
        }
        String::from_utf8(output.stdout).map_err(|error| {
            DeviceError::Enumeration(format!("lsblk output is not UTF-8: {error}"))
        })
    }

    fn permission_denied() -> DeviceError {
        DeviceError::PermissionDenied(
            "root privileges are required to unmount filesystems and open raw block devices; run with sudo"
                .to_string(),
        )
    }

    fn map_open_error(error: io::Error, path: &str) -> DeviceError {
        match error.raw_os_error() {
            Some(libc::EACCES) | Some(libc::EPERM) => permission_denied(),
            Some(libc::EBUSY) => DeviceError::Busy(format!(
                "{path} is still in use after unmounting (close programs using it and try again)"
            )),
            Some(libc::ENOENT) => {
                DeviceError::DeviceChanged(format!("{path} disappeared; reconnect the device"))
            }
            _ => DeviceError::Prepare(format!("cannot open {path}: {error}")),
        }
    }

    fn unmount_mount_point(mount_point: &str) -> Result<(), DeviceError> {
        let c_path = CString::new(mount_point)
            .map_err(|_| DeviceError::Prepare(format!("invalid mount point: {mount_point}")))?;
        // SAFETY: c_path is a valid NUL-terminated path. Flags are zero: a
        // normal synchronous unmount, never MNT_DETACH / MNT_FORCE.
        let result = unsafe { libc::umount2(c_path.as_ptr(), 0) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINVAL) => Ok(()), // already unmounted
            Some(libc::EBUSY) => Err(DeviceError::Busy(format!(
                "cannot unmount {mount_point}: a filesystem is still in use (close programs using it)"
            ))),
            Some(libc::EACCES) | Some(libc::EPERM) => Err(permission_denied()),
            _ => Err(DeviceError::Prepare(format!(
                "cannot unmount {mount_point}: {error}"
            ))),
        }
    }

    struct FdGuard(RawFd);

    impl FdGuard {
        fn into_raw(self) -> RawFd {
            let fd = self.0;
            std::mem::forget(self);
            fd
        }
    }

    impl Drop for FdGuard {
        fn drop(&mut self) {
            // SAFETY: self owns the descriptor.
            unsafe {
                libc::close(self.0);
            }
        }
    }

    struct LinuxRawDisk {
        fd: RawFd,
        size: u64,
        sector_size: u32,
    }

    impl Drop for LinuxRawDisk {
        fn drop(&mut self) {
            // SAFETY: self owns the descriptor.
            unsafe {
                libc::close(self.fd);
            }
        }
    }

    fn pread_once(fd: RawFd, ptr: *mut u8, len: usize, offset: i64) -> io::Result<usize> {
        loop {
            // SAFETY: ptr is valid for `len` writable bytes for this call.
            let count = unsafe { libc::pread(fd, ptr.cast(), len, offset as libc::off_t) };
            if count >= 0 {
                return Ok(count as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    fn pwrite_once(fd: RawFd, ptr: *const u8, len: usize, offset: i64) -> io::Result<usize> {
        loop {
            // SAFETY: ptr is valid for `len` readable bytes for this call.
            let count = unsafe { libc::pwrite(fd, ptr.cast(), len, offset as libc::off_t) };
            if count >= 0 {
                return Ok(count as usize);
            }
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    impl BlockIo for LinuxRawDisk {
        fn size(&self) -> u64 {
            self.size
        }

        fn sector_size(&self) -> u32 {
            self.sector_size
        }

        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            let mut done = 0_usize;
            while done < buf.len() {
                let position = offset
                    .checked_add(done as u64)
                    .and_then(|value| i64::try_from(value).ok())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "offset too large")
                    })?;
                let count = pread_once(
                    self.fd,
                    // SAFETY: done <= buf.len(), so this stays in bounds.
                    unsafe { buf.as_mut_ptr().add(done) },
                    buf.len() - done,
                    position,
                )?;
                if count == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "device returned 0 bytes before end of chunk",
                    ));
                }
                done += count;
            }
            Ok(())
        }

        fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
            let mut done = 0_usize;
            while done < buf.len() {
                let position = offset
                    .checked_add(done as u64)
                    .and_then(|value| i64::try_from(value).ok())
                    .ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidInput, "offset too large")
                    })?;
                let count = pwrite_once(
                    self.fd,
                    // SAFETY: done <= buf.len(), so this stays in bounds.
                    unsafe { buf.as_ptr().add(done) },
                    buf.len() - done,
                    position,
                )?;
                if count == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "device accepted 0 bytes while writing",
                    ));
                }
                done += count;
            }
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            loop {
                // SAFETY: fd is a valid open block-device descriptor.
                let result = unsafe { libc::fsync(self.fd) };
                if result == 0 {
                    return Ok(());
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }

        fn invalidate_cache(&mut self) -> io::Result<()> {
            // SAFETY: BLKFLSBUF takes no argument and fd is an open block device.
            let result = unsafe { libc::ioctl(self.fd, BLKFLSBUF, 0) };
            if result == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }

    fn open_raw(device: &DeviceInfo) -> Result<LinuxRawDisk, DeviceError> {
        let c_path = CString::new(device.raw_path.as_str())
            .map_err(|_| DeviceError::Prepare("invalid device path".to_string()))?;
        let flags = libc::O_RDWR | libc::O_EXCL | libc::O_DIRECT | libc::O_NOCTTY | libc::O_CLOEXEC;

        let mut last_error = None;
        let mut opened = None;
        for attempt in 0..10 {
            // SAFETY: c_path is a valid NUL-terminated path and flags are valid.
            let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
            if fd >= 0 {
                opened = Some(fd);
                break;
            }
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EBUSY) && attempt < 9 {
                last_error = Some(error);
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            return Err(map_open_error(error, &device.raw_path));
        }
        let fd = match opened {
            Some(fd) => FdGuard(fd),
            None => {
                return Err(map_open_error(
                    last_error.unwrap_or_else(|| io::Error::other("open failed")),
                    &device.raw_path,
                ));
            }
        };

        // SAFETY: fd is valid; SEEK_END on a block device yields its size.
        let raw_size = unsafe { libc::lseek(fd.0, 0, libc::SEEK_END) };
        if raw_size < 0 {
            return Err(DeviceError::Prepare(format!(
                "cannot determine size of {}: {}",
                device.raw_path,
                io::Error::last_os_error()
            )));
        }
        if raw_size as u64 != device.size_bytes {
            return Err(DeviceError::DeviceChanged(format!(
                "{} reports {} bytes but the selected device was {} bytes; reconnect and rescan",
                device.raw_path, raw_size, device.size_bytes
            )));
        }

        let mut sector: libc::c_uint = 0;
        // SAFETY: BLKSSZGET writes a c_uint into the provided pointer.
        let ioctl_result = unsafe { libc::ioctl(fd.0, libc::BLKSSZGET as _, &mut sector) };
        let sector_size = if ioctl_result == 0 && sector > 0 && sector.is_power_of_two() {
            sector
        } else {
            device.sector_size
        };

        Ok(LinuxRawDisk {
            fd: fd.into_raw(),
            size: device.size_bytes,
            sector_size,
        })
    }

    pub fn prepare(device: &DeviceInfo) -> Result<PreparedDevice, DeviceError> {
        if !crate::devices::is_elevated() {
            return Err(permission_denied());
        }

        let fresh = enumerate()?;
        let current = fresh
            .iter()
            .find(|candidate| candidate.id == device.id)
            .ok_or_else(|| {
                DeviceError::DeviceChanged(format!(
                    "{} is disconnected or is no longer an eligible removable device",
                    device.raw_path
                ))
            })?;
        if current.size_bytes != device.size_bytes || current.raw_path != device.raw_path {
            return Err(DeviceError::DeviceChanged(
                "device capacity or path changed; reconnect and rescan".to_string(),
            ));
        }

        for mount_point in unmount_order(current) {
            unmount_mount_point(&mount_point)?;
        }

        let raw = open_raw(current)?;
        Ok(PreparedDevice::new(
            Box::new(raw),
            Box::new(|| {
                vec![
                    "The device was left safely unmounted. Unplug and reconnect it before accessing files."
                        .to_string(),
                ]
            }),
        ))
    }

    pub fn enumerate() -> Result<Vec<DeviceInfo>, DeviceError> {
        parse_lsblk_json(&run_lsblk()?)
    }
}

#[cfg(target_os = "linux")]
pub use platform::{enumerate, prepare};

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
      "blockdevices": [
        {"name":"nvme0n1","path":"/dev/nvme0n1","label":null,"fstype":null,"mountpoints":[null],"size":512110190592,"type":"disk","ro":false,"rm":false,"tran":"nvme","model":"Samsung SSD","rota":false,"log-sec":512,
          "children":[{"name":"nvme0n1p2","path":"/dev/nvme0n1p2","label":"root","fstype":"ext4","mountpoints":["/"],"size":500000000000,"type":"part","ro":false,"rm":false,"rota":false,"log-sec":512}]},
        {"name":"sda","path":"/dev/sda","label":null,"fstype":null,"mountpoints":[null],"size":1000204886016,"type":"disk","ro":false,"rm":false,"tran":"sata","model":"SATA HDD","rota":true,"log-sec":512},
        {"name":"mmcblk0","path":"/dev/mmcblk0","label":null,"fstype":null,"mountpoints":[null],"size":31268536320,"type":"disk","ro":false,"rm":false,"tran":null,"model":"eMMC","rota":false,"log-sec":512},
        {"name":"sdb","path":"/dev/sdb","label":null,"fstype":null,"mountpoints":[null],"size":62239277056,"type":"disk","ro":false,"rm":true,"tran":"usb","model":"Generic   STORAGE DEVICE","rota":false,"log-sec":512,
          "children":[{"name":"sdb1","path":"/dev/sdb1","label":"USB DISK","fstype":"exfat","mountpoints":["/media/user/USB DISK"],"size":62238228480,"start":2048,"type":"part","ro":false,"rm":true,"tran":"usb","rota":false,"log-sec":512}]},
        {"name":"mmcblk1","path":"/dev/mmcblk1","label":null,"fstype":null,"mountpoints":[null],"size":31914983424,"type":"disk","ro":false,"rm":true,"tran":null,"model":"SD Card","rota":false,"log-sec":512,
          "children":[{"name":"mmcblk1p1","path":"/dev/mmcblk1p1","label":"DCIM","fstype":"vfat","mountpoints":["/media/user/DCIM"],"size":31913902080,"type":"part","ro":false,"rm":true,"rota":false,"log-sec":512}]},
        {"name":"sdc","path":"/dev/sdc","label":null,"fstype":null,"mountpoints":[null],"size":2000398934016,"type":"disk","ro":false,"rm":false,"tran":"usb","model":"USB HDD","rota":true,"log-sec":512},
        {"name":"sdd","path":"/dev/sdd","label":null,"fstype":null,"mountpoints":[null],"size":256060514304,"type":"disk","ro":false,"rm":false,"tran":"usb","model":"Portable USB SSD","rota":false,"log-sec":4096},
        {"name":"sde","path":"/dev/sde","label":null,"fstype":null,"mountpoints":[null],"size":31138512896,"type":"disk","ro":false,"rm":true,"tran":"usb","model":"Live USB","rota":false,"log-sec":512,
          "children":[{"name":"sde1","path":"/dev/sde1","label":"LIVE","fstype":"vfat","mountpoints":["/run/live/medium"],"size":31138512896,"type":"part","ro":false,"rm":true,"rota":false,"log-sec":512}]},
        {"name":"sdf","path":"/dev/sdf","label":null,"fstype":null,"mountpoints":[null],"size":16000000000,"type":"disk","ro":false,"rm":true,"tran":"usb","model":"Swap Stick","rota":false,"log-sec":512,
          "children":[{"name":"sdf1","path":"/dev/sdf1","label":null,"fstype":"swap","mountpoints":["[SWAP]"],"size":16000000000,"type":"part","ro":false,"rm":true,"rota":false,"log-sec":512}]},
        {"name":"sdg","path":"/dev/sdg","label":null,"fstype":null,"mountpoints":[null],"size":8000000000,"type":"disk","ro":true,"rm":true,"tran":"usb","model":"Read Only","rota":false,"log-sec":512},
        {"name":"loop0","path":"/dev/loop0","label":null,"fstype":"squashfs","mountpoints":["/snap/core"],"size":100000000,"type":"loop","ro":true,"rm":false,"tran":null,"rota":false,"log-sec":512},
        {"name":"zram0","path":"/dev/zram0","label":null,"fstype":"swap","mountpoints":["[SWAP]"],"size":2000000000,"type":"disk","ro":false,"rm":false,"tran":null,"rota":false,"log-sec":4096},
        {"name":"srh","path":"/dev/srh","label":null,"fstype":null,"mountpoints":null,"size":0,"type":"disk","ro":false,"rm":true,"tran":"usb","model":"Empty Reader","rota":false,"log-sec":512}
      ]
    }"#;

    #[test]
    fn filters_to_removable_and_usb_non_rotational_whole_disks() {
        let devices = parse_lsblk_json(FIXTURE).unwrap();
        let ids: Vec<&str> = devices.iter().map(|device| device.id.as_str()).collect();
        assert_eq!(ids, vec!["sdb", "mmcblk1", "sdd"]);
    }

    #[test]
    fn extracts_usb_flash_metadata_and_volume_mounts() {
        let devices = parse_lsblk_json(FIXTURE).unwrap();
        let usb = &devices[0];
        assert_eq!(usb.name, "Generic STORAGE DEVICE");
        assert_eq!(usb.bus, "USB");
        assert_eq!(usb.size_bytes, 62_239_277_056);
        assert_eq!(usb.sector_size, 512);
        assert_eq!(usb.raw_path, "/dev/sdb");
        assert_eq!(usb.volumes.len(), 1);
        let volume = &usb.volumes[0];
        assert_eq!(volume.device, "/dev/sdb1");
        assert_eq!(volume.label, "USB DISK");
        assert_eq!(volume.file_system, "exfat");
        assert_eq!(volume.mount_points, vec!["/media/user/USB DISK"]);
        assert_eq!(volume.offset_bytes, 1_048_576);
        assert_eq!(volume.size_bytes, 62_238_228_480);
        assert!(volume.is_mounted());
    }

    #[test]
    fn extracts_sd_card_and_non_rotational_usb_ssd() {
        let devices = parse_lsblk_json(FIXTURE).unwrap();
        let sd = devices
            .iter()
            .find(|device| device.id == "mmcblk1")
            .unwrap();
        assert_eq!(sd.bus, "SD/MMC");
        assert_eq!(sd.volumes[0].device, "/dev/mmcblk1p1");
        assert_eq!(sd.volumes[0].mount_points, vec!["/media/user/DCIM"]);

        let ssd = devices.iter().find(|device| device.id == "sdd").unwrap();
        assert_eq!(ssd.sector_size, 4096);
        assert!(ssd.volumes.is_empty());
    }

    #[test]
    fn handles_superfloppy_and_legacy_mountpoint_field() {
        let json = r#"{
          "blockdevices": [
            {"name":"sdb","path":"/dev/sdb","label":"PHOTOS","fstype":"vfat","mountpoints":null,"mountpoint":"/media/photos","size":4096,"type":"disk","ro":false,"rm":true,"tran":"usb","model":null,"rota":false,"log-sec":512}
          ]
        }"#;
        let devices = parse_lsblk_json(json).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name, "sdb");
        assert_eq!(devices[0].volumes.len(), 1);
        assert_eq!(devices[0].volumes[0].device, "/dev/sdb");
        assert_eq!(devices[0].volumes[0].mount_points, vec!["/media/photos"]);
    }

    #[test]
    fn rejects_malformed_json() {
        let error = parse_lsblk_json("{not json").unwrap_err();
        assert!(
            matches!(error, DeviceError::Enumeration(message) if message.contains("invalid lsblk JSON"))
        );
    }

    #[test]
    fn unmount_order_is_deepest_first_and_deduplicated() {
        let device = DeviceInfo {
            id: "sdb".into(),
            name: "USB".into(),
            bus: "USB".into(),
            size_bytes: 4096,
            sector_size: 512,
            raw_path: "/dev/sdb".into(),
            volumes: vec![
                VolumeInfo {
                    device: "/dev/sdb1".into(),
                    label: String::new(),
                    file_system: "ext4".into(),
                    mount_points: vec!["/media/u/disk/nested".into(), "/media/u/disk".into()],
                    lock_paths: Vec::new(),
                    offset_bytes: 0,
                    size_bytes: 0,
                },
                VolumeInfo {
                    device: "/dev/sdb2".into(),
                    label: String::new(),
                    file_system: "ext4".into(),
                    mount_points: vec!["/media/u/disk".into()],
                    lock_paths: Vec::new(),
                    offset_bytes: 0,
                    size_bytes: 0,
                },
            ],
        };
        assert_eq!(
            unmount_order(&device),
            vec!["/media/u/disk/nested", "/media/u/disk"]
        );
    }
}
