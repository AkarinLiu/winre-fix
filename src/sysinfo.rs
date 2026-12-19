//! Read-only system inspection: reagentc state, disks/partitions (native Win32), BitLocker.

use crate::cmd;
use crate::sys;
use crate::windisk;
use std::fs;
use std::path::PathBuf;
use std::time::Duration;

/// Timeouts for the few external tools we still call.
const REAGENT_TIMEOUT: Duration = Duration::from_secs(8);
const BITLOCKER_TIMEOUT: Duration = Duration::from_secs(6);

/// Partition type GUID of the Windows Recovery partition (GPT).
pub const RECOVERY_GUID: &str = "de94bba4-06d1-4d40-a16a-bfd50179d6ac";
/// "Required" + "no drive letter / do not automount" attributes for WinRE (GPT).
pub const GPT_ATTR: &str = "0x8000000000000001";
/// MBR partition type of a recovery partition.
pub const MBR_RECOVERY_TYPE: u32 = 0x27;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ReStatus {
    Enabled,
    Disabled,
    #[default]
    Unknown,
}

impl ReStatus {
    pub fn label(self) -> &'static str {
        match self {
            ReStatus::Enabled => "已启用",
            ReStatus::Disabled => "已禁用",
            ReStatus::Unknown => "未知",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct ReagentInfo {
    pub raw: String,
    pub status: ReStatus,
    /// e.g. `harddisk0\partition4`
    pub location: Option<String>,
    pub disk: Option<u32>,
    pub partition: Option<u32>,
    /// Set when reagentc itself failed (for example access denied without admin).
    pub error: Option<String>,
}

#[derive(Clone, Debug)]
pub struct RecoveryPart {
    pub disk: u32,
    pub partition: u32,
    pub size_bytes: u64,
    pub disk_style: String,
    pub mbr_type: u32,
    /// Proper WinRE partition type (GPT GUID or MBR 0x27).
    pub is_winre_type: bool,
    pub letter: Option<char>,
    pub fs: String,
    pub has_volume: bool,
    pub has_wim: bool,
    pub wim_size: u64,
    pub free_bytes: u64,
}

impl Default for RecoveryPart {
    fn default() -> Self {
        Self {
            disk: 0,
            partition: 0,
            size_bytes: 0,
            disk_style: String::new(),
            mbr_type: 0,
            is_winre_type: false,
            letter: None,
            fs: String::new(),
            has_volume: false,
            has_wim: false,
            wim_size: 0,
            free_bytes: 0,
        }
    }
}

impl RecoveryPart {
    /// Human readable description of size.
    pub fn size_text(&self) -> String {
        fmt_size(self.size_bytes)
    }
}

#[derive(Clone, Debug, Default)]
pub struct DiskInfo {
    pub disk_number: u32,
    pub disk_style: String,
    pub disk_size: u64,
    pub part_number: u32,
    pub part_size: u64,
    pub free_bytes: u64,
    /// "C"
    pub drive_letter: String,
    pub partition_count: u32,
}

#[derive(Clone, Debug, Default)]
pub struct BitLockerInfo {
    pub available: bool,
    pub protection_on: bool,
    /// "On" / "Off" / "Suspended" / "Unknown"
    pub protection: String,
    pub volume_status: String,
    pub note: String,
}

#[derive(Clone, Debug, Default)]
pub struct SystemInfo {
    pub is_admin: bool,
    pub windows_dir: String,
    pub local_wim: Option<PathBuf>,
    pub local_wim_size: Option<u64>,
    pub reagent: ReagentInfo,
    pub disk: DiskInfo,
    pub recovery_parts: Vec<RecoveryPart>,
    pub bitlocker: BitLockerInfo,
    /// BitLocker query still running in the background (used for progressive UI updates).
    pub bitlocker_loading: bool,
    pub errors: Vec<String>,
}

impl SystemInfo {
    pub fn system_drive(&self) -> String {
        if self.disk.drive_letter.is_empty() {
            format!("{}:", sys::system_drive_letter())
        } else {
            format!("{}:", self.disk.drive_letter)
        }
    }

    /// Is the currently registered WinRE location healthy (partition exists and has winre.wim)?
    pub fn enabled_location_healthy(&self) -> bool {
        if self.reagent.status != ReStatus::Enabled {
            return false;
        }
        match (self.reagent.disk, self.reagent.partition) {
            (Some(d), Some(p)) => self
                .recovery_parts
                .iter()
                .any(|r| r.disk == d && r.partition == p && r.has_wim),
            _ => false,
        }
    }

    /// Preferred existing recovery partition (proper type on the system disk preferred).
    pub fn preferred_recovery_partition(&self) -> Option<&RecoveryPart> {
        let mut cands: Vec<&RecoveryPart> = self.recovery_parts.iter().collect();
        cands.sort_by_key(|r| {
            (
                !r.is_winre_type,
                r.disk != self.disk.disk_number,
                !r.has_wim,
                std::cmp::Reverse(r.size_bytes),
            )
        });
        cands.into_iter().next()
    }
}

pub fn recovery_dir() -> PathBuf {
    PathBuf::from(sys::windows_dir()).join("System32").join("Recovery")
}

/// Locate `%SystemRoot%\System32\Recovery\winre.wim` (case-insensitive).
pub fn find_local_wim() -> Option<PathBuf> {
    let dir = recovery_dir();
    if let Ok(rd) = fs::read_dir(&dir) {
        for entry in rd.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case("winre.wim")
            {
                let p = entry.path();
                if p.is_file() {
                    return Some(p);
                }
            }
        }
    }
    None
}

pub fn fmt_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub fn query_reagent() -> ReagentInfo {
    match cmd::run_timeout("reagentc.exe", &["/info"], REAGENT_TIMEOUT) {
        Ok(out) => parse_reagent(&out),
        Err(e) => ReagentInfo {
            error: Some(e),
            ..Default::default()
        },
    }
}

pub fn parse_reagent(out: &cmd::Output) -> ReagentInfo {
    let raw = out.text();
    let mut info = ReagentInfo {
        raw: raw.clone(),
        ..Default::default()
    };

    if !out.ok() {
        info.error = Some(raw);
        return info;
    }

    let lower = raw.to_lowercase();
    if lower.contains("disabled") || raw.contains("已禁用") || raw.contains("已停用") {
        info.status = ReStatus::Disabled;
    } else if lower.contains("enabled") || raw.contains("已启用") {
        info.status = ReStatus::Enabled;
    }

    if let Some((d, p)) = find_harddisk_partition(&raw) {
        info.disk = Some(d);
        info.partition = Some(p);
        info.location = Some(format!("harddisk{d}\\partition{p}"));
    }
    if info.status == ReStatus::Unknown && info.location.is_some() {
        info.status = ReStatus::Enabled;
    }
    info
}

/// Find `harddisk<D>\partition<P>` (case-insensitive) anywhere in reagentc output.
fn find_harddisk_partition(text: &str) -> Option<(u32, u32)> {
    let lower = text.to_ascii_lowercase();
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find("harddisk") {
        let after_hd = from + rel + "harddisk".len();
        let rest = &text[after_hd..];
        let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() {
            let tail = &rest[digits.len()..];
            let tail_l = tail.to_ascii_lowercase();
            if tail_l.starts_with("\\partition") || tail_l.starts_with("/partition") {
                let after_sep = &tail[10..];
                let pd: String = after_sep.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !pd.is_empty() {
                    return Some((digits.parse().ok()?, pd.parse().ok()?));
                }
            }
        }
        from = after_hd;
    }
    None
}

/// Query BitLocker state with manage-bde.exe (bounded by timeout). Does not use PowerShell.
pub fn query_bitlocker() -> BitLockerInfo {
    let drive = format!("{}:", sys::system_drive_letter());
    match cmd::run_timeout("manage-bde.exe", &["-status", drive.as_str()], BITLOCKER_TIMEOUT) {
        Ok(out) => parse_manage_bde(&out),
        Err(e) => BitLockerInfo {
            note: e,
            ..Default::default()
        },
    }
}

pub fn parse_manage_bde(out: &cmd::Output) -> BitLockerInfo {
    let mut info = BitLockerInfo {
        protection: "Unknown".to_string(),
        ..Default::default()
    };
    let text = out.text();
    if !out.ok() {
        info.note = text
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or("manage-bde 执行失败")
            .to_string();
        return info;
    }

    let value_of = |line: &str| -> Option<String> {
        line.split_once(':')
            .or_else(|| line.split_once('：'))
            .map(|(_, v)| v.trim().trim_matches('\0').to_string())
    };

    let mut conversion_fully_decrypted = false;
    for raw_line in text.lines() {
        let line = raw_line.replace('\0', "");
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.contains("protection status") || line.contains("保护状态") {
            let value = value_of(line).unwrap_or_default();
            let val_lower = value.to_lowercase();
            let is_on = val_lower.contains("protection on")
                || val_lower == "on"
                || val_lower.ends_with(" on")
                || value.contains("打开")
                || value.contains("开启")
                || value.contains("启用");
            let is_off = val_lower.contains("protection off")
                || val_lower == "off"
                || val_lower.ends_with(" off")
                || value.contains("关闭")
                || value.contains("禁用")
                || value.contains("停用");
            let is_suspended = val_lower.contains("suspend")
                || value.contains("暂停")
                || value.contains("挂起");
            if is_suspended {
                info.available = true;
                info.protection_on = false;
                info.protection = "Suspended".to_string();
            } else if is_off {
                info.available = true;
                info.protection_on = false;
                info.protection = "Off".to_string();
            } else if is_on {
                info.available = true;
                info.protection_on = true;
                info.protection = "On".to_string();
            }
        } else if lower.contains("conversion status") || line.contains("转换状态") {
            if let Some(value) = value_of(line) {
                if value.contains("完全解密") || lower.contains("fully decrypted") {
                    conversion_fully_decrypted = true;
                }
                info.volume_status = value;
            }
        }
    }

    if !info.available && conversion_fully_decrypted {
        // A fully decrypted volume has BitLocker protection off even if the wording of the
        // protection-status line was not recognized.
        info.available = true;
        info.protection_on = false;
        info.protection = "Off".to_string();
    }

    if !info.available {
        let preview: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(4)
            .collect();
        info.note = format!(
            "无法从 manage-bde 的输出判断保护状态（输出: {}）",
            preview.join(" / ")
        );
    }
    info
}

/// Query recovery partitions only (native Win32, fast).
pub fn query_recovery_parts() -> Result<Vec<RecoveryPart>, String> {
    windisk::snapshot().map(|s| s.recovery_parts)
}

/// Find disk / partition numbers of a mounted drive letter (native Win32).
pub fn query_partition_by_letter(letter: char) -> Option<(u32, u32)> {
    windisk::partition_by_letter(letter)
}

/// Phase 1 of collection: local winre.wim, reagentc state and disk/partition layout.
/// BitLocker is queried separately in [`collect_slow`] so the UI can show this information
/// immediately.
pub fn collect_fast() -> SystemInfo {
    let mut info = SystemInfo {
        is_admin: sys::is_admin(),
        windows_dir: sys::windows_dir(),
        ..Default::default()
    };
    if let Some(w) = find_local_wim() {
        info.local_wim_size = fs::metadata(&w).ok().map(|m| m.len());
        info.local_wim = Some(w);
    }

    let (reagent, snap_res) = std::thread::scope(|scope| {
        let t_reagent = scope.spawn(query_reagent);
        let t_snap = scope.spawn(windisk::snapshot);
        (
            t_reagent.join().unwrap_or_else(|_| ReagentInfo {
                error: Some("reagentc 查询线程异常终止".to_string()),
                ..Default::default()
            }),
            t_snap
                .join()
                .unwrap_or_else(|_| Err("磁盘信息查询线程异常终止".to_string())),
        )
    });

    info.reagent = reagent;
    if let Some(err) = &info.reagent.error {
        let line = err.lines().next().unwrap_or("").trim().to_string();
        info.errors.push(format!("reagentc /info: {line}"));
    }
    match snap_res {
        Ok(snap) => {
            info.disk.disk_number = snap.system_disk;
            info.disk.disk_style = snap.system_style;
            info.disk.disk_size = snap.system_disk_size;
            info.disk.part_number = snap.system_partition;
            info.disk.part_size = snap.system_part_size;
            info.disk.free_bytes = snap.system_free_bytes;
            info.disk.drive_letter = snap.system_letter.to_string();
            info.disk.partition_count = snap.system_partition_count;
            info.recovery_parts = snap.recovery_parts;
        }
        Err(e) => info.errors.push(format!("读取磁盘/分区信息失败: {e}")),
    }

    if info.is_admin {
        info.bitlocker_loading = true;
    } else {
        info.bitlocker.note = "需要管理员权限".to_string();
    }
    info
}

/// Phase 2 of collection: BitLocker protection state (timeout-bounded manage-bde call).
pub fn collect_slow(info: &mut SystemInfo) {
    if !info.is_admin {
        info.bitlocker_loading = false;
        info.bitlocker.note = "需要管理员权限".to_string();
        return;
    }
    if !info.bitlocker_loading {
        return;
    }
    let bl = std::thread::scope(|scope| {
        scope
            .spawn(query_bitlocker)
            .join()
            .unwrap_or_else(|_| BitLockerInfo {
                note: "BitLocker 查询线程异常终止".to_string(),
                ..Default::default()
            })
    });
    info.bitlocker_loading = false;
    if !bl.available {
        let note = if bl.note.is_empty() {
            "无法检测 BitLocker 状态".to_string()
        } else {
            format!("BitLocker: {}", bl.note)
        };
        info.errors.push(note);
    }
    info.bitlocker = bl;
}

/// Complete synchronous collection (used by repair operations and tests).
pub fn collect() -> SystemInfo {
    let mut info = collect_fast();
    collect_slow(&mut info);
    info
}

#[cfg(test)]
mod tests {
    use super::*;

    fn out(code: i32, stdout: &str) -> cmd::Output {
        cmd::Output {
            code,
            stdout: stdout.to_string(),
            stderr: String::new(),
        }
    }

    #[test]
    fn parses_enabled_reagent_output() {
        let raw = "Windows Recovery Environment (Windows RE) and system reset configuration\r\n\
                   Information:\r\n\r\n\
                   \x20   Windows RE status:         Enabled\r\n\
                   \x20   Windows RE location:       \\\\?\\GLOBALROOT\\device\\harddisk1\\partition4\\Recovery\\WindowsRE\r\n\
                   \x20   Boot Configuration Data (BCD) identifier: 1234\r\n\
                   \r\nREAGENTC.EXE: Operation Successful.\r\n";
        let info = parse_reagent(&out(0, raw));
        assert_eq!(info.status, ReStatus::Enabled);
        assert_eq!(info.disk, Some(1));
        assert_eq!(info.partition, Some(4));
        assert_eq!(info.location.as_deref(), Some("harddisk1\\partition4"));
        assert!(info.error.is_none());
    }

    #[test]
    fn parses_disabled_reagent_output_english_and_chinese() {
        let en = "    Windows RE status:         Disabled\r\n\
                  \x20   Windows RE location:\r\n\
                  REAGENTC.EXE: Operation Successful.";
        let info = parse_reagent(&out(0, en));
        assert_eq!(info.status, ReStatus::Disabled);
        assert!(info.location.is_none());

        let zh = "    Windows RE 状态:           已禁用\r\n\
                  \x20   Windows RE 位置:\r\n\
                  REAGENTC.EXE: 操作成功。";
        let info = parse_reagent(&out(0, zh));
        assert_eq!(info.status, ReStatus::Disabled);

        let zh_enabled = "    Windows RE 状态:           已启用\r\n\
                          \x20   Windows RE 位置:           \\\\?\\GLOBALROOT\\device\\harddisk0\\partition4\\Recovery\\WindowsRE\r\n";
        let info = parse_reagent(&out(0, zh_enabled));
        assert_eq!(info.status, ReStatus::Enabled);
        assert_eq!(info.disk, Some(0));
        assert_eq!(info.partition, Some(4));
    }

    #[test]
    fn reagent_access_denied_is_reported_as_error() {
        let raw = "REAGENTC.EXE: Access is denied.";
        let info = parse_reagent(&out(5, raw));
        assert_eq!(info.status, ReStatus::Unknown);
        assert!(info.error.is_some());
    }

    #[test]
    fn parses_manage_bde_english() {
        let raw = "BitLocker Drive Encryption: Configuration Tool version 10.0.26100\r\n\
                   Volume C: []\r\n\
                   [OS Volume]\r\n\
                   \x20   Conversion Status:    Fully Decrypted\r\n\
                   \x20   Protection Status:    Protection Off\r\n\
                   \x20   Lock Status:          Unlocked\r\n";
        let info = parse_manage_bde(&out(0, raw));
        assert!(info.available);
        assert!(!info.protection_on);
        assert_eq!(info.protection, "Off");
        assert_eq!(info.volume_status, "Fully Decrypted");

        let raw_on = raw.replace("Protection Off", "Protection On");
        let info = parse_manage_bde(&out(0, &raw_on));
        assert!(info.available);
        assert!(info.protection_on);
        assert_eq!(info.protection, "On");
    }

    #[test]
    fn parses_manage_bde_chinese() {
        let raw = "BitLocker 驱动器加密: 配置工具版本 10.0.26100\r\n\
                   卷 C: []\r\n\
                   [OS 卷]\r\n\
                   \x20   转换状态: 完全解密\r\n\
                   \x20   保护状态: 保护已关闭\r\n\
                   \x20   锁定状态: 已解锁\r\n";
        let info = parse_manage_bde(&out(0, raw));
        assert!(info.available);
        assert!(!info.protection_on);
        assert_eq!(info.protection, "Off");

        let raw_on = raw.replace("保护已关闭", "保护已打开");
        let info = parse_manage_bde(&out(0, &raw_on));
        assert!(info.available);
        assert!(info.protection_on);
    }

    #[test]
    fn parses_manage_bde_utf16_and_variant_wording() {
        let raw_utf16: Vec<u8> = "BitLocker 保护状态: 保护已开启\r\n转换状态: 完全解密\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        let out = cmd::Output {
            code: 0,
            stdout: cmd::decode(&raw_utf16),
            stderr: String::new(),
        };
        let info = parse_manage_bde(&out);
        assert!(info.available);
        assert!(info.protection_on);
        assert_eq!(info.protection, "On");

        // Wording variant: value without the "保护" prefix
        let info = parse_manage_bde(&out_with("保护状态: 已关闭\r\n"));
        assert!(info.available);
        assert!(!info.protection_on);
        assert_eq!(info.protection, "Off");

        // Fully decrypted fallback when protection line uses unknown wording
        let info = parse_manage_bde(&out_with("转换状态: 完全解密\r\n保护状态: ???\r\n"));
        assert!(info.available);
        assert!(!info.protection_on);
    }

    fn out_with(stdout: &str) -> cmd::Output {
        out(0, stdout)
    }

    #[test]
    fn manage_bde_failure_is_reported() {
        let info = parse_manage_bde(&out(1, "ERROR: 系统找不到指定的路径。"));
        assert!(!info.available);
        assert!(!info.note.is_empty());
    }

    #[test]
    fn formats_sizes() {
        assert_eq!(fmt_size(512), "512 B");
        assert_eq!(fmt_size(1024 * 1024), "1.0 MB");
        assert_eq!(fmt_size(1024 * 1024 * 1024), "1.00 GB");
    }

    /// Live environment diagnostic (run with `cargo test collect_timing -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn collect_timing() {
        let t0 = std::time::Instant::now();
        let mut info = collect_fast();
        println!(
            "fast: {} ms, disk={} style={} parts={} reagent={:?} bitlocker_loading={} errors={:?}",
            t0.elapsed().as_millis(),
            info.disk.disk_number,
            info.disk.disk_style,
            info.recovery_parts.len(),
            info.reagent.status,
            info.bitlocker_loading,
            info.errors
        );
        for p in &info.recovery_parts {
            println!(
                "  recovery: disk {} part {} size {} fs {} has_wim {} free {} is_type {}",
                p.disk, p.partition, p.size_bytes, p.fs, p.has_wim, p.free_bytes, p.is_winre_type
            );
        }
        let t1 = std::time::Instant::now();
        collect_slow(&mut info);
        println!(
            "slow: {} ms, bl_available={} protection_on={} errors={:?}",
            t1.elapsed().as_millis(),
            info.bitlocker.available,
            info.bitlocker.protection_on,
            info.errors
        );
    }
}
