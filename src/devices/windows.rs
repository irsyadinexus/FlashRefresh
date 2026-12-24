#![cfg_attr(not(windows), allow(dead_code))]

use serde::Deserialize;
use serde::de::Deserializer;

use crate::devices::DeviceError;
use crate::model::{DeviceInfo, VolumeInfo};

const ENUMERATION_SCRIPT: &str = r#"
$ErrorActionPreference = 'Stop'
[Console]::OutputEncoding = [System.Text.Encoding]::UTF8
$cim = @(Get-CimInstance Win32_DiskDrive | Select-Object Index, InterfaceType, MediaType, Model, SerialNumber)
$disks = @(Get-Disk | ForEach-Object {
    $disk = $_
    $parts = @(Get-Partition -DiskNumber $disk.Number -ErrorAction SilentlyContinue | ForEach-Object {
        $p = $_
        $vol = $null
        if ($p.DriveLetter) { $vol = Get-Volume -DriveLetter $p.DriveLetter -ErrorAction SilentlyContinue }
        [pscustomobject]@{
            PartitionNumber = $p.PartitionNumber
            DriveLetter = if ($p.DriveLetter) { [string]$p.DriveLetter } else { $null }
            AccessPaths = @($p.AccessPaths | Where-Object { $_ })
            Offset = [int64]$p.Offset
            Size = [int64]$p.Size
            FileSystem = if ($vol) { [string]$vol.FileSystem } else { '' }
            Label = if ($vol) { [string]$vol.FileSystemLabel } else { '' }
        }
    })
    $c = @($cim | Where-Object { $_.Index -eq $disk.Number } | Select-Object -First 1)
    [pscustomobject]@{
        Number = $disk.Number
        FriendlyName = [string]$disk.FriendlyName
        Model = [string]$disk.Model
        SerialNumber = [string]$disk.SerialNumber
        Size = [int64]$disk.Size
        LogicalSectorSize = [int]$disk.LogicalSectorSize
        BusType = [string]$disk.BusType
        IsBoot = [bool]$disk.IsBoot
        IsSystem = [bool]$disk.IsSystem
        IsOffline = [bool]$disk.IsOffline
        IsReadOnly = [bool]$disk.IsReadOnly
        Partitions = @($parts)
        InterfaceType = if ($c.Count -gt 0) { [string]$c[0].InterfaceType } else { '' }
        MediaType = if ($c.Count -gt 0) { [string]$c[0].MediaType } else { '' }
        CimModel = if ($c.Count -gt 0) { [string]$c[0].Model } else { '' }
    }
})
[pscustomobject]@{ Disks = @($disks) } | ConvertTo-Json -Depth 8 -Compress
"#;

fn one_or_many<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany<T> {
        Many(Vec<T>),
        One(T),
    }

    let value = Option::<OneOrMany<T>>::deserialize(deserializer)?;
    Ok(match value {
        None => Vec::new(),
        Some(OneOrMany::Many(values)) => values,
        Some(OneOrMany::One(value)) => vec![value],
    })
}

#[derive(Debug, Deserialize)]
struct WinOutput {
    #[serde(default, rename = "Disks", deserialize_with = "one_or_many")]
    disks: Vec<WinDisk>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WinDisk {
    #[serde(default)]
    number: u32,
    #[serde(default)]
    friendly_name: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    logical_sector_size: u32,
    #[serde(default)]
    bus_type: Option<String>,
    #[serde(default)]
    is_boot: bool,
    #[serde(default)]
    is_system: bool,
    #[serde(default)]
    is_offline: bool,
    #[serde(default)]
    is_read_only: bool,
    #[serde(default, deserialize_with = "one_or_many")]
    partitions: Vec<WinPartition>,
    #[serde(default)]
    media_type: Option<String>,
    #[serde(default)]
    cim_model: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WinPartition {
    #[serde(default)]
    partition_number: u32,
    #[serde(default)]
    drive_letter: Option<String>,
    #[serde(default, deserialize_with = "one_or_many")]
    access_paths: Vec<String>,
    #[serde(default)]
    offset: u64,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    file_system: Option<String>,
    #[serde(default)]
    label: Option<String>,
}

fn clean(value: Option<&str>) -> String {
    value.unwrap_or("").trim().to_string()
}

fn is_volume_guid_path(path: &str) -> bool {
    const PREFIX: &str = r"\\?\Volume{";
    path.get(..PREFIX.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(PREFIX))
}

fn is_eligible(disk: &WinDisk) -> bool {
    let bus = clean(disk.bus_type.as_deref()).to_ascii_uppercase();
    if !matches!(bus.as_str(), "USB" | "SD" | "MMC") {
        return false;
    }
    if disk.is_boot || disk.is_system || disk.is_offline || disk.is_read_only {
        return false;
    }
    if disk.size == 0
        || disk.logical_sector_size == 0
        || !disk.logical_sector_size.is_power_of_two()
    {
        return false;
    }
    // SD/MMC media is inherently removable. USB needs a removable-media
    // report so external HDDs/SSDs are not listed as flash media.
    let media = clean(disk.media_type.as_deref()).to_ascii_lowercase();
    if bus == "USB" {
        media.contains("removable")
    } else {
        true
    }
}

fn build_volumes(disk: &WinDisk) -> Vec<VolumeInfo> {
    let mut volumes = Vec::new();
    for partition in &disk.partitions {
        let letter = clean(partition.drive_letter.as_deref())
            .trim_end_matches(':')
            .to_string();
        let mut lock_paths: Vec<String> = partition
            .access_paths
            .iter()
            .map(|path| path.trim().to_string())
            .filter(|path| !path.is_empty() && is_volume_guid_path(path))
            .collect();
        let mount_points = if letter.is_empty() {
            Vec::new()
        } else {
            vec![format!("{letter}:\\")]
        };
        if lock_paths.is_empty() && !letter.is_empty() {
            lock_paths.push(format!(r"\\.\{letter}:"));
        }
        let label = clean(partition.label.as_deref());
        let file_system = clean(partition.file_system.as_deref());
        if letter.is_empty() && lock_paths.is_empty() && label.is_empty() && file_system.is_empty()
        {
            continue;
        }
        let device = if !letter.is_empty() {
            format!("{letter}:")
        } else {
            lock_paths
                .first()
                .cloned()
                .unwrap_or_else(|| format!("Partition {}", partition.partition_number))
        };
        let size_bytes = if partition.size > 0 {
            partition.size
        } else {
            disk.size.saturating_sub(partition.offset)
        };
        volumes.push(VolumeInfo {
            device,
            label,
            file_system,
            mount_points,
            lock_paths,
            offset_bytes: partition.offset,
            size_bytes,
        });
    }
    volumes
}

fn build_device(disk: &WinDisk) -> DeviceInfo {
    let bus = clean(disk.bus_type.as_deref()).to_ascii_uppercase();
    let friendly = clean(disk.friendly_name.as_deref());
    let cim_model = clean(disk.cim_model.as_deref());
    let model = clean(disk.model.as_deref());
    let name = [friendly, cim_model, model]
        .into_iter()
        .find(|candidate| !candidate.is_empty())
        .unwrap_or_else(|| format!("Removable disk {}", disk.number));
    DeviceInfo {
        id: disk.number.to_string(),
        name,
        bus,
        size_bytes: disk.size,
        sector_size: disk.logical_sector_size,
        raw_path: format!(r"\\.\PhysicalDrive{}", disk.number),
        volumes: build_volumes(disk),
    }
}

/// Parse PowerShell disk/volume JSON into refresh-eligible devices.
///
/// Only USB removable-media and SD/MMC disks are returned. Boot, system,
/// offline, read-only, and fixed USB drives (external HDD/SSDs) are excluded.
pub fn parse_windows_json(json: &str) -> Result<Vec<DeviceInfo>, DeviceError> {
    let trimmed = json.trim_start_matches('\u{feff}').trim();
    if trimmed.is_empty() {
        return Err(DeviceError::Enumeration(
            "PowerShell returned no disk data".to_string(),
        ));
    }
    let output: WinOutput = serde_json::from_str(trimmed)
        .map_err(|error| DeviceError::Enumeration(format!("invalid disk JSON: {error}")))?;
    let mut devices: Vec<DeviceInfo> = output
        .disks
        .iter()
        .filter(|disk| is_eligible(disk))
        .map(build_device)
        .collect();
    devices.sort_by_key(|device| device.id.parse::<u32>().unwrap_or(u32::MAX));
    Ok(devices)
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::process::Command;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_LOCK_VIOLATION, ERROR_NOT_READY,
        ERROR_SHARING_VIOLATION, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_BEGIN, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_NO_BUFFERING,
        FILE_FLAG_WRITE_THROUGH, FILE_SHARE_READ, FILE_SHARE_WRITE, FlushFileBuffers,
        OPEN_EXISTING, ReadFile, SetFilePointerEx, WriteFile,
    };
    use windows_sys::Win32::System::IO::DeviceIoControl;
    use windows_sys::Win32::System::Ioctl::{
        FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, FSCTL_UNLOCK_VOLUME,
    };
    use windows_sys::Win32::UI::Shell::IsUserAnAdmin;

    use super::*;
    use crate::raw::{BlockIo, PreparedDevice};

    fn last_os_error() -> io::Error {
        // SAFETY: GetLastError has no preconditions.
        io::Error::from_raw_os_error(unsafe { GetLastError() } as i32)
    }

    pub fn is_elevated() -> bool {
        // SAFETY: IsUserAnAdmin takes no arguments.
        unsafe { IsUserAnAdmin() != 0 }
    }

    fn permission_denied() -> DeviceError {
        DeviceError::PermissionDenied(
            "administrator privileges are required to lock and dismount volumes; restart FlashRefresh as Administrator"
                .to_string(),
        )
    }

    fn map_open_error(error: io::Error, path: &str, action: &str) -> DeviceError {
        match error.raw_os_error().map(|code| code as u32) {
            Some(ERROR_ACCESS_DENIED) => permission_denied(),
            Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION) => DeviceError::Busy(
                format!("{path} is in use while {action}; close programs using the drive"),
            ),
            Some(ERROR_NOT_READY) => {
                DeviceError::DeviceChanged(format!("{path} is not ready; reconnect the device"))
            }
            _ => DeviceError::Prepare(format!("cannot {action} on {path}: {error}")),
        }
    }

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            // SAFETY: this handle is owned by the struct and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    /// `CreateFileW` opens the volume itself (for FSCTLs) only when a volume
    /// GUID path has no trailing backslash. With the backslash it targets the
    /// root directory and fails without backup semantics.
    fn volume_handle_path(path: &str) -> &str {
        if is_volume_guid_path(path) {
            path.strip_suffix('\\').unwrap_or(path)
        } else {
            path
        }
    }

    fn open_handle(path: &str, access: u32, share: u32, flags: u32) -> io::Result<OwnedHandle> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is NUL-terminated and valid for the duration of the call.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                access,
                share,
                null(),
                OPEN_EXISTING,
                flags,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE || handle.is_null() {
            Err(last_os_error())
        } else {
            Ok(OwnedHandle(handle))
        }
    }

    fn ioctl_no_buffer(handle: &OwnedHandle, code: u32) -> io::Result<()> {
        // SAFETY: FSCTL_LOCK_VOLUME / DISMOUNT / UNLOCK require no buffers.
        let result = unsafe {
            DeviceIoControl(
                handle.0,
                code,
                null(),
                0,
                null_mut(),
                0,
                null_mut(),
                null_mut(),
            )
        };
        if result == 0 {
            Err(last_os_error())
        } else {
            Ok(())
        }
    }

    fn unlock_handle(handle: &OwnedHandle) {
        let _ = ioctl_no_buffer(handle, FSCTL_UNLOCK_VOLUME);
    }

    struct LockedVolume {
        path: String,
        handle: Option<OwnedHandle>,
    }

    impl LockedVolume {
        fn release(mut self) -> Option<String> {
            let handle = self.handle.take()?;
            let result = ioctl_no_buffer(&handle, FSCTL_UNLOCK_VOLUME);
            // `handle` drops here, closing the volume handle after unlocking.
            result
                .err()
                .map(|error| format!("Could not unlock volume {}: {error}", self.path))
        }
    }

    struct WindowsRawDisk {
        handle: OwnedHandle,
        size: u64,
        sector_size: u32,
    }

    impl WindowsRawDisk {
        fn seek(&mut self, offset: u64) -> io::Result<()> {
            let distance = i64::try_from(offset).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "offset exceeds Windows file API range",
                )
            })?;
            // SAFETY: handle is valid; null new-pointer is allowed.
            let result =
                unsafe { SetFilePointerEx(self.handle.0, distance, null_mut(), FILE_BEGIN) };
            if result == 0 {
                Err(last_os_error())
            } else {
                Ok(())
            }
        }
    }

    impl BlockIo for WindowsRawDisk {
        fn size(&self) -> u64 {
            self.size
        }

        fn sector_size(&self) -> u32 {
            self.sector_size
        }

        fn read_exact_at(&mut self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
            self.seek(offset)?;
            let mut done = 0_usize;
            while done < buf.len() {
                let remaining = buf.len() - done;
                let request = u32::try_from(remaining).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "read request too large")
                })?;
                let mut transferred = 0_u32;
                // SAFETY: `buf` is valid for `request` writable bytes.
                let ok = unsafe {
                    ReadFile(
                        self.handle.0,
                        buf.as_mut_ptr().add(done),
                        request,
                        &mut transferred,
                        null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(last_os_error());
                }
                if transferred == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "device returned 0 bytes before the end of a chunk",
                    ));
                }
                done += transferred as usize;
            }
            Ok(())
        }

        fn write_all_at(&mut self, offset: u64, buf: &[u8]) -> io::Result<()> {
            self.seek(offset)?;
            let mut done = 0_usize;
            while done < buf.len() {
                let remaining = buf.len() - done;
                let request = u32::try_from(remaining).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidInput, "write request too large")
                })?;
                let mut transferred = 0_u32;
                // SAFETY: `buf` is valid for `request` readable bytes.
                let ok = unsafe {
                    WriteFile(
                        self.handle.0,
                        buf.as_ptr().add(done),
                        request,
                        &mut transferred,
                        null_mut(),
                    )
                };
                if ok == 0 {
                    return Err(last_os_error());
                }
                if transferred == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "device accepted 0 bytes while writing",
                    ));
                }
                done += transferred as usize;
            }
            Ok(())
        }

        fn flush(&mut self) -> io::Result<()> {
            // SAFETY: handle is an open disk handle.
            let ok = unsafe { FlushFileBuffers(self.handle.0) };
            if ok == 0 {
                Err(last_os_error())
            } else {
                Ok(())
            }
        }
    }

    pub fn enumerate() -> Result<Vec<DeviceInfo>, DeviceError> {
        let output = Command::new("powershell.exe")
            .args([
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                ENUMERATION_SCRIPT,
            ])
            .output()
            .map_err(|error| {
                DeviceError::Enumeration(format!("could not run powershell.exe: {error}"))
            })?;
        if !output.status.success() {
            return Err(DeviceError::Enumeration(crate::devices::command_failure(
                "PowerShell disk query",
                &output,
            )));
        }
        let json = String::from_utf8_lossy(&output.stdout);
        parse_windows_json(&json)
    }

    pub fn prepare(device: &DeviceInfo) -> Result<PreparedDevice, DeviceError> {
        if !is_elevated() {
            return Err(permission_denied());
        }

        let fresh = enumerate()?;
        let current = fresh
            .iter()
            .find(|candidate| candidate.id == device.id)
            .ok_or_else(|| {
                DeviceError::DeviceChanged(format!(
                    "disk {} is disconnected or no longer an eligible removable device",
                    device.id
                ))
            })?;
        if current.size_bytes != device.size_bytes || current.raw_path != device.raw_path {
            return Err(DeviceError::DeviceChanged(
                "device capacity or path changed; reconnect and rescan".to_string(),
            ));
        }

        let mut locked: Vec<LockedVolume> = Vec::new();
        let mut seen_paths: Vec<String> = Vec::new();
        for volume in &current.volumes {
            for path in &volume.lock_paths {
                if seen_paths
                    .iter()
                    .any(|seen| seen.eq_ignore_ascii_case(path))
                {
                    continue;
                }
                seen_paths.push(path.clone());
                let handle = open_handle(
                    volume_handle_path(path),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    FILE_FLAG_BACKUP_SEMANTICS,
                )
                .map_err(|error| map_open_error(error, path, "open the volume"))?;
                ioctl_no_buffer(&handle, FSCTL_LOCK_VOLUME)
                    .map_err(|error| map_open_error(error, path, "lock the volume"))?;
                if let Err(error) = ioctl_no_buffer(&handle, FSCTL_DISMOUNT_VOLUME) {
                    unlock_handle(&handle);
                    return Err(map_open_error(error, path, "dismount the volume"));
                }
                locked.push(LockedVolume {
                    path: path.clone(),
                    handle: Some(handle),
                });
            }
        }

        let raw_handle = open_handle(
            &current.raw_path,
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            FILE_FLAG_NO_BUFFERING | FILE_FLAG_WRITE_THROUGH,
        )
        .map_err(|error| map_open_error(error, &current.raw_path, "open the raw disk"))?;

        let raw = WindowsRawDisk {
            handle: raw_handle,
            size: current.size_bytes,
            sector_size: current.sector_size,
        };

        let cleanup = Box::new(move || {
            let mut warnings = Vec::new();
            for volume in locked {
                if let Some(warning) = volume.release() {
                    warnings.push(warning);
                }
            }
            warnings
        });

        Ok(PreparedDevice::new(Box::new(raw), cleanup))
    }
}

#[cfg(windows)]
pub use platform::{enumerate, is_elevated, prepare};

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
      "Disks": [
        {"Number":0,"FriendlyName":"SAMSUNG NVMe","Model":"SAMSUNG NVMe","Size":256060514304,"LogicalSectorSize":512,"BusType":"NVMe","IsBoot":true,"IsSystem":true,"IsOffline":false,"IsReadOnly":false,"Partitions":[{"PartitionNumber":1,"DriveLetter":"C","AccessPaths":["C:\\","\\\\?\\Volume{0000-0000}\\"]}],"InterfaceType":"SCSI","MediaType":"Fixed hard disk media","CimModel":"SAMSUNG NVMe"},
        {"Number":1,"FriendlyName":"External HDD","Model":"External HDD","Size":2000398934016,"LogicalSectorSize":512,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[{"PartitionNumber":1,"DriveLetter":"E","AccessPaths":["E:\\","\\\\?\\Volume{1111-1111}\\"],"FileSystem":"NTFS","Label":"BACKUP"}],"InterfaceType":"USB","MediaType":"External hard disk media","CimModel":"External HDD"},
        {"Number":2,"FriendlyName":"Generic STORAGE DEVICE","Model":"STORAGE DEVICE","Size":62239277056,"LogicalSectorSize":512,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[{"PartitionNumber":1,"DriveLetter":"D","AccessPaths":["D:\\","\\\\?\\Volume{c2dac62f-fd95-11f1-927d-f8633f183f61}\\"],"Offset":1048576,"Size":62238228480,"FileSystem":"exFAT","Label":""}],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"Generic STORAGE DEVICE USB Device"},
        {"Number":3,"FriendlyName":"SD Card Reader","Model":"SD Card Reader","Size":31914983424,"LogicalSectorSize":4096,"BusType":"SD","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[{"PartitionNumber":1,"DriveLetter":"F","AccessPaths":["F:\\","\\\\?\\Volume{3333-3333}\\"],"FileSystem":"FAT32","Label":"CAMERA"}],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"SD Card Reader"},
        {"Number":4,"FriendlyName":"Boot USB","Model":"Boot USB","Size":31138512896,"LogicalSectorSize":512,"BusType":"USB","IsBoot":true,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"Boot USB"},
        {"Number":5,"FriendlyName":"Read Only USB","Model":"Read Only USB","Size":16000000000,"LogicalSectorSize":512,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":true,"Partitions":[],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"Read Only USB"},
        {"Number":6,"FriendlyName":"Offline USB","Model":"Offline USB","Size":16000000000,"LogicalSectorSize":512,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":true,"IsReadOnly":false,"Partitions":[],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"Offline USB"},
        {"Number":7,"FriendlyName":"Fixed USB SSD","Model":"Fixed USB SSD","Size":256060514304,"LogicalSectorSize":512,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[],"InterfaceType":"USB","MediaType":"Fixed hard disk media","CimModel":"Fixed USB SSD"},
        {"Number":8,"FriendlyName":"Unformatted Stick","Model":"Unformatted Stick","Size":8000000000,"LogicalSectorSize":512,"BusType":"USB","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[{"PartitionNumber":1,"DriveLetter":null,"AccessPaths":["\\\\?\\Volume{8888-8888}\\"],"FileSystem":"","Label":""}],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"Unformatted Stick"},
        {"Number":9,"FriendlyName":"MMC","Model":"MMC","Size":16000000000,"LogicalSectorSize":512,"BusType":"MMC","IsBoot":false,"IsSystem":false,"IsOffline":false,"IsReadOnly":false,"Partitions":[],"InterfaceType":"USB","MediaType":"Removable Media","CimModel":"MMC"}
      ]
    }"#;

    #[test]
    fn filters_boot_fixed_readonly_and_non_removable_usb_disks() {
        let devices = parse_windows_json(FIXTURE).unwrap();
        let ids: Vec<&str> = devices.iter().map(|device| device.id.as_str()).collect();
        assert_eq!(ids, vec!["2", "3", "8", "9"]);
    }

    #[test]
    fn extracts_usb_flash_device_and_volume_lock_paths() {
        let devices = parse_windows_json(FIXTURE).unwrap();
        let usb = &devices[0];
        assert_eq!(usb.id, "2");
        assert_eq!(usb.name, "Generic STORAGE DEVICE");
        assert_eq!(usb.bus, "USB");
        assert_eq!(usb.size_bytes, 62_239_277_056);
        assert_eq!(usb.sector_size, 512);
        assert_eq!(usb.raw_path, r"\\.\PhysicalDrive2");
        assert_eq!(usb.volumes.len(), 1);
        let volume = &usb.volumes[0];
        assert_eq!(volume.device, "D:");
        assert_eq!(volume.label, "");
        assert_eq!(volume.file_system, "exFAT");
        assert_eq!(volume.mount_points, vec!["D:\\"]);
        assert_eq!(
            volume.lock_paths,
            vec![r"\\?\Volume{c2dac62f-fd95-11f1-927d-f8633f183f61}\"]
        );
        assert_eq!(volume.offset_bytes, 1_048_576);
        assert_eq!(volume.size_bytes, 62_238_228_480);
        assert!(volume.is_mounted());
    }

    #[test]
    fn extracts_sd_and_unmounted_volume() {
        let devices = parse_windows_json(FIXTURE).unwrap();
        let sd = devices.iter().find(|device| device.id == "3").unwrap();
        assert_eq!(sd.bus, "SD");
        assert_eq!(sd.sector_size, 4096);
        assert_eq!(sd.volumes[0].file_system, "FAT32");
        assert_eq!(sd.volumes[0].label, "CAMERA");

        let raw = devices.iter().find(|device| device.id == "8").unwrap();
        assert_eq!(raw.volumes.len(), 1);
        assert!(!raw.volumes[0].is_mounted());
        assert_eq!(raw.volumes[0].device, r"\\?\Volume{8888-8888}\");
        assert!(raw.volumes[0].mount_points.is_empty());
    }

    #[test]
    fn accepts_single_object_instead_of_array_and_empty_output() {
        let single = r#"{
          "Disks": {"Number":2,"FriendlyName":"USB","Size":4096,"LogicalSectorSize":512,"BusType":"USB","MediaType":"Removable Media","Partitions":{"PartitionNumber":1,"DriveLetter":"D","AccessPaths":"\\\\?\\Volume{abc}\\","FileSystem":"exFAT"}}
        }"#;
        let devices = parse_windows_json(single).unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].volumes[0].lock_paths, vec![r"\\?\Volume{abc}\"]);

        let empty = parse_windows_json(r#"{"Disks":[]}"#).unwrap();
        assert!(empty.is_empty());
        assert!(parse_windows_json("").is_err());
        assert!(parse_windows_json("{bad").is_err());
    }

    #[test]
    fn falls_back_to_drive_letter_lock_path() {
        let json = r#"{"Disks":[{"Number":2,"FriendlyName":"USB","Size":4096,"LogicalSectorSize":512,"BusType":"USB","MediaType":"Removable Media","Partitions":[{"PartitionNumber":1,"DriveLetter":"G","AccessPaths":["G:\\"],"FileSystem":"FAT32"}]}]}"#;
        let devices = parse_windows_json(json).unwrap();
        assert_eq!(devices[0].volumes[0].lock_paths, vec![r"\\.\G:"]);
    }
}
