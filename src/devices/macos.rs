#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use std::io::Cursor;

use plist::Dictionary;
use plist::Value;

use crate::devices::DeviceError;
use crate::model::{DeviceInfo, VolumeInfo};

fn parse_plist(bytes: &[u8]) -> Result<Value, DeviceError> {
    Value::from_reader(Cursor::new(bytes))
        .map_err(|error| DeviceError::Enumeration(format!("invalid diskutil plist: {error}")))
}

fn str_field<'a>(dict: &'a Dictionary, key: &str) -> Option<&'a str> {
    dict.get(key).and_then(Value::as_string)
}

fn bool_field(dict: &Dictionary, key: &str) -> Option<bool> {
    dict.get(key).and_then(Value::as_boolean)
}

fn u64_field(dict: &Dictionary, key: &str) -> Option<u64> {
    dict.get(key).and_then(|value| {
        value.as_unsigned_integer().or_else(|| {
            value
                .as_signed_integer()
                .and_then(|n| u64::try_from(n).ok())
        })
    })
}

fn clean(value: Option<&str>) -> String {
    value.unwrap_or("").trim().to_string()
}

/// Return the whole-disk identifier for a disk or partition identifier.
/// `disk4s1` -> `disk4`, `disk12s2s1` -> `disk12`.
pub fn whole_from_component(identifier: &str) -> Option<String> {
    let rest = identifier.strip_prefix("disk")?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 {
        return None;
    }
    Some(format!("disk{}", &rest[..digits]))
}

fn is_whole_disk_id(identifier: &str) -> bool {
    identifier
        .strip_prefix("disk")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()))
}

fn is_component_of(identifier: &str, whole_id: &str) -> bool {
    identifier
        .strip_prefix(whole_id)
        .and_then(|rest| rest.strip_prefix('s'))
        .is_some_and(|rest| rest.chars().next().is_some_and(|ch| ch.is_ascii_digit()))
}

fn list_dict_entries(list: &Value) -> Option<&Vec<Value>> {
    list.as_dictionary()?
        .get("AllDisksAndPartitions")?
        .as_array()
}

fn disk_entry<'a>(list: &'a Value, identifier: &str) -> Option<&'a Dictionary> {
    list_dict_entries(list)?
        .iter()
        .filter_map(Value::as_dictionary)
        .find(|entry| str_field(entry, "DeviceIdentifier") == Some(identifier))
}

fn push_unique(out: &mut Vec<String>, identifier: &str) {
    if !out.iter().any(|existing| existing == identifier) {
        out.push(identifier.to_string());
    }
}

/// Parse `diskutil list -plist` for whole-disk identifiers.
pub fn parse_whole_disks_plist(bytes: &[u8]) -> Result<Vec<String>, DeviceError> {
    let value = parse_plist(bytes)?;
    parse_whole_disks(&value)
}

fn parse_whole_disks(value: &Value) -> Result<Vec<String>, DeviceError> {
    let dict = value.as_dictionary().ok_or_else(|| {
        DeviceError::Enumeration("diskutil list plist is not a dictionary".to_string())
    })?;
    let mut ids = Vec::new();
    if let Some(whole) = dict.get("WholeDisks").and_then(Value::as_array) {
        for item in whole {
            if let Some(identifier) = item.as_string()
                && is_whole_disk_id(identifier)
            {
                push_unique(&mut ids, identifier);
            }
        }
        return Ok(ids);
    }
    if let Some(entries) = dict.get("AllDisksAndPartitions").and_then(Value::as_array) {
        for entry in entries.iter().filter_map(Value::as_dictionary) {
            if entry.get("APFSVolumes").is_some() {
                continue;
            }
            if let Some(identifier) = str_field(entry, "DeviceIdentifier")
                && is_whole_disk_id(identifier)
            {
                push_unique(&mut ids, identifier);
            }
        }
        return Ok(ids);
    }
    Err(DeviceError::Enumeration(
        "diskutil list plist has no WholeDisks or AllDisksAndPartitions".to_string(),
    ))
}

/// Partition identifiers that belong to `whole_id` in a `diskutil list -plist` value.
fn partition_ids_from_list(list: &Value, whole_id: &str) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(entry) = disk_entry(list, whole_id)
        && let Some(partitions) = entry.get("Partitions").and_then(Value::as_array)
    {
        for partition in partitions.iter().filter_map(Value::as_dictionary) {
            if let Some(identifier) = str_field(partition, "DeviceIdentifier")
                && is_component_of(identifier, whole_id)
            {
                push_unique(&mut ids, identifier);
            }
        }
    }
    ids
}

fn find_apfs_container_volumes<'a>(list: &'a Value, container_id: &str) -> Option<&'a Vec<Value>> {
    disk_entry(list, container_id)?
        .get("APFSVolumes")?
        .as_array()
}

fn volume_from_partition_info(identifier: &str, info: &Value) -> Option<VolumeInfo> {
    let dict = info.as_dictionary()?;
    let mount = clean(str_field(dict, "MountPoint"));
    let mount_points = if mount.is_empty() {
        Vec::new()
    } else {
        vec![mount]
    };
    let label = clean(str_field(dict, "VolumeName"));
    let file_system = [
        str_field(dict, "FilesystemUserVisible"),
        str_field(dict, "FilesystemType"),
        str_field(dict, "Content"),
    ]
    .into_iter()
    .map(|value| clean(value))
    .find(|value| !value.is_empty())
    .unwrap_or_default();
    Some(VolumeInfo {
        device: format!("/dev/{identifier}"),
        label,
        file_system,
        mount_points,
        lock_paths: Vec::new(),
    })
}

fn volume_from_apfs_entry(entry: &Dictionary) -> Option<VolumeInfo> {
    let identifier = str_field(entry, "DeviceIdentifier")?;
    if !identifier.starts_with("disk") {
        return None;
    }
    let mount = clean(str_field(entry, "MountPoint"));
    let mount_points = if mount.is_empty() {
        Vec::new()
    } else {
        vec![mount]
    };
    let label = [str_field(entry, "VolumeName"), str_field(entry, "Name")]
        .into_iter()
        .map(|value| clean(value))
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    let file_system = [
        str_field(entry, "FilesystemUserVisible"),
        str_field(entry, "FilesystemType"),
    ]
    .into_iter()
    .map(|value| clean(value))
    .find(|value| !value.is_empty())
    .unwrap_or_else(|| "APFS".to_string());
    Some(VolumeInfo {
        device: format!("/dev/{identifier}"),
        label,
        file_system,
        mount_points,
        lock_paths: Vec::new(),
    })
}

fn whole_has_volume_fields(dict: &Dictionary) -> bool {
    [
        "VolumeName",
        "FilesystemType",
        "FilesystemUserVisible",
        "Content",
        "MountPoint",
    ]
    .iter()
    .any(|key| !clean(str_field(dict, key)).is_empty())
}

/// Whether a `diskutil info -plist <whole disk>` value describes eligible flash media.
///
/// USB media must be physical, non-internal, and report removable media. SD
/// media on the SecureDigital bus is accepted even when macOS marks built-in
/// card readers as internal; the running boot disk is excluded separately.
pub fn is_eligible_whole(info: &Value) -> bool {
    let Some(dict) = info.as_dictionary() else {
        return false;
    };
    if bool_field(dict, "Whole") == Some(false) {
        return false;
    }
    let virtual_or_physical = clean(str_field(dict, "VirtualOrPhysical"));
    if !virtual_or_physical.eq_ignore_ascii_case("Physical") {
        return false;
    }
    let bus = clean(str_field(dict, "BusProtocol")).to_ascii_lowercase();
    let sd = matches!(bus.as_str(), "securedigital" | "secure digital" | "sd");
    let usb = bus == "usb";
    if !usb && !sd {
        return false;
    }
    if sd {
        return true;
    }
    if bool_field(dict, "Internal").unwrap_or(true) {
        return false;
    }
    match bool_field(dict, "RemovableMedia") {
        Some(value) => value,
        None => bool_field(dict, "RemovableMediaOrExternalDevice").unwrap_or(false),
    }
}

/// Build a device from diskutil `info -plist` values.
///
/// `partition_infos` contains information for each partition identifier of
/// the physical disk. When a partition is an APFS physical store, matching
/// synthesized volumes from `list` are displayed in its place.
pub fn build_device(
    whole_id: &str,
    whole_info: &Value,
    list: Option<&Value>,
    partition_infos: &[(String, Value)],
) -> Option<DeviceInfo> {
    if !is_whole_disk_id(whole_id) || !is_eligible_whole(whole_info) {
        return None;
    }
    let dict = whole_info.as_dictionary()?;
    let size_bytes = u64_field(dict, "TotalSize")
        .or_else(|| u64_field(dict, "Size"))
        .unwrap_or(0);
    if size_bytes == 0 {
        return None;
    }
    let sector_size = u32::try_from(u64_field(dict, "DeviceBlockSize").unwrap_or(512))
        .ok()
        .filter(|size| *size > 0 && size.is_power_of_two())
        .unwrap_or(512);
    let name = [
        str_field(dict, "DeviceModel"),
        str_field(dict, "MediaName"),
        str_field(dict, "IORegistryEntryName"),
        str_field(dict, "Model"),
    ]
    .into_iter()
    .map(|value| clean(value))
    .find(|value| !value.is_empty())
    .unwrap_or_else(|| format!("Removable disk {whole_id}"));
    let bus = match clean(str_field(dict, "BusProtocol"))
        .to_ascii_lowercase()
        .as_str()
    {
        "securedigital" | "secure digital" | "sd" => "SD",
        "usb" => "USB",
        _ => "Removable",
    };

    let mut volumes = Vec::new();
    for (partition_id, partition_info) in partition_infos {
        let Some(part_dict) = partition_info.as_dictionary() else {
            continue;
        };
        let container = clean(str_field(part_dict, "APFSContainerReference"));
        if !container.is_empty()
            && let Some(list_value) = list
            && let Some(entries) = find_apfs_container_volumes(list_value, &container)
            && !entries.is_empty()
        {
            for entry in entries.iter().filter_map(Value::as_dictionary) {
                if let Some(volume) = volume_from_apfs_entry(entry) {
                    volumes.push(volume);
                }
            }
            continue;
        }
        if let Some(volume) = volume_from_partition_info(partition_id, partition_info) {
            volumes.push(volume);
        }
    }

    if volumes.is_empty() && whole_has_volume_fields(dict) {
        if let Some(volume) = volume_from_partition_info(whole_id, whole_info) {
            volumes.push(volume);
        }
    }

    Some(DeviceInfo {
        id: whole_id.to_string(),
        name,
        bus: bus.to_string(),
        size_bytes,
        sector_size,
        raw_path: format!("/dev/r{whole_id}"),
        volumes,
    })
}

#[cfg(target_os = "macos")]
mod platform {
    use std::collections::{HashSet, VecDeque};
    use std::ffi::CString;
    use std::io;
    use std::os::fd::RawFd;
    use std::process::Command;

    use super::*;
    use crate::raw::{BlockIo, PreparedDevice};

    // _IOR('d', 24, uint32_t) and _IOR('d', 25, uint64_t) from <sys/disk.h>.
    const DKIOCGETBLOCKSIZE: libc::c_ulong = 0x4004_6418;
    const DKIOCGETBLOCKCOUNT: libc::c_ulong = 0x4008_6419;

    fn info_for(identifier: &str) -> Result<Value, DeviceError> {
        let output = Command::new("diskutil")
            .args(["info", "-plist", identifier])
            .output()
            .map_err(|error| {
                DeviceError::Enumeration(format!("could not run diskutil info: {error}"))
            })?;
        if !output.status.success() {
            return Err(DeviceError::Enumeration(crate::devices::command_failure(
                "diskutil info",
                &output,
            )));
        }
        parse_plist(&output.stdout)
    }

    fn df_root_device() -> Result<String, DeviceError> {
        let output = Command::new("df")
            .args(["-P", "/"])
            .output()
            .map_err(|error| DeviceError::Enumeration(format!("could not run df: {error}")))?;
        if !output.status.success() {
            return Err(DeviceError::Enumeration(crate::devices::command_failure(
                "df -P /", &output,
            )));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let fields: Vec<&str> = text
            .lines()
            .nth(1)
            .map(|line| line.split_whitespace().collect())
            .unwrap_or_default();
        let device = fields
            .first()
            .map(|field| field.strip_prefix("/dev/").unwrap_or(field))
            .unwrap_or("");
        if !device.starts_with("disk") {
            return Err(DeviceError::Enumeration(format!(
                "df -P / returned an unexpected root device: {text:?}"
            )));
        }
        Ok(device.to_string())
    }

    fn boot_whole_disks() -> Result<HashSet<String>, DeviceError> {
        let root = df_root_device()?;
        let root_info = info_for(&root).map_err(|error| {
            DeviceError::Enumeration(format!("could not inspect boot volume {root}: {error}"))
        })?;
        let mut boot = HashSet::new();
        if let Some(whole) = whole_from_component(&root) {
            boot.insert(whole);
        }

        let mut seen = HashSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(root);
        let mut root_info = Some(root_info);
        while let Some(identifier) = queue.pop_front() {
            if !seen.insert(identifier.clone()) {
                continue;
            }
            if let Some(whole) = whole_from_component(&identifier) {
                boot.insert(whole);
            }
            let info = match root_info.take() {
                Some(info) => info,
                None => match info_for(&identifier) {
                    Ok(info) => info,
                    Err(_) => continue,
                },
            };
            let Some(dict) = info.as_dictionary() else {
                continue;
            };
            if let Some(parent) = str_field(dict, "ParentWholeDisk") {
                queue.push_back(parent.to_string());
            }
            if let Some(stores) = dict.get("APFSPhysicalStores").and_then(Value::as_array) {
                for store in stores.iter().filter_map(Value::as_dictionary) {
                    if let Some(store_id) = str_field(store, "APFSPhysicalStore")
                        .or_else(|| str_field(store, "DeviceIdentifier"))
                    {
                        queue.push_back(store_id.to_string());
                    }
                }
            }
        }
        Ok(boot)
    }

    fn run_diskutil(args: &[&str]) -> Result<String, DeviceError> {
        let output = Command::new("diskutil")
            .args(args)
            .output()
            .map_err(|error| {
                DeviceError::Prepare(format!(
                    "could not run diskutil {}: {error}",
                    args.join(" ")
                ))
            })?;
        if !output.status.success() {
            return Err(DeviceError::Prepare(crate::devices::command_failure(
                "diskutil", &output,
            )));
        }
        Ok(format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    }

    fn permission_denied() -> DeviceError {
        DeviceError::PermissionDenied(
            "root privileges are required to open raw disks and unmount; run with sudo".to_string(),
        )
    }

    fn map_open_error(error: io::Error, path: &str) -> DeviceError {
        match error.raw_os_error() {
            Some(libc::EACCES) | Some(libc::EPERM) => permission_denied(),
            Some(libc::EBUSY) => DeviceError::Busy(format!(
                "{path} is still in use after unmountDisk (close programs using it and retry)"
            )),
            Some(libc::ENOENT) => {
                DeviceError::DeviceChanged(format!("{path} disappeared; reconnect the device"))
            }
            _ => DeviceError::Prepare(format!("cannot open {path}: {error}")),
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

    struct MacRawDisk {
        fd: RawFd,
        size: u64,
        sector_size: u32,
    }

    impl Drop for MacRawDisk {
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

    impl BlockIo for MacRawDisk {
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
                        "raw disk returned 0 bytes before end of chunk",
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
                        "raw disk accepted 0 bytes while writing",
                    ));
                }
                done += count;
            }
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            // Raw device writes are synchronous. Ask for a full hardware flush
            // where supported; macOS returns ENOTTY for F_FULLFSYNC on raw disks.
            loop {
                // SAFETY: fd is an open raw disk descriptor and F_FULLFSYNC takes no argument.
                let result = unsafe { libc::fcntl(self.fd, libc::F_FULLFSYNC, 0) };
                if result == 0 {
                    return Ok(());
                }
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ENOTTY) {
                    return Ok(());
                }
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }

        fn invalidate_cache(&mut self) -> io::Result<()> {
            // /dev/rdiskN bypasses the buffer cache.
            Ok(())
        }
    }

    fn open_raw(device: &DeviceInfo) -> Result<MacRawDisk, DeviceError> {
        let raw_path = format!("/dev/r{}", device.id);
        if !is_whole_disk_id(&device.id) {
            return Err(DeviceError::Prepare(format!(
                "refusing invalid whole-disk identifier: {}",
                device.id
            )));
        }
        let c_path = CString::new(raw_path.as_str())
            .map_err(|_| DeviceError::Prepare("invalid raw disk path".to_string()))?;
        let flags = libc::O_RDWR | libc::O_EXCL | libc::O_NOCTTY | libc::O_CLOEXEC;
        // SAFETY: c_path is a valid NUL-terminated path and flags are valid.
        let fd = unsafe { libc::open(c_path.as_ptr(), flags) };
        if fd < 0 {
            return Err(map_open_error(io::Error::last_os_error(), &raw_path));
        }
        let fd = FdGuard(fd);

        let mut block_size: u32 = 0;
        // SAFETY: DKIOCGETBLOCKSIZE writes a uint32_t to the supplied pointer.
        let size_result =
            unsafe { libc::ioctl(fd.0, DKIOCGETBLOCKSIZE, &mut block_size as *mut u32) };
        if size_result != 0 {
            return Err(DeviceError::Prepare(format!(
                "cannot read block size of {raw_path}: {}",
                io::Error::last_os_error()
            )));
        }
        let mut block_count: u64 = 0;
        // SAFETY: DKIOCGETBLOCKCOUNT writes a uint64_t to the supplied pointer.
        let count_result =
            unsafe { libc::ioctl(fd.0, DKIOCGETBLOCKCOUNT, &mut block_count as *mut u64) };
        if count_result != 0 {
            return Err(DeviceError::Prepare(format!(
                "cannot read capacity of {raw_path}: {}",
                io::Error::last_os_error()
            )));
        }
        if block_size == 0 || !block_size.is_power_of_two() {
            return Err(DeviceError::Prepare(format!(
                "unsupported block size {block_size} reported by {raw_path}"
            )));
        }
        let size = u64::from(block_size)
            .checked_mul(block_count)
            .ok_or_else(|| DeviceError::Prepare(format!("capacity overflow for {raw_path}")))?;
        if size != device.size_bytes {
            return Err(DeviceError::DeviceChanged(format!(
                "{raw_path} reports {size} bytes but the selected device was {} bytes; reconnect and rescan",
                device.size_bytes
            )));
        }

        Ok(MacRawDisk {
            fd: fd.into_raw(),
            size,
            sector_size: block_size,
        })
    }

    fn classify_unmount_failure(node: &str, error: DeviceError) -> DeviceError {
        let message = error.to_string().to_lowercase();
        if message.contains("busy") || message.contains("in use") || message.contains("resource") {
            DeviceError::Busy(format!(
                "cannot unmount {node}: a volume is still in use; close programs using it"
            ))
        } else {
            error
        }
    }

    fn remount(nodes: &[String]) -> Vec<String> {
        let mut warnings = Vec::new();
        for node in nodes {
            let target = format!("/dev/{}", node.trim_start_matches("/dev/"));
            if let Err(error) = run_diskutil(&["mountDisk", &target]) {
                warnings.push(format!(
                    "Could not remount {target}: {error}. Run: diskutil mountDisk {target}"
                ));
            }
        }
        warnings
    }

    pub fn enumerate() -> Result<Vec<DeviceInfo>, DeviceError> {
        let output = Command::new("diskutil")
            .args(["list", "-plist"])
            .output()
            .map_err(|error| {
                DeviceError::Enumeration(format!("could not run diskutil list: {error}"))
            })?;
        if !output.status.success() {
            return Err(DeviceError::Enumeration(crate::devices::command_failure(
                "diskutil list",
                &output,
            )));
        }
        let list = parse_plist(&output.stdout)?;
        let whole_ids = parse_whole_disks(&list)?;
        let boot = boot_whole_disks()?;

        let mut devices = Vec::new();
        for whole_id in whole_ids {
            if boot.contains(&whole_id) {
                continue;
            }
            let Ok(whole_info) = info_for(&whole_id) else {
                continue;
            };
            if !is_eligible_whole(&whole_info) {
                continue;
            }
            let mut partition_infos = Vec::new();
            for partition_id in partition_ids_from_list(&list, &whole_id) {
                if let Ok(info) = info_for(&partition_id) {
                    partition_infos.push((partition_id, info));
                }
            }
            if let Some(device) =
                build_device(&whole_id, &whole_info, Some(&list), &partition_infos)
            {
                devices.push(device);
            }
        }
        Ok(devices)
    }

    pub fn prepare(device: &DeviceInfo) -> Result<PreparedDevice, DeviceError> {
        if !crate::devices::is_elevated() {
            return Err(permission_denied());
        }
        if !is_whole_disk_id(&device.id) {
            return Err(DeviceError::Prepare(format!(
                "refusing invalid whole-disk identifier: {}",
                device.id
            )));
        }

        let fresh = enumerate()?;
        let current = fresh
            .iter()
            .find(|candidate| candidate.id == device.id)
            .ok_or_else(|| {
                DeviceError::DeviceChanged(format!(
                    "/dev/{} is disconnected or is no longer an eligible removable device",
                    device.id
                ))
            })?;
        if current.size_bytes != device.size_bytes || current.raw_path != device.raw_path {
            return Err(DeviceError::DeviceChanged(
                "device capacity or path changed; reconnect and rescan".to_string(),
            ));
        }

        let node = format!("/dev/{}", device.id);
        let had_mounted = current.mounted_volume_count() > 0;
        let unmount_output = match run_diskutil(&["unmountDisk", &node]) {
            Ok(output) => output,
            Err(error) => return Err(classify_unmount_failure(&node, error)),
        };
        let lower = unmount_output.to_lowercase();
        let unmounted_reported = lower.contains("unmounted")
            || lower
                .split("unmount successful for ")
                .nth(1)
                .and_then(|rest| rest.split_whitespace().next())
                .is_some_and(|count| count != "0");
        let was_mounted = had_mounted || unmounted_reported;

        let raw = match open_raw(current) {
            Ok(raw) => raw,
            Err(error) => {
                if was_mounted {
                    let warnings = remount(std::slice::from_ref(&node));
                    if !warnings.is_empty() {
                        return Err(DeviceError::Prepare(format!(
                            "{error}; {}",
                            warnings.join("; ")
                        )));
                    }
                }
                return Err(error);
            }
        };

        let cleanup = Box::new(move || {
            if was_mounted {
                let warnings = remount(std::slice::from_ref(&node));
                if warnings.is_empty() {
                    vec![format!("Remounted {node} and its volumes.")]
                } else {
                    warnings
                }
            } else {
                vec![format!(
                    "{node} was not mounted and was left unmounted; run: diskutil mountDisk {node}"
                )]
            }
        });

        Ok(PreparedDevice::new(Box::new(raw), cleanup))
    }
}

#[cfg(target_os = "macos")]
pub use platform::{enumerate, prepare};

#[cfg(test)]
mod tests {
    use super::*;

    fn plist(text: &str) -> Value {
        parse_plist(text.as_bytes()).unwrap()
    }

    fn list_fixture() -> Value {
        plist(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>WholeDisks</key><array>
    <string>disk0</string><string>disk4</string><string>disk5</string><string>disk6</string>
  </array>
  <key>AllDisksAndPartitions</key><array>
    <dict>
      <key>DeviceIdentifier</key><string>disk0</string>
      <key>Content</key><string>GUID_partition_scheme</string>
      <key>Partitions</key><array>
        <dict><key>DeviceIdentifier</key><string>disk0s1</string><key>Content</key><string>EFI</string></dict>
        <dict><key>DeviceIdentifier</key><string>disk0s2</string><key>Content</key><string>Apple_APFS</string></dict>
      </array>
    </dict>
    <dict>
      <key>DeviceIdentifier</key><string>disk3</string>
      <key>Content</key><string>Apple_APFS</string>
      <key>APFSVolumes</key><array>
        <dict><key>DeviceIdentifier</key><string>disk3s1s1</string><key>Name</key><string>Macintosh HD</string><key>MountPoint</key><string>/</string><key>Content</key><string>APFS Volume</string></dict>
      </array>
    </dict>
    <dict>
      <key>DeviceIdentifier</key><string>disk4</string>
      <key>Content</key><string>FDisk_partition_scheme</string>
      <key>Partitions</key><array>
        <dict><key>DeviceIdentifier</key><string>disk4s1</string><key>Content</key><string>DOS_FAT_32</string></dict>
      </array>
    </dict>
    <dict>
      <key>DeviceIdentifier</key><string>disk5</string>
      <key>Content</key><string>Apple_APFS</string>
      <key>APFSVolumes</key><array>
        <dict><key>DeviceIdentifier</key><string>disk5s1</string><key>Name</key><string>External APFS</string><key>MountPoint</key><string>/Volumes/External APFS</string><key>Content</key><string>APFS Volume</string></dict>
      </array>
    </dict>
    <dict>
      <key>DeviceIdentifier</key><string>disk6</string>
      <key>Content</key><string>GUID_partition_scheme</string>
      <key>Partitions</key><array>
        <dict><key>DeviceIdentifier</key><string>disk6s1</string><key>Content</key><string>EFI</string></dict>
      </array>
    </dict>
  </array>
</dict></plist>"#,
        )
    }

    fn info(xml: &str) -> Value {
        plist(xml)
    }

    fn usb_flash_info() -> Value {
        info(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
  <key>DeviceIdentifier</key><string>disk4</string>
  <key>Whole</key><true/>
  <key>VirtualOrPhysical</key><string>Physical</string>
  <key>Internal</key><false/>
  <key>BusProtocol</key><string>USB</string>
  <key>RemovableMedia</key><true/>
  <key>RemovableMediaOrExternalDevice</key><true/>
  <key>DeviceModel</key><string>Generic STORAGE DEVICE</string>
  <key>MediaName</key><string>Generic STORAGE DEVICE Media</string>
  <key>TotalSize</key><integer>62239277056</integer>
  <key>DeviceBlockSize</key><integer>512</integer>
</dict></plist>"#,
        )
    }

    #[test]
    fn derives_whole_ids_and_parses_list() {
        assert_eq!(whole_from_component("disk4s1"), Some("disk4".into()));
        assert_eq!(whole_from_component("disk12s2s1"), Some("disk12".into()));
        assert_eq!(whole_from_component("disk4"), Some("disk4".into()));
        assert_eq!(whole_from_component("rdisk4"), None);
        assert_eq!(whole_from_component("disk"), None);

        let list = list_fixture();
        assert_eq!(
            parse_whole_disks(&list).unwrap(),
            vec!["disk0", "disk4", "disk5", "disk6"]
        );
        assert_eq!(partition_ids_from_list(&list, "disk4"), vec!["disk4s1"]);
        assert_eq!(partition_ids_from_list(&list, "disk6"), vec!["disk6s1"]);
        assert!(partition_ids_from_list(&list, "disk5").is_empty());
    }

    #[test]
    fn parses_whole_disks_from_xml_bytes() {
        let bytes = br#"<?xml version="1.0"?><plist version="1.0"><dict>
          <key>WholeDisks</key><array><string>disk4</string><string>disk4s1</string></array>
        </dict></plist>"#;
        assert_eq!(parse_whole_disks_plist(bytes).unwrap(), vec!["disk4"]);
        assert!(parse_whole_disks_plist(b"not a plist").is_err());
    }

    #[test]
    fn eligibility_requires_usb_removable_or_sd_bus() {
        assert!(is_eligible_whole(&usb_flash_info()));

        let mut sd = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><true/><key>BusProtocol</key><string>SecureDigital</string>
              <key>RemovableMedia</key><true/>
            </dict></plist>"#,
        );
        // Built-in SD readers may report Internal=true and are still accepted.
        assert!(is_eligible_whole(&sd));

        let dict = sd.as_dictionary_mut().unwrap();
        dict.insert("Internal".into(), Value::Boolean(false));
        assert!(is_eligible_whole(&sd));

        let sd_spaced = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><true/><key>BusProtocol</key><string>Secure Digital</string>
              <key>Size</key><integer>4096</integer>
            </dict></plist>"#,
        );
        assert!(is_eligible_whole(&sd_spaced));
        assert_eq!(
            build_device("disk4", &sd_spaced, None, &[]).unwrap().bus,
            "SD"
        );

        let usb_fixed = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><false/><key>BusProtocol</key><string>USB</string>
              <key>RemovableMedia</key><false/><key>Ejectable</key><true/>
            </dict></plist>"#,
        );
        assert!(!is_eligible_whole(&usb_fixed));

        let internal_usb = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><true/><key>BusProtocol</key><string>USB</string>
              <key>RemovableMedia</key><true/>
            </dict></plist>"#,
        );
        assert!(!is_eligible_whole(&internal_usb));

        let virtual_disk = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Virtual</string>
              <key>Internal</key><false/><key>BusProtocol</key><string>USB</string>
              <key>RemovableMedia</key><true/>
            </dict></plist>"#,
        );
        assert!(!is_eligible_whole(&virtual_disk));

        let pcie = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><false/><key>BusProtocol</key><string>PCI-Express</string>
              <key>RemovableMedia</key><true/>
            </dict></plist>"#,
        );
        assert!(!is_eligible_whole(&pcie));
    }

    #[test]
    fn builds_usb_flash_device_with_partition_volume() {
        let whole = usb_flash_info();
        let part = info(
            r#"<plist version="1.0"><dict>
              <key>DeviceIdentifier</key><string>disk4s1</string>
              <key>VolumeName</key><string>CAMERA</string>
              <key>FilesystemType</key><string>ExFAT</string>
              <key>MountPoint</key><string>/Volumes/CAMERA</string>
            </dict></plist>"#,
        );
        let device = build_device(
            "disk4",
            &whole,
            Some(&list_fixture()),
            &[("disk4s1".into(), part)],
        )
        .unwrap();
        assert_eq!(device.id, "disk4");
        assert_eq!(device.name, "Generic STORAGE DEVICE");
        assert_eq!(device.bus, "USB");
        assert_eq!(device.size_bytes, 62_239_277_056);
        assert_eq!(device.sector_size, 512);
        assert_eq!(device.raw_path, "/dev/rdisk4");
        assert_eq!(device.mounted_volume_count(), 1);
        let volume = &device.volumes[0];
        assert_eq!(volume.device, "/dev/disk4s1");
        assert_eq!(volume.label, "CAMERA");
        assert_eq!(volume.file_system, "ExFAT");
        assert_eq!(volume.mount_points, vec!["/Volumes/CAMERA"]);
    }

    #[test]
    fn follows_apfs_container_reference_to_synthesized_volumes() {
        let whole = info(
            r#"<plist version="1.0"><dict>
              <key>DeviceIdentifier</key><string>disk4</string>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><false/><key>BusProtocol</key><string>USB</string>
              <key>RemovableMedia</key><true/>
              <key>DeviceModel</key><string>Portable APFS</string>
              <key>TotalSize</key><integer>256060514304</integer><key>DeviceBlockSize</key><integer>4096</integer>
            </dict></plist>"#,
        );
        let part = info(
            r#"<plist version="1.0"><dict>
              <key>DeviceIdentifier</key><string>disk4s1</string>
              <key>Content</key><string>Apple_APFS</string>
              <key>APFSContainerReference</key><string>disk5</string>
            </dict></plist>"#,
        );
        let device = build_device(
            "disk4",
            &whole,
            Some(&list_fixture()),
            &[("disk4s1".into(), part)],
        )
        .unwrap();
        assert_eq!(device.sector_size, 4096);
        assert_eq!(device.volumes.len(), 1);
        let volume = &device.volumes[0];
        assert_eq!(volume.device, "/dev/disk5s1");
        assert_eq!(volume.label, "External APFS");
        assert_eq!(volume.file_system, "APFS");
        assert_eq!(volume.mount_points, vec!["/Volumes/External APFS"]);
    }

    #[test]
    fn handles_sd_bus_even_when_internal_is_true_and_unformatted_disk() {
        let whole = info(
            r#"<plist version="1.0"><dict>
              <key>DeviceIdentifier</key><string>disk4</string>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><true/><key>BusProtocol</key><string>SecureDigital</string>
              <key>RemovableMedia</key><true/><key>DeviceModel</key><string>Built-in SD Reader</string>
              <key>Size</key><integer>31914983424</integer>
            </dict></plist>"#,
        );
        assert!(build_device("disk4", &whole, None, &[]).is_some());
        assert_eq!(build_device("disk4", &whole, None, &[]).unwrap().bus, "SD");

        let ineligible = info(
            r#"<plist version="1.0"><dict>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><true/><key>BusProtocol</key><string>PCI-Express</string>
            </dict></plist>"#,
        );
        assert!(build_device("disk4", &ineligible, None, &[]).is_none());
        assert!(build_device("../disk4", &usb_flash_info(), None, &[]).is_none());
    }

    #[test]
    fn handles_superfloppy_volume_on_whole_disk() {
        let whole = info(
            r#"<plist version="1.0"><dict>
              <key>DeviceIdentifier</key><string>disk4</string>
              <key>Whole</key><true/><key>VirtualOrPhysical</key><string>Physical</string>
              <key>Internal</key><false/><key>BusProtocol</key><string>USB</string>
              <key>RemovableMedia</key><true/>
              <key>VolumeName</key><string>PHOTOS</string><key>FilesystemType</key><string>ExFAT</string>
              <key>MountPoint</key><string>/Volumes/PHOTOS</string><key>TotalSize</key><integer>16384</integer>
            </dict></plist>"#,
        );
        let device = build_device("disk4", &whole, None, &[]).unwrap();
        assert_eq!(device.volumes.len(), 1);
        assert_eq!(device.volumes[0].device, "/dev/disk4");
        assert_eq!(device.volumes[0].label, "PHOTOS");
        assert_eq!(device.volumes[0].mount_points, vec!["/Volumes/PHOTOS"]);
    }
}
