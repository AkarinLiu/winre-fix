//! Native Win32 disk / volume inspection and ISO attachment (no PowerShell needed).
//!
//! All data comes from DeviceIoControl on physical drives and volume GUID paths, plus a
//! handful of kernel32 volume APIs, so it is fast and works in elevated GUI processes where
//! spawning PowerShell may be slow or blocked.

use crate::sysinfo::{MBR_RECOVERY_TYPE, RecoveryPart};
use std::ffi::{c_void, OsStr};
use std::fs;
use std::mem::size_of;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use windows_sys::core::GUID;
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, HANDLE,
    INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FindFirstVolumeW, FindNextVolumeW, FindVolumeClose, GetDiskFreeSpaceExW,
    GetDriveTypeW, GetVolumeInformationW, GetVolumePathNamesForVolumeNameW, FILE_SHARE_READ,
    FILE_SHARE_WRITE, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, OPEN_EXISTING,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_CDROM;
use windows_sys::Win32::Storage::Vhd::{
    AttachVirtualDisk, DetachVirtualDisk, OpenVirtualDisk, ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY,
    ATTACH_VIRTUAL_DISK_PARAMETERS, ATTACH_VIRTUAL_DISK_VERSION_1,
    DETACH_VIRTUAL_DISK_FLAG_NONE, OPEN_VIRTUAL_DISK_FLAG_NONE, OPEN_VIRTUAL_DISK_PARAMETERS,
    OPEN_VIRTUAL_DISK_VERSION_1, VIRTUAL_DISK_ACCESS_READ, VIRTUAL_STORAGE_TYPE,
    VIRTUAL_STORAGE_TYPE_DEVICE_ISO, VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
};
use windows_sys::Win32::System::Ioctl::{
    DRIVE_LAYOUT_INFORMATION_EX, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, IOCTL_DISK_GET_LENGTH_INFO,
    PARTITION_INFORMATION_EX, PARTITION_STYLE_GPT, PARTITION_STYLE_MBR, VOLUME_DISK_EXTENTS,
};
use windows_sys::Win32::System::IO::DeviceIoControl;

/// {de94bba4-06d1-4d40-a16a-bfd50179d6ac}
const RECOVERY_GUID: GUID = GUID::from_u128(0xde94bba4_06d1_4d40_a16a_bfd50179d6ac);

fn guid_eq(a: &GUID, b: &GUID) -> bool {
    a.data1 == b.data1 && a.data2 == b.data2 && a.data3 == b.data3 && a.data4 == b.data4
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn wide_os(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

#[derive(Clone, Debug)]
pub struct PartitionInfo {
    pub disk: u32,
    pub partition: u32,
    pub style: String,
    pub mbr_type: u8,
    pub is_recovery_guid: bool,
    pub offset: u64,
    pub size: u64,
}

#[derive(Clone, Debug, Default)]
pub struct DiskEntry {
    pub number: u32,
    pub style: String,
    pub size: u64,
    pub partitions: Vec<PartitionInfo>,
}

#[derive(Clone, Debug, Default)]
pub struct VolumeEntry {
    pub disk: u32,
    pub offset: u64,
    pub letter: Option<char>,
    pub fs: String,
    pub free_bytes: u64,
    pub has_wim: bool,
    pub wim_size: u64,
}

#[derive(Clone, Debug)]
pub struct Snapshot {
    pub disks: Vec<DiskEntry>,
    pub volumes: Vec<VolumeEntry>,
    pub system_disk: u32,
    pub system_partition: u32,
    pub system_style: String,
    pub system_disk_size: u64,
    pub system_part_size: u64,
    pub system_free_bytes: u64,
    pub system_letter: char,
    pub system_partition_count: u32,
    pub recovery_parts: Vec<RecoveryPart>,
}

fn device_ioctl(handle: HANDLE, code: u32, out: &mut [u8]) -> Result<u32, u32> {
    let mut returned = 0u32;
    let ok = unsafe {
        DeviceIoControl(
            handle,
            code,
            std::ptr::null(),
            0,
            out.as_mut_ptr() as *mut c_void,
            out.len() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 {
        Ok(returned)
    } else {
        Err(unsafe { GetLastError() })
    }
}

fn open_physical_drive(number: u32) -> Result<HANDLE, u32> {
    let path = wide(&format!("\\\\.\\PhysicalDrive{number}"));
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        Err(unsafe { GetLastError() })
    } else {
        Ok(handle)
    }
}

fn query_disk(number: u32) -> Option<DiskEntry> {
    let handle = open_physical_drive(number).ok()?;

    let mut len_buf = [0u8; 8];
    let disk_size = match device_ioctl(handle, IOCTL_DISK_GET_LENGTH_INFO, &mut len_buf) {
        Ok(n) if n >= 8 => i64::from_ne_bytes(len_buf).max(0) as u64,
        _ => 0,
    };

    // 64 KiB aligned buffer is enough for a GPT with 128 partitions (about 18 KiB).
    let mut buf = vec![0u64; 8192];
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(buf.as_mut_ptr() as *mut u8, buf.len() * size_of::<u64>())
    };
    let res = device_ioctl(handle, IOCTL_DISK_GET_DRIVE_LAYOUT_EX, bytes);
    unsafe { CloseHandle(handle) };
    let returned = res.ok()? as usize;
    if returned < size_of::<DRIVE_LAYOUT_INFORMATION_EX>() {
        return None;
    }

    let layout = buf.as_ptr() as *const DRIVE_LAYOUT_INFORMATION_EX;
    let (style_num, count) = unsafe { ((*layout).PartitionStyle, (*layout).PartitionCount) };
    let style = if style_num as i32 == PARTITION_STYLE_GPT {
        "GPT"
    } else if style_num as i32 == PARTITION_STYLE_MBR {
        "MBR"
    } else {
        return None;
    };

    // PARTITION_INFORMATION_EX is 8-byte aligned (contains i64 fields).
    let header_len =
        size_of::<DRIVE_LAYOUT_INFORMATION_EX>() - size_of::<PARTITION_INFORMATION_EX>();
    let entries = unsafe {
        (buf.as_ptr() as *const u8).add(header_len) as *const PARTITION_INFORMATION_EX
    };
    let mut partitions = Vec::new();
    let max_entries = (returned.saturating_sub(header_len))
        / size_of::<PARTITION_INFORMATION_EX>()
        .max(1);
    for i in 0..(count as usize).min(max_entries) {
        let entry = unsafe { &*entries.add(i) };
        let size = entry.PartitionLength.max(0) as u64;
        if entry.PartitionNumber == 0 || size == 0 {
            continue;
        }
        let mut mbr_type = 0u8;
        let mut is_recovery_guid = false;
        if entry.PartitionStyle == PARTITION_STYLE_GPT {
            let gpt = unsafe { entry.Anonymous.Gpt };
            is_recovery_guid = guid_eq(&gpt.PartitionType, &RECOVERY_GUID);
        } else if entry.PartitionStyle == PARTITION_STYLE_MBR {
            let mbr = unsafe { entry.Anonymous.Mbr };
            mbr_type = mbr.PartitionType;
        }
        partitions.push(PartitionInfo {
            disk: number,
            partition: entry.PartitionNumber,
            style: style.to_string(),
            mbr_type,
            is_recovery_guid,
            offset: entry.StartingOffset.max(0) as u64,
            size,
        });
    }

    Some(DiskEntry {
        number,
        style: style.to_string(),
        size: disk_size,
        partitions,
    })
}

fn first_u16_string(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn volume_path_name(volume_path: &str) -> Option<Vec<u16>> {
    let w = wide(volume_path);
    let mut buf = [0u16; 512];
    let mut needed = 0u32;
    let ok = unsafe {
        GetVolumePathNamesForVolumeNameW(
            w.as_ptr(),
            buf.as_mut_ptr(),
            buf.len() as u32,
            &mut needed,
        )
    };
    if ok != 0 {
        return Some(buf.to_vec());
    }
    if needed as usize > buf.len() {
        let mut big = vec![0u16; needed as usize + 1];
        let mut needed2 = 0u32;
        let ok2 = unsafe {
            GetVolumePathNamesForVolumeNameW(
                w.as_ptr(),
                big.as_mut_ptr(),
                big.len() as u32,
                &mut needed2,
            )
        };
        if ok2 != 0 {
            return Some(big);
        }
    }
    None
}

fn volume_letter(volume_path: &str) -> Option<char> {
    let buf = volume_path_name(volume_path)?;
    let first_len = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if first_len < 3 {
        return None;
    }
    let ch = char::from_u32(buf[0] as u32)?.to_ascii_uppercase();
    if ch.is_ascii_alphabetic() && buf[1] == b':' as u16 && buf[2] == b'\\' as u16 {
        Some(ch)
    } else {
        None
    }
}

fn volume_fs(volume_path: &str) -> String {
    let w = wide(volume_path);
    let mut fs_name = [0u16; 64];
    let ok = unsafe {
        GetVolumeInformationW(
            w.as_ptr(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        String::new()
    } else {
        first_u16_string(&fs_name)
    }
}

fn free_space(path: &str) -> Option<u64> {
    let w = wide(path);
    let mut free = 0u64;
    let mut total = 0u64;
    let mut total_free = 0u64;
    let ok = unsafe {
        GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, &mut total_free)
    };
    if ok != 0 { Some(free) } else { None }
}

fn query_volume(volume_path: &str) -> Option<VolumeEntry> {
    let w = wide(volume_path);
    let mut handle = unsafe {
        CreateFileW(
            w.as_ptr(),
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        let w2 = wide(volume_path.trim_end_matches('\\'));
        handle = unsafe {
            CreateFileW(
                w2.as_ptr(),
                0,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return None;
        }
    }

    let mut ext_buf = [0u64; 32];
    let ext_bytes = unsafe {
        std::slice::from_raw_parts_mut(
            ext_buf.as_mut_ptr() as *mut u8,
            ext_buf.len() * size_of::<u64>(),
        )
    };
    let ext_res = device_ioctl(handle, IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS, ext_bytes);
    unsafe { CloseHandle(handle) };

    let (disk, offset) = match ext_res {
        Ok(n) if (n as usize) >= size_of::<VOLUME_DISK_EXTENTS>() => {
            let extents = ext_buf.as_ptr() as *const VOLUME_DISK_EXTENTS;
            let count = unsafe { (*extents).NumberOfDiskExtents };
            if count >= 1 {
                let first = unsafe { (*extents).Extents[0] };
                (first.DiskNumber, first.StartingOffset.max(0) as u64)
            } else {
                (u32::MAX, 0)
            }
        }
        _ => (u32::MAX, 0),
    };

    let letter = volume_letter(volume_path);
    let filesystem = volume_fs(volume_path);
    let free_bytes = free_space(volume_path).unwrap_or(0);
    let wim_path = PathBuf::from(volume_path)
        .join("Recovery")
        .join("WindowsRE")
        .join("winre.wim");
    let wim_meta = fs::metadata(&wim_path).ok();

    Some(VolumeEntry {
        disk,
        offset,
        letter,
        fs: filesystem,
        free_bytes,
        has_wim: wim_meta.is_some(),
        wim_size: wim_meta.map(|m| m.len()).unwrap_or(0),
    })
}

fn query_volumes() -> Vec<VolumeEntry> {
    let mut out = Vec::new();
    let mut name_buf = [0u16; 260];
    let find = unsafe { FindFirstVolumeW(name_buf.as_mut_ptr(), name_buf.len() as u32) };
    if find == INVALID_HANDLE_VALUE {
        return out;
    }
    loop {
        let volume_path = first_u16_string(&name_buf);
        if volume_path.starts_with("\\\\?\\Volume{") {
            if let Some(v) = query_volume(&volume_path) {
                out.push(v);
            }
        }
        let ok = unsafe { FindNextVolumeW(find, name_buf.as_mut_ptr(), name_buf.len() as u32) };
        if ok == 0 {
            break;
        }
    }
    unsafe { FindVolumeClose(find) };
    out
}

/// Take a snapshot of physical disks, volumes and WinRE-related partitions.
pub fn snapshot() -> Result<Snapshot, String> {
    let mut disks = Vec::new();
    let mut last_err = 0u32;
    let mut access_denied = false;
    for number in 0..32u32 {
        match open_physical_drive(number) {
            Ok(handle) => {
                unsafe { CloseHandle(handle) };
                if let Some(disk) = query_disk(number) {
                    disks.push(disk);
                }
            }
            Err(e) => {
                if e == 5 {
                    // ERROR_ACCESS_DENIED
                    access_denied = true;
                } else if e != ERROR_FILE_NOT_FOUND && e != ERROR_PATH_NOT_FOUND && e != 1168 {
                    last_err = e;
                }
            }
        }
    }
    if disks.is_empty() {
        return Err(if access_denied {
            "访问物理磁盘被拒绝（需要管理员权限）".to_string()
        } else if last_err != 0 {
            format!("无法读取磁盘布局（错误码 {last_err}）")
        } else {
            "未找到物理磁盘".to_string()
        });
    }

    let volumes = query_volumes();
    let system_letter = crate::sys::system_drive_letter();
    let mut system_disk = 0u32;
    let mut system_partition = 0u32;
    let mut system_style = String::new();
    let mut system_disk_size = 0u64;
    let mut system_part_size = 0u64;
    let mut system_free_bytes = 0u64;

    if let Some(vol) = volumes.iter().find(|v| v.letter == Some(system_letter)) {
        system_disk = vol.disk;
        system_free_bytes = vol.free_bytes;
        if let Some(disk) = disks.iter().find(|d| d.number == vol.disk) {
            system_disk_size = disk.size;
            if let Some(part) = disk.partitions.iter().find(|p| p.offset == vol.offset) {
                system_partition = part.partition;
                system_part_size = part.size;
                system_style = part.style.clone();
            }
        }
    }
    if system_free_bytes == 0 {
        system_free_bytes = free_space(&format!("{system_letter}:\\")).unwrap_or(0);
    }
    if system_style.is_empty() {
        if let Some(disk) = disks.iter().find(|d| d.number == system_disk) {
            system_style = disk.style.clone();
        }
    }
    let system_partition_count = disks
        .iter()
        .find(|d| d.number == system_disk)
        .map(|d| d.partitions.len() as u32)
        .unwrap_or(0);

    let mut recovery_parts = Vec::new();
    for disk in &disks {
        for part in &disk.partitions {
            let is_rec = part.is_recovery_guid
                || (part.mbr_type == MBR_RECOVERY_TYPE as u8 && part.style == "MBR");
            if !is_rec {
                continue;
            }
            let vol = volumes
                .iter()
                .find(|v| v.disk == part.disk && v.offset == part.offset);
            let (letter, fs, has_volume, has_wim, wim_size, free_bytes) = match vol {
                Some(v) => (
                    v.letter,
                    v.fs.clone(),
                    !v.fs.is_empty() && !v.fs.eq_ignore_ascii_case("RAW"),
                    v.has_wim,
                    v.wim_size,
                    v.free_bytes,
                ),
                None => (None, String::new(), false, false, 0, 0),
            };
            recovery_parts.push(RecoveryPart {
                disk: part.disk,
                partition: part.partition,
                size_bytes: part.size,
                disk_style: part.style.clone(),
                mbr_type: part.mbr_type as u32,
                is_winre_type: true,
                letter,
                fs,
                has_volume,
                has_wim,
                wim_size,
                free_bytes,
            });
        }
    }

    Ok(Snapshot {
        disks,
        volumes,
        system_disk,
        system_partition,
        system_style,
        system_disk_size,
        system_part_size,
        system_free_bytes,
        system_letter,
        system_partition_count,
        recovery_parts,
    })
}

/// Find (disk number, partition number) for a mounted drive letter.
pub fn partition_by_letter(letter: char) -> Option<(u32, u32)> {
    let want = letter.to_ascii_uppercase();
    let snap = snapshot().ok()?;
    let vol = snap.volumes.iter().find(|v| v.letter == Some(want))?;
    let disk = snap.disks.iter().find(|d| d.number == vol.disk)?;
    let part = disk.partitions.iter().find(|p| p.offset == vol.offset)?;
    Some((part.disk, part.partition))
}

// ---------------------------------------------------------------------------
// ISO attachment via VirtDisk.dll (AttachVirtualDisk), no PowerShell needed.
// ---------------------------------------------------------------------------

pub struct AttachedIso {
    handle: HANDLE,
    pub letter: char,
}

fn cdrom_letters() -> Vec<char> {
    let mut out = Vec::new();
    for code in b'A'..=b'Z' {
        let ch = code as char;
        let root = wide(&format!("{ch}:\\"));
        let dtype = unsafe { GetDriveTypeW(root.as_ptr()) };
        if dtype == DRIVE_CDROM {
            out.push(ch);
        }
    }
    out
}

fn find_iso_image(letter: char) -> Option<PathBuf> {
    let base = format!("{letter}:\\sources");
    let wim = PathBuf::from(format!("{base}\\install.wim"));
    if wim.is_file() {
        return Some(wim);
    }
    let esd = PathBuf::from(format!("{base}\\install.esd"));
    if esd.is_file() {
        return Some(esd);
    }
    None
}

pub fn attach_iso(iso: &Path) -> Result<(AttachedIso, PathBuf), String> {
    let path_w = wide_os(iso.as_os_str());
    let storage = VIRTUAL_STORAGE_TYPE {
        DeviceId: VIRTUAL_STORAGE_TYPE_DEVICE_ISO,
        VendorId: VIRTUAL_STORAGE_TYPE_VENDOR_MICROSOFT,
    };
    let mut handle: HANDLE = std::ptr::null_mut();
    let mut err = unsafe {
        OpenVirtualDisk(
            &storage,
            path_w.as_ptr(),
            VIRTUAL_DISK_ACCESS_READ,
            OPEN_VIRTUAL_DISK_FLAG_NONE,
            std::ptr::null(),
            &mut handle,
        )
    };
    if err != 0 || handle.is_null() {
        let mut params: OPEN_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
        params.Version = OPEN_VIRTUAL_DISK_VERSION_1;
        handle = std::ptr::null_mut();
        err = unsafe {
            OpenVirtualDisk(
                &storage,
                path_w.as_ptr(),
                VIRTUAL_DISK_ACCESS_READ,
                OPEN_VIRTUAL_DISK_FLAG_NONE,
                &params,
                &mut handle,
            )
        };
        if err != 0 || handle.is_null() {
            return Err(format!("无法打开 ISO 镜像（错误码 {err}）"));
        }
    }

    let mut aerr = unsafe {
        AttachVirtualDisk(
            handle,
            std::ptr::null_mut(),
            ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY,
            0,
            std::ptr::null(),
            std::ptr::null_mut(),
        )
    };
    if aerr != 0 {
        let mut aparams: ATTACH_VIRTUAL_DISK_PARAMETERS = unsafe { std::mem::zeroed() };
        aparams.Version = ATTACH_VIRTUAL_DISK_VERSION_1;
        aerr = unsafe {
            AttachVirtualDisk(
                handle,
                std::ptr::null_mut(),
                ATTACH_VIRTUAL_DISK_FLAG_READ_ONLY,
                0,
                &aparams,
                std::ptr::null_mut(),
            )
        };
        if aerr != 0 {
            unsafe { CloseHandle(handle) };
            return Err(format!(
                "挂载 ISO 失败（错误码 {aerr}）。如系统不支持自动挂载，请手动挂载 ISO 或直接选择其中的 sources\\install.wim / install.esd。"
            ));
        }
    }

    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        for ch in cdrom_letters() {
            if let Some(image) = find_iso_image(ch) {
                return Ok((
                    AttachedIso { handle, letter: ch },
                    image,
                ));
            }
        }
        if Instant::now() >= deadline {
            unsafe {
                DetachVirtualDisk(handle, DETACH_VIRTUAL_DISK_FLAG_NONE, 0);
                CloseHandle(handle);
            }
            return Err(
                "ISO 已挂载，但未在其中找到 sources\\install.wim 或 sources\\install.esd。"
                    .to_string(),
            );
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

pub fn detach_iso(iso: &AttachedIso) -> Result<(), String> {
    let err = unsafe { DetachVirtualDisk(iso.handle, DETACH_VIRTUAL_DISK_FLAG_NONE, 0) };
    unsafe { CloseHandle(iso.handle) };
    if err != 0 {
        Err(format!("卸载 ISO 失败（错误码 {err}）"))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_guid_matches_string_form() {
        // GUID::from_u128(0xde94bba4_06d1_4d40_a16a_bfd50179d6ac) must equal the known GUID.
        assert_eq!(RECOVERY_GUID.data1, 0xde94bba4);
        assert_eq!(RECOVERY_GUID.data2, 0x06d1);
        assert_eq!(RECOVERY_GUID.data3, 0x4d40);
        assert_eq!(
            RECOVERY_GUID.data4,
            [0xa1, 0x6a, 0xbf, 0xd5, 0x01, 0x79, 0xd6, 0xac]
        );
    }

    #[test]
    fn volume_parsing_helpers_handle_short_buffers() {
        let mut buf = [0u16; 8];
        let s: Vec<u16> = "C:\\\0".encode_utf16().collect();
        buf[..s.len()].copy_from_slice(&s);
        assert_eq!(first_u16_string(&buf), "C:\\");
    }
}
