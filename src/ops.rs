//! Repair / extraction operations. Everything here shells out to built-in Windows tools
//! (reagentc, diskpart, dism, manage-bde) and reports progress through a log callback.

use crate::cmd::{self, Output};
use crate::sys;
use crate::windisk;
use crate::sysinfo::{
    self, fmt_size, BitLockerInfo, ReStatus, RecoveryPart, SystemInfo, GPT_ATTR, RECOVERY_GUID,
};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

const MB: u64 = 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogKind {
    Info,
    Step,
    Ok,
    Warn,
    Err,
    Cmd,
}

pub type Logger<'a> = &'a mut dyn FnMut(LogKind, String);

#[derive(Clone, Debug)]
pub struct RepairOptions {
    /// Explicitly chosen winre.wim (highest priority).
    pub custom_wim: Option<PathBuf>,
    /// Optional install.wim / install.esd / .iso used when no local winre.wim exists.
    pub install_image: Option<PathBuf>,
    pub install_index: u32,
    /// Size of a newly created recovery partition.
    pub partition_size_mb: u32,
    /// Allow creating a new partition when none exists ("仅启用" sets this to false).
    pub create_partition: bool,
    /// Automatically suspend BitLocker before changing the partition table.
    pub suspend_bitlocker: bool,
    /// Re-write winre.wim even if WinRE is already enabled and healthy.
    pub force: bool,
}

impl Default for RepairOptions {
    fn default() -> Self {
        Self {
            custom_wim: None,
            install_image: None,
            install_index: 1,
            partition_size_mb: 1024,
            create_partition: true,
            suspend_bitlocker: true,
            force: false,
        }
    }
}

fn unique_temp(tag: &str, ext: &str) -> PathBuf {
    let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
    let name = if ext.is_empty() {
        format!("winre-fix-{tag}-{}-{n}", std::process::id())
    } else {
        format!("winre-fix-{tag}-{}-{n}.{ext}", std::process::id())
    };
    std::env::temp_dir().join(name)
}

fn write_diskpart_script(content: &str) -> Result<PathBuf, String> {
    let mut last_err = String::new();
    let mut dirs = vec![PathBuf::from(sys::windows_dir()).join("Temp")];
    dirs.push(std::env::temp_dir());
    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let n = TEMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = dir.join(format!(
            "winre-fix-diskpart-{}-{n}.txt",
            std::process::id()
        ));
        match fs::write(&path, content.replace('\n', "\r\n")) {
            Ok(()) => return Ok(path),
            Err(e) => last_err = e.to_string(),
        }
    }
    Err(format!("无法写入 diskpart 脚本: {last_err}"))
}

fn log_output_limited(out: &Output, max_lines: usize, log: &mut dyn FnMut(LogKind, String)) {
    let text = out.text();
    let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let skip = lines.len().saturating_sub(max_lines);
    if skip > 0 {
        log(LogKind::Cmd, format!("  …（省略前 {skip} 行）"));
    }
    for line in &lines[skip..] {
        log(LogKind::Cmd, format!("  {}", line.trim_end()));
    }
}

fn run_diskpart(script: &str, log: Logger) -> Result<Output, String> {
    let path = write_diskpart_script(script)?;
    log(LogKind::Cmd, format!("diskpart 脚本:\n{}", script.trim_end()));
    let res = cmd::run_timeout(
        "diskpart.exe",
        &["/s", path.to_string_lossy().as_ref()],
        Duration::from_secs(120),
    );
    let _ = fs::remove_file(&path);
    let out = res?;
    log_output_limited(&out, 60, log);
    Ok(out)
}

fn diskpart_failed(out: &Output) -> bool {
    if !out.ok() {
        return true;
    }
    let text = out.text();
    let lower = text.to_lowercase();
    let markers = [
        "encountered an error",
        "virtual disk service error",
        "遇到错误",
        "虚拟磁盘服务错误",
        "错误:",
        "错误：",
        "error:",
        "failed",
        "失败",
        "access is denied",
        "拒绝访问",
        "invalid",
        "无效",
        "no usable free extent",
        "没有可用",
        "not enough",
        "空间不足",
        "is not empty",
        "不为空",
        "non-empty",
    ];
    markers.iter().any(|m| lower.contains(m))
}

fn run_diskpart_checked(script: &str, log: Logger) -> Result<Output, String> {
    let out = run_diskpart(script, log)?;
    if diskpart_failed(&out) {
        Err(format!("diskpart 执行失败:\n{}", out.text()))
    } else {
        Ok(out)
    }
}

fn log_output(out: &Output, log: &mut dyn FnMut(LogKind, String)) {
    log_output_limited(out, 60, log);
}

fn file_size(path: &Path) -> u64 {
    fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

/// Validate the 8-byte WIM magic (`MSWIM\0\0\0`).
pub fn is_wim_file(path: &Path) -> bool {
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut magic = [0u8; 8];
    if f.read_exact(&mut magic).is_err() {
        return false;
    }
    &magic == b"MSWIM\0\0\0"
}

// ---------------------------------------------------------------------------
// BitLocker helpers
// ---------------------------------------------------------------------------

fn manage_bde(args: &[&str]) -> Result<Output, String> {
    cmd::run_timeout("manage-bde.exe", args, Duration::from_secs(20))
}

fn suspend_bitlocker() -> Result<(), String> {
    let drive = format!("{}:", sys::system_drive_letter());
    let out = manage_bde(&["-protectors", "-disable", drive.as_str(), "-rc", "2"])
        .map_err(|e| format!("挂起 BitLocker 保护失败: {e}"))?;
    if out.ok() {
        Ok(())
    } else {
        Err(format!("挂起 BitLocker 保护失败: {}", out.text()))
    }
}

fn resume_bitlocker() -> Result<(), String> {
    let drive = format!("{}:", sys::system_drive_letter());
    let out = manage_bde(&["-protectors", "-enable", drive.as_str()])
        .map_err(|e| format!("恢复 BitLocker 保护失败: {e}"))?;
    if out.ok() {
        Ok(())
    } else {
        Err(format!("恢复 BitLocker 保护失败: {}", out.text()))
    }
}

// ---------------------------------------------------------------------------
// Cleanup state (always run, even when an operation fails half-way)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct CleanupState {
    remove_letter: Option<(u32, u32)>,
    letter: Option<char>,
    bitlocker_suspended: bool,
}

impl CleanupState {
    fn cleanup(&mut self, log: Logger) {
        if let (Some((disk, part)), Some(letter)) = (self.remove_letter.take(), self.letter.take())
        {
            let script = format!(
                "select disk {disk}\nselect partition {part}\nremove all noerr\n"
            );
            match run_diskpart(&script, log) {
                Ok(out) if !diskpart_failed(&out) => {
                    log(LogKind::Info, format!("已移除恢复分区的临时盘符 {letter}:"));
                }
                Ok(_) => log(
                    LogKind::Warn,
                    "移除恢复分区盘符时 diskpart 报告问题，请稍后在磁盘管理中确认该分区没有盘符。"
                        .to_string(),
                ),
                Err(e) => log(LogKind::Warn, format!("移除临时盘符失败: {e}")),
            }
        }
        if self.bitlocker_suspended {
            self.bitlocker_suspended = false;
            match resume_bitlocker() {
                Ok(()) => log(LogKind::Ok, "BitLocker 保护已恢复。".to_string()),
                Err(e) => log(
                    LogKind::Warn,
                    format!(
                        "{e}。请手动运行 manage-bde -protectors -enable {}: 恢复保护。",
                        sys::system_drive_letter()
                    ),
                ),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Partition planning helper
// ---------------------------------------------------------------------------

fn usable_capacity(part: &RecoveryPart, wim_size: u64) -> bool {
    let margin = 8 * MB;
    if part.has_volume {
        let old_wim = if part.has_wim { part.wim_size } else { 0 };
        part.free_bytes
            .saturating_add(old_wim)
            >= wim_size.saturating_add(margin)
    } else {
        part.size_bytes >= wim_size.saturating_add(32 * MB)
    }
}

fn sorted_candidates(info: &SystemInfo) -> Vec<&RecoveryPart> {
    let mut cands: Vec<&RecoveryPart> = info.recovery_parts.iter().collect();
    cands.sort_by_key(|r| {
        (
            !r.is_winre_type,
            r.disk != info.disk.disk_number,
            !r.has_wim,
            std::cmp::Reverse(r.size_bytes),
        )
    });
    cands
}

fn choose_existing_partition(
    info: &SystemInfo,
    wim_size: u64,
) -> Result<Option<RecoveryPart>, String> {
    if info.recovery_parts.is_empty() {
        return Ok(None);
    }
    let cands = sorted_candidates(info);
    if let Some(p) = cands.iter().find(|r| usable_capacity(r, wim_size)) {
        return Ok(Some((*p).clone()));
    }
    let desc = cands
        .iter()
        .map(|r| {
            format!(
                "磁盘 {} 分区 {}（{}，可用 {}）",
                r.disk,
                r.partition,
                r.size_text(),
                fmt_size(r.free_bytes)
            )
        })
        .collect::<Vec<_>>()
        .join("；");
    Err(format!(
        "现有恢复分区空间不足以容纳 winre.wim（需要约 {}）：{desc}。\n\
         请在磁盘管理或 diskpart 中删除过小的旧恢复分区后，再重试重建恢复分区。",
        fmt_size(wim_size)
    ))
}

/// Human readable plan shown in the confirmation dialog.
pub fn describe_plan(info: &SystemInfo, opts: &RepairOptions) -> Vec<String> {
    let mut steps = Vec::new();
    if !info.is_admin {
        steps.push("⚠ 当前进程不是管理员：请先点击“以管理员身份重启”，否则无法执行修复。".to_string());
    }

    if info.enabled_location_healthy() && !opts.force {
        let loc = info
            .reagent
            .location
            .clone()
            .unwrap_or_else(|| "未知位置".to_string());
        steps.push(format!(
            "Windows RE 当前已启用且状态正常（{loc}）。如未勾选“强制重新部署”，将直接结束，不做任何修改。"
        ));
        return steps;
    }

    if info.reagent.status == ReStatus::Enabled {
        steps.push("先执行 reagentc /disable，清除旧的 WinRE 注册信息。".to_string());
    }

    let source = if let Some(custom) = &opts.custom_wim {
        format!("使用指定的 WinRE 镜像：{}", custom.display())
    } else if let Some(local) = &info.local_wim {
        format!(
            "使用本地 WinRE 镜像：{}（{}）",
            local.display(),
            info.local_wim_size.map(fmt_size).unwrap_or_default()
        )
    } else if let Some(img) = &opts.install_image {
        format!(
            "本地缺少 winre.wim，将先从安装镜像（索引 {}）提取：{}",
            opts.install_index.max(1),
            img.display()
        )
    } else {
        "⚠ 未找到 winre.wim：请指定 winre.wim 文件或提供 Windows 安装镜像，否则修复会失败。"
            .to_string()
    };
    steps.push(source);

    let wim_guess = opts
        .custom_wim
        .as_ref()
        .map(|p| file_size(p))
        .filter(|s| *s > 0)
        .or(info.local_wim_size)
        .unwrap_or(0);

    match choose_existing_partition(info, wim_guess) {
        Ok(Some(part)) => {
            steps.push(format!(
                "复用现有恢复分区：磁盘 {} 分区 {}（{}）。",
                part.disk,
                part.partition,
                part.size_text()
            ));
            if part.disk_style.eq_ignore_ascii_case("GPT") {
                steps.push(format!(
                    "确保分区类型为 {{{RECOVERY_GUID}}}，重新应用 GPT 属性 {GPT_ATTR}，临时分配盘符后移除。"
                ));
            } else {
                steps.push("确保 MBR 分区类型为 0x27，临时分配盘符后移除。".to_string());
            }
        }
        Ok(None) if !opts.create_partition => {
            steps.push("⚠ 未找到恢复分区：“仅启用”不会新建分区，请改用“开始修复/重建恢复分区”。".to_string());
        }
        Ok(None) => {
            steps.push(format!(
                "未找到恢复分区：压缩 {} 约 {} MB，并在空出的空间新建恢复分区。",
                info.system_drive(),
                opts.partition_size_mb
            ));
            if info.disk.disk_style.eq_ignore_ascii_case("GPT") {
                steps.push(format!(
                    "格式化 NTFS，写入分区类型 GUID {{{RECOVERY_GUID}}}、GPT 属性 {GPT_ATTR}。"
                ));
            } else if info.disk.disk_style.eq_ignore_ascii_case("MBR") {
                steps.push("格式化 NTFS，写入 MBR 分区类型 0x27。".to_string());
            }
            steps.push(
                "执行时由 diskpart 计算可压缩空间并压缩系统盘（空间不足会报错并中止）。".to_string(),
            );
            if info.bitlocker_loading {
                steps.push(
                    "BitLocker 状态仍在检测中：若保护已开启，修改分区前会自动挂起保护。".to_string(),
                );
            } else if info.bitlocker.protection_on {
                if opts.suspend_bitlocker {
                    steps.push("BitLocker 保护已开启：修改分区前自动挂起保护，完成后恢复。".to_string());
                } else {
                    steps.push("⚠ BitLocker 保护已开启且未允许自动挂起：执行时会中止。".to_string());
                }
            } else if !info.bitlocker.available {
                steps.push(
                    "⚠ 无法确认 BitLocker 状态：若系统已开启 BitLocker，请先手动挂起保护（manage-bde -protectors -disable C:）。"
                        .to_string(),
                );
            }
            if info.disk.disk_style.eq_ignore_ascii_case("MBR") && info.disk.partition_count >= 4 {
                steps.push("⚠ 系统盘为 MBR 且已有 4 个主分区，无法再创建主分区。".to_string());
            }
        }
        Err(e) => steps.push(format!("⚠ {e}")),
    }

    steps.push(
        "将 winre.wim 写入恢复分区的 \\Recovery\\WindowsRE\\winre.wim，依次执行 reagentc /setreimage 与 reagentc /enable，随后校验状态。"
            .to_string(),
    );
    steps
}

// ---------------------------------------------------------------------------
// WinRE image extraction (DISM)
// ---------------------------------------------------------------------------

fn find_winre_in_mount(mount_dir: &Path) -> Option<PathBuf> {
    let dir = mount_dir.join("Windows").join("System32").join("Recovery");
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
    let fallback = dir.join("winre.wim");
    if fallback.is_file() {
        Some(fallback)
    } else {
        None
    }
}

/// Extract winre.wim from an install.wim / install.esd / Windows ISO (via DISM, read-only mount).
pub fn extract_winre(
    image: &Path,
    index: u32,
    out_path: &Path,
    log: Logger,
) -> Result<PathBuf, String> {
    if index == 0 {
        return Err("映像索引必须从 1 开始。".to_string());
    }
    if !image.is_file() {
        return Err(format!("镜像文件不存在: {}", image.display()));
    }
    let ext = image
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut attached_iso: Option<windisk::AttachedIso> = None;
    let mut mounted_ok = false;
    let mut mount_dir: Option<PathBuf> = None;

    let inner = (|| -> Result<PathBuf, String> {
        let wim_path = if ext == "iso" {
            log(
                LogKind::Step,
                format!("挂载 ISO 镜像: {}", image.display()),
            );
            let (iso, install_image) = windisk::attach_iso(image)?;
            log(
                LogKind::Ok,
                format!(
                    "ISO 已挂载到 {}:，安装镜像: {}",
                    iso.letter,
                    install_image.display()
                ),
            );
            attached_iso = Some(iso);
            install_image
        } else {
            image.to_path_buf()
        };

        if !is_wim_file(&wim_path) {
            return Err(format!(
                "不是有效的 WIM/ESD 镜像文件: {}",
                wim_path.display()
            ));
        }

        let md = unique_temp("mount", "");
        fs::create_dir_all(&md)
            .map_err(|e| format!("无法创建挂载目录 {}: {e}", md.display()))?;
        mount_dir = Some(md.clone());

        log(
            LogKind::Step,
            format!("以只读方式挂载映像（索引 {index}），这可能需要一分钟…"),
        );
        let out = cmd::run_timeout(
            "dism.exe",
            &[
                "/English",
                "/Mount-Image",
                &format!("/ImageFile:{}", wim_path.to_string_lossy()),
                &format!("/Index:{index}"),
                "/ReadOnly",
                &format!("/MountDir:{}", md.to_string_lossy()),
            ],
            Duration::from_secs(600),
        )?;
        if !out.ok() {
            log_output_limited(&out, 25, log);
            return Err(format!("DISM 挂载映像失败（退出码 {}）", out.code));
        }
        mounted_ok = true;
        log(LogKind::Ok, "映像已挂载".to_string());

        let src = find_winre_in_mount(&md)
            .ok_or_else(|| "挂载的映像中未找到 \\Windows\\System32\\Recovery\\winre.wim。".to_string())?;
        let size = file_size(&src);

        if let Some(parent) = out_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)
                    .map_err(|e| format!("无法创建输出目录 {}: {e}", parent.display()))?;
            }
        }
        if out_path.exists() {
            let _ = fs::remove_file(out_path);
        }
        fs::copy(&src, out_path)
            .map_err(|e| format!("复制 winre.wim 到 {} 失败: {e}", out_path.display()))?;
        if !is_wim_file(out_path) {
            return Err("提取出的文件不是有效的 WIM 文件。".to_string());
        }
        log(
            LogKind::Ok,
            format!(
                "已提取 winre.wim（{}）→ {}",
                fmt_size(size),
                out_path.display()
            ),
        );
        Ok(out_path.to_path_buf())
    })();

    // Cleanup always runs.
    if let Some(md) = mount_dir.clone() {
        if mounted_ok {
            log(LogKind::Info, "卸载映像…".to_string());
            match cmd::run_timeout(
                "dism.exe",
                &[
                    "/English",
                    "/Unmount-Image",
                    &format!("/MountDir:{}", md.to_string_lossy()),
                    "/Discard",
                ],
                Duration::from_secs(600),
            ) {
                Ok(o) if o.ok() => log(LogKind::Info, "映像已卸载".to_string()),
                Ok(o) => {
                    log(
                        LogKind::Warn,
                        format!(
                            "卸载映像返回退出码 {}，可稍后运行 dism /Cleanup-Mountpoints 清理。",
                            o.code
                        ),
                    );
                    log_output_limited(&o, 10, log);
                }
                Err(e) => log(LogKind::Warn, format!("卸载映像失败: {e}")),
            }
        }
        let _ = fs::remove_dir_all(&md);
    }
    if let Some(iso) = attached_iso.take() {
        match windisk::detach_iso(&iso) {
            Ok(()) => log(LogKind::Info, "ISO 已卸载".to_string()),
            Err(e) => log(LogKind::Warn, e),
        }
    }

    inner
}

// ---------------------------------------------------------------------------
// Repair
// ---------------------------------------------------------------------------

fn run_reagent(args: &[&str]) -> Result<Output, String> {
    cmd::run_timeout("reagentc.exe", args, Duration::from_secs(60))
}

fn resolve_wim(opts: &RepairOptions, log: Logger) -> Result<PathBuf, String> {
    if let Some(custom) = &opts.custom_wim {
        if !custom.is_file() {
            return Err(format!("指定的 winre.wim 不存在: {}", custom.display()));
        }
        if !is_wim_file(custom) {
            return Err(format!(
                "指定的文件不是有效的 WIM 文件: {}",
                custom.display()
            ));
        }
        log(
            LogKind::Ok,
            format!(
                "使用指定的 WinRE 镜像: {}（{}）",
                custom.display(),
                fmt_size(file_size(custom))
            ),
        );
        return Ok(custom.clone());
    }

    if let Some(local) = sysinfo::find_local_wim() {
        if is_wim_file(&local) {
            log(
                LogKind::Ok,
                format!(
                    "使用本地 WinRE 镜像: {}（{}）",
                    local.display(),
                    fmt_size(file_size(&local))
                ),
            );
            return Ok(local);
        }
        log(
            LogKind::Warn,
            format!(
                "本地文件 {} 不是有效的 WIM，已忽略。",
                local.display()
            ),
        );
    }

    if let Some(img) = &opts.install_image {
        if !img.is_file() {
            return Err(format!("安装镜像不存在: {}", img.display()));
        }
        log(
            LogKind::Step,
            format!(
                "本地缺少 winre.wim，尝试从安装镜像提取: {}",
                img.display()
            ),
        );
        let out = sysinfo::recovery_dir().join("Winre.wim");
        let p = extract_winre(img, opts.install_index.max(1), &out, log)?;
        return Ok(p);
    }

    Err("未找到可用的 winre.wim。\n\
         请点击“提取 WinRE”从 Windows 安装镜像（install.wim / install.esd / ISO）提取，\
         或在“修复”页指定一个有效的 winre.wim 文件。"
        .to_string())
}

fn remove_existing_file(path: &Path) {
    if path.exists() {
        if let Ok(meta) = fs::metadata(path) {
            let mut perms = meta.permissions();
            if perms.readonly() {
                perms.set_readonly(false);
                let _ = fs::set_permissions(path, perms);
            }
        }
        let _ = fs::remove_file(path);
    }
}

fn apply_existing_partition_layout(
    part: &RecoveryPart,
    letter: char,
    log: Logger,
) -> Result<(), String> {
    let mut lines = vec![
        format!("select disk {}", part.disk),
        format!("select partition {}", part.partition),
        "remove all noerr".to_string(),
    ];
    let gpt = part.disk_style.eq_ignore_ascii_case("GPT");
    let mut sets_type = false;
    if gpt {
        // Partitions listed as recovery partitions already have the right GPT type GUID;
        // avoid changing the type of a non-empty partition unless it is actually wrong.
        if !part.is_winre_type {
            lines.push(format!("set id={RECOVERY_GUID}"));
            sets_type = true;
        }
        lines.push(format!("gpt attributes={GPT_ATTR}"));
    } else if part.mbr_type != sysinfo::MBR_RECOVERY_TYPE {
        lines.push("set id=27 override".to_string());
        sets_type = true;
    }
    lines.push(format!("assign letter={letter}"));
    let script = lines.join("\n");
    let out = run_diskpart(&script, log)?;
    if !diskpart_failed(&out) {
        return Ok(());
    }
    if gpt && sets_type {
        // A non-empty partition may require `override` when changing the type GUID.
        let retry = script.replace(
            &format!("set id={RECOVERY_GUID}"),
            &format!("set id={RECOVERY_GUID} override"),
        );
        let out2 = run_diskpart(&retry, log)?;
        if !diskpart_failed(&out2) {
            return Ok(());
        }
        return Err(format!(
            "设置恢复分区类型/属性并分配临时盘符失败:\n{}",
            out2.text()
        ));
    }
    Err(format!(
        "设置恢复分区属性并分配临时盘符失败:\n{}",
        out.text()
    ))
}

fn create_recovery_partition(
    info: &SystemInfo,
    size_mb: u32,
    letter: char,
    old_ids: &[(u32, u32)],
    log: Logger,
) -> Result<RecoveryPart, String> {
    let sys_letter = info.system_drive();
    let sys_letter = sys_letter.trim_end_matches(':');
    let disk = info.disk.disk_number;
    let gpt = info.disk.disk_style.eq_ignore_ascii_case("GPT");

    log(
        LogKind::Step,
        format!("压缩 {}（目标 {} MB）…", info.system_drive(), size_mb),
    );
    let shrink_script = format!(
        "select volume {sys_letter}\nshrink desired={size_mb} minimum={size_mb}\n"
    );
    run_diskpart_checked(&shrink_script, log)?;

    log(
        LogKind::Step,
        format!("在磁盘 {disk} 的可用空间创建 {size_mb} MB 恢复分区…"),
    );
    let mut lines = vec![
        format!("select disk {disk}"),
        format!("create partition primary size={size_mb}"),
        "format fs=ntfs quick label=\"Windows RE tools\"".to_string(),
    ];
    if gpt {
        lines.push(format!("set id={RECOVERY_GUID}"));
        lines.push(format!("gpt attributes={GPT_ATTR}"));
    } else {
        lines.push("set id=27".to_string());
    }
    lines.push("remove all noerr".to_string());
    lines.push(format!("assign letter={letter}"));
    let script = lines.join("\n");
    run_diskpart_checked(&script, log)?;

    // Give the storage stack a moment to see the new partition.
    for attempt in 0..6 {
        std::thread::sleep(Duration::from_millis(400));
        if let Ok(parts) = sysinfo::query_recovery_parts() {
            if let Some(p) = parts
                .iter()
                .find(|p| p.disk == disk && p.letter == Some(letter))
            {
                return Ok(p.clone());
            }
            if let Some(p) = parts.iter().find(|p| {
                !old_ids.contains(&(p.disk, p.partition))
                    && p.is_winre_type
                    && p.disk == disk
            }) {
                return Ok(p.clone());
            }
        }
        if attempt == 3 {
            if let Some((d, p)) = sysinfo::query_partition_by_letter(letter) {
                let mut new_part = RecoveryPart {
                    disk: d,
                    partition: p,
                    letter: Some(letter),
                    disk_style: info.disk.disk_style.clone(),
                    ..Default::default()
                };
                // Enrich with size / flags fresh from the recovery list when available.
                if let Ok(parts) = sysinfo::query_recovery_parts() {
                    if let Some(found) = parts
                        .iter()
                        .find(|r| r.disk == d && r.partition == p)
                    {
                        new_part = found.clone();
                    }
                }
                return Ok(new_part);
            }
        }
    }
    if let Some((d, p)) = sysinfo::query_partition_by_letter(letter) {
        return Ok(RecoveryPart {
            disk: d,
            partition: p,
            letter: Some(letter),
            disk_style: info.disk.disk_style.clone(),
            is_winre_type: true,
            ..Default::default()
        });
    }
    Err(format!(
        "恢复分区似乎已创建，但无法定位它的磁盘/分区编号（临时盘符 {letter}:）。\
         请在磁盘管理中检查磁盘 {disk}。"
    ))
}

fn repair_inner(
    opts: &RepairOptions,
    log: Logger,
    state: &mut CleanupState,
) -> Result<String, String> {
    if !sys::is_admin() {
        return Err("需要管理员权限。请点击“以管理员身份重启”后再执行修复。".to_string());
    }

    log(LogKind::Step, "检查系统当前状态…".to_string());
    let mut info = sysinfo::collect();
    log(
        LogKind::Info,
        format!(
            "Windows RE 状态: {}；系统盘 {}，磁盘 {}（{}）",
            info.reagent.status.label(),
            info.system_drive(),
            info.disk.disk_number,
            if info.disk.disk_style.is_empty() {
                "未知"
            } else {
                &info.disk.disk_style
            }
        ),
    );
    if let Some(loc) = &info.reagent.location {
        log(LogKind::Info, format!("当前 WinRE 位置: {loc}"));
    }
    for e in &info.errors {
        log(LogKind::Warn, e.clone());
    }

    // Already enabled and healthy: nothing to do unless a forced redeploy was requested.
    if info.enabled_location_healthy() && !opts.force {
        let loc = info
            .reagent
            .location
            .clone()
            .unwrap_or_else(|| "未知位置".to_string());
        log(
            LogKind::Ok,
            format!("Windows RE 已启用且状态正常（{loc}），无需修复。"),
        );
        return Ok(format!("Windows RE 已启用且状态正常（{loc}），无需修复。"));
    }

    // If WinRE is enabled but broken (or forced), disable it first to clear the old registration.
    if info.reagent.status == ReStatus::Enabled {
        log(
            LogKind::Step,
            "停用旧的 WinRE 注册: reagentc /disable".to_string(),
        );
        match run_reagent(&["/disable"]) {
            Ok(out) => {
                log_output(&out, log);
                if !out.ok() {
                    log(
                        LogKind::Warn,
                        "reagentc /disable 返回非零退出码，将继续尝试重建。".to_string(),
                    );
                }
            }
            Err(e) => log(LogKind::Warn, format!("无法运行 reagentc /disable: {e}")),
        }
        // Refresh state: /disable may have moved winre.wim back to System32\Recovery.
        info = sysinfo::collect();
        if let Some(local) = &info.local_wim {
            log(
                LogKind::Info,
                format!(
                    "重新检查：本地镜像 {}（{}）",
                    local.display(),
                    info.local_wim_size.map(fmt_size).unwrap_or_default()
                ),
            );
        }
    }

    let wim = resolve_wim(opts, log)?;
    let wim_size = file_size(&wim);
    if wim_size == 0 {
        return Err(format!("WinRE 镜像为空: {}", wim.display()));
    }

    let old_ids: Vec<(u32, u32)> = info
        .recovery_parts
        .iter()
        .map(|p| (p.disk, p.partition))
        .collect();

    let existing = choose_existing_partition(&info, wim_size)?;

    let target: (u32, u32);
    let letter: char;

    match existing {
        Some(part) => {
            letter = sys::free_drive_letter()
                .ok_or_else(|| "没有可用的空闲盘符来临时挂载恢复分区。".to_string())?;
            log(
                LogKind::Step,
                format!(
                    "复用恢复分区：磁盘 {} 分区 {}（{}），临时盘符 {letter}:",
                    part.disk,
                    part.partition,
                    part.size_text()
                ),
            );
            if !part.has_volume {
                log(
                    LogKind::Step,
                    "该分区没有可用的 NTFS 卷，执行快速格式化…".to_string(),
                );
                let script = format!(
                    "select disk {}\nselect partition {}\nformat fs=ntfs quick label=\"Windows RE tools\"\n",
                    part.disk, part.partition
                );
                run_diskpart_checked(&script, log)?;
            }
            apply_existing_partition_layout(&part, letter, log)?;
            state.remove_letter = Some((part.disk, part.partition));
            state.letter = Some(letter);
            target = (part.disk, part.partition);
            log(
                LogKind::Ok,
                format!(
                    "恢复分区已就绪：磁盘 {} 分区 {}",
                    target.0, target.1
                ),
            );
        }
        None => {
            if !opts.create_partition {
                return Err(
                    "未找到恢复分区。“仅启用”不会新建分区，请改用“开始修复/重建恢复分区”。"
                        .to_string(),
                );
            }
            let size_mb = opts.partition_size_mb;
            let min_mb = ((wim_size + 48 * MB + MB - 1) / MB).max(300);
            if (size_mb as u64) < min_mb {
                return Err(format!(
                    "分区大小 {size_mb} MB 太小：winre.wim 为 {}，至少需要 {min_mb} MB。",
                    fmt_size(wim_size)
                ));
            }
            if info.disk.disk_style.is_empty() {
                return Err("无法获取系统磁盘信息，不能安全地创建恢复分区。".to_string());
            }
            if info.disk.disk_style.eq_ignore_ascii_case("MBR") && info.disk.partition_count >= 4 {
                return Err(
                    "系统磁盘为 MBR 且已有 4 个主分区，无法再创建主分区。请在现有恢复分区上修复，\
                     或使用第三方分区工具调整分区表。"
                        .to_string(),
                );
            }
            let bl: BitLockerInfo = if info.bitlocker_loading {
                sysinfo::query_bitlocker()
            } else {
                info.bitlocker.clone()
            };
            if bl.protection_on {
                if !opts.suspend_bitlocker {
                    return Err(
                        "BitLocker 保护已开启。修改分区前需要先挂起 BitLocker 保护，\
                         请勾选“自动挂起 BitLocker”或手动运行 manage-bde -protectors -disable C:。"
                            .to_string(),
                    );
                }
                log(
                    LogKind::Step,
                    "BitLocker 保护已开启，先挂起保护（重启计数 2，完成后自动恢复）…".to_string(),
                );
                suspend_bitlocker()?;
                state.bitlocker_suspended = true;
                log(LogKind::Warn, "BitLocker 保护已挂起。".to_string());
            } else if !bl.available {
                if opts.suspend_bitlocker {
                    log(
                        LogKind::Warn,
                        format!(
                            "无法确认 BitLocker 状态（{}），尝试挂起 BitLocker 保护以确保安全…",
                            bl.note
                        ),
                    );
                    match suspend_bitlocker() {
                        Ok(()) => {
                            state.bitlocker_suspended = true;
                            log(
                                LogKind::Warn,
                                "已尝试挂起 BitLocker 保护（系统未启用 BitLocker 时无影响）。"
                                    .to_string(),
                            );
                        }
                        Err(e) => {
                            log(
                                LogKind::Warn,
                                format!(
                                    "未能挂起 BitLocker 保护：{e}。若系统实际开启了 BitLocker，请先手动执行 manage-bde -protectors -disable C: 后再修复。"
                                ),
                            );
                        }
                    }
                } else {
                    log(
                        LogKind::Warn,
                        "无法确认 BitLocker 状态；若系统已开启 BitLocker，新建分区可能要求输入恢复密钥。"
                            .to_string(),
                    );
                }
            }

            letter = sys::free_drive_letter()
                .ok_or_else(|| "没有可用的空闲盘符来临时挂载恢复分区。".to_string())?;
            state.letter = Some(letter);
            let new_part = match create_recovery_partition(&info, size_mb, letter, &old_ids, log) {
                Ok(p) => p,
                Err(e) => {
                    // The partition may exist even though we could not identify it; try to
                    // clean up the temporary drive letter in that case.
                    if let Some((d, p)) = sysinfo::query_partition_by_letter(letter) {
                        state.remove_letter = Some((d, p));
                    }
                    return Err(e);
                }
            };
            state.remove_letter = Some((new_part.disk, new_part.partition));
            state.letter = Some(letter);
            target = (new_part.disk, new_part.partition);
            log(
                LogKind::Ok,
                format!(
                    "恢复分区已创建：磁盘 {} 分区 {}（{}），临时盘符 {letter}:",
                    target.0,
                    target.1,
                    if new_part.size_bytes > 0 {
                        new_part.size_text()
                    } else {
                        format!("{size_mb} MB")
                    }
                ),
            );
        }
    }

    // Copy winre.wim into the recovery partition.
    let root = PathBuf::from(format!("{letter}:\\"));
    let re_dir = root.join("Recovery").join("WindowsRE");
    fs::create_dir_all(&re_dir)
        .map_err(|e| format!("无法创建目录 {}: {e}", re_dir.display()))?;
    let dst = re_dir.join("winre.wim");
    remove_existing_file(&dst);
    log(
        LogKind::Step,
        format!(
            "复制 winre.wim（{}）到恢复分区 {}…",
            fmt_size(wim_size),
            dst.display()
        ),
    );
    fs::copy(&wim, &dst).map_err(|e| {
        format!(
            "复制 winre.wim 到恢复分区失败: {e}\n\
             如果提示空间不足，请在磁盘管理中删除过小的旧恢复分区后重新创建（建议 1024 MB 以上）。"
        )
    })?;
    let copied = file_size(&dst);
    if copied != wim_size {
        return Err(format!(
            "复制后的 winre.wim 大小不一致（源 {}，目标 {}）。",
            fmt_size(wim_size),
            fmt_size(copied)
        ));
    }
    log(LogKind::Ok, "winre.wim 已复制到恢复分区。".to_string());

    // Register the image path and enable WinRE.
    let re_path = format!("{letter}:\\Recovery\\WindowsRE");
    log(
        LogKind::Step,
        format!("注册 WinRE 镜像路径: reagentc /setreimage /path {re_path}"),
    );
    let out = run_reagent(&[
        "/setreimage",
        "/path",
        &re_path,
        "/target",
        &info.windows_dir,
    ])?;
    log_output(&out, log);
    if !out.ok() {
        return Err(format!(
            "reagentc /setreimage 失败（退出码 {}）。",
            out.code
        ));
    }

    log(LogKind::Step, "启用 Windows RE: reagentc /enable".to_string());
    let out = run_reagent(&["/enable"])?;
    log_output(&out, log);
    if !out.ok() {
        return Err(format!(
            "reagentc /enable 失败（退出码 {}）。请查看日志中的 reagentc 输出。",
            out.code
        ));
    }

    // Remove the temporary drive letter and resume BitLocker before verifying the final state.
    state.cleanup(log);

    log(LogKind::Step, "校验修复结果…".to_string());
    let after = sysinfo::query_reagent();
    log(
        LogKind::Info,
        format!("reagentc /info 状态: {}", after.status.label()),
    );
    if let Some(loc) = &after.location {
        log(LogKind::Info, format!("Windows RE 位置: {loc}"));
    }
    if after.status != ReStatus::Enabled {
        return Err(
            "校验未通过：reagentc /info 显示 Windows RE 仍未启用。请查看日志中的 reagentc 输出。"
                .to_string(),
        );
    }
    let loc_ok = after.disk == Some(target.0) && after.partition == Some(target.1);
    if !loc_ok {
        return Err(format!(
            "校验未通过：Windows RE 位置（{}）与目标恢复分区（harddisk{}\\partition{}）不一致。",
            after
                .location
                .clone()
                .unwrap_or_else(|| "未知".to_string()),
            target.0,
            target.1
        ));
    }
    let parts = sysinfo::query_recovery_parts().unwrap_or_default();
    let has_wim = parts
        .iter()
        .any(|r| r.disk == target.0 && r.partition == target.1 && r.has_wim);
    if !has_wim {
        return Err(
            "校验未通过：目标恢复分区中没有找到 \\Recovery\\WindowsRE\\winre.wim。".to_string(),
        );
    }

    let msg = format!(
        "修复完成：Windows RE 已启用，位置 harddisk{}\\partition{}。\n\
         建议稍后重启并进入“疑难解答 → 高级选项”实际验证一次。",
        target.0, target.1
    );
    log(LogKind::Ok, msg.clone());
    Ok(msg)
}

/// Execute the repair flow. Cleanup (temporary drive letter, BitLocker) runs even on failure.
pub fn run_repair(opts: &RepairOptions, log: Logger) -> Result<String, String> {
    let mut state = CleanupState::default();
    let res = repair_inner(opts, log, &mut state);
    state.cleanup(log);
    res
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sysinfo::{ReStatus, ReagentInfo};

    fn output(code: i32, text: &str) -> Output {
        Output {
            code,
            stdout: text.to_string(),
            stderr: String::new(),
        }
    }

    #[test]
    fn validates_wim_magic() {
        let dir = std::env::temp_dir().join(format!("winre-fix-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("good.wim");
        std::fs::write(&good, b"MSWIM\0\0\0rest-of-file").unwrap();
        let bad = dir.join("bad.wim");
        std::fs::write(&bad, b"not a wim").unwrap();
        let empty = dir.join("empty.wim");
        std::fs::write(&empty, b"").unwrap();
        assert!(is_wim_file(&good));
        assert!(!is_wim_file(&bad));
        assert!(!is_wim_file(&empty));
        assert!(!is_wim_file(&dir.join("missing.wim")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_diskpart_errors() {
        assert!(diskpart_failed(&output(1, "anything")));
        assert!(diskpart_failed(&output(
            0,
            "DiskPart has encountered an error: Access is denied."
        )));
        assert!(diskpart_failed(&output(
            0,
            "DiskPart 遇到错误: 参数错误。"
        )));
        assert!(!diskpart_failed(&output(
            0,
            "DiskPart successfully assigned the drive letter or mount point."
        )));
        assert!(!diskpart_failed(&output(0, "DiskPart 已成功分配驱动器号。")));
    }

    #[test]
    fn plan_short_circuits_when_healthy() {
        let part = RecoveryPart {
            disk: 0,
            partition: 4,
            size_bytes: 1024 * MB,
            disk_style: "GPT".into(),
            mbr_type: 0,
            is_winre_type: true,
            letter: None,
            fs: "NTFS".into(),
            has_volume: true,
            has_wim: true,
            wim_size: 600 * MB,
            free_bytes: 300 * MB,
        };
        let mut info = SystemInfo::default();
        info.is_admin = true;
        info.reagent = ReagentInfo {
            status: ReStatus::Enabled,
            location: Some("harddisk0\\partition4".into()),
            disk: Some(0),
            partition: Some(4),
            ..Default::default()
        };
        info.recovery_parts.push(part);
        let opts = RepairOptions::default();
        let plan = describe_plan(&info, &opts);
        assert_eq!(plan.len(), 1);
        assert!(plan[0].contains("无需修改") || plan[0].contains("状态正常"));

        let force = RepairOptions {
            force: true,
            ..Default::default()
        };
        let plan = describe_plan(&info, &force);
        assert!(plan.len() > 1);
    }
}
