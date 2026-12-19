# WinRE 修复工具 (winre-fix)

一个带图形界面（[egui](https://github.com/emilk/egui) / eframe）的 Windows 恢复环境（WinRE）检查与修复工具。参考[《如何在 Windows 11 上重建 WinRE 恢复分区》](https://www.sysgeek.cn/recreate-recovery-partition-windows/)中的思路，把手工执行的 `reagentc`、`diskpart`、`dism` 步骤做成可预览、可校验的一键流程。

## 功能

- **状态总览**
  - 解析 `reagentc /info`：WinRE 是否启用、注册位置（`harddiskX\partitionY`）、原始输出。
  - 检测 `C:\Windows\System32\Recovery\Winre.wim` 是否存在及大小。
  - 枚举恢复分区（GPT 类型 `{de94bba4-06d1-4d40-a16a-bfd50179d6ac}` / MBR 类型 `0x27`），显示大小、文件系统、是否包含 `winre.wim`、是否仍有盘符。
  - 显示系统盘所在磁盘、分区样式（GPT/MBR）、可用空间。
  - 显示 BitLocker 状态（通过 `manage-bde.exe -status` 判断）。
  - 磁盘/分区/卷信息全部通过 Win32 API（`DeviceIoControl`、卷 GUID 枚举）直接读取，不依赖 PowerShell，通常几十毫秒完成。
- **一键修复 / 重建**
  - 自动判断是「复用现有恢复分区」还是「压缩系统盘并新建恢复分区」。
  - 自动解决 `winre.wim` 来源：指定文件 → 本地 `System32\Recovery\Winre.wim` → 从安装镜像提取。
  - 新分区执行：`shrink` → `create partition primary` → `format fs=ntfs quick` → `set id=de94bba4-06d1-4d40-a16a-bfd50179d6ac` → `gpt attributes=0x8000000000000001`（MBR 磁盘写入类型 `27`）→ 临时盘符。
  - 复制 `winre.wim` 到恢复分区 `\Recovery\WindowsRE\winre.wim`，执行 `reagentc /setreimage /path <盘符>:\Recovery\WindowsRE /target C:\Windows` 与 `reagentc /enable`。
  - 完成后移除临时盘符，并重新调用 `reagentc /info` 校验状态与位置；校验不通过会明确报错。
  - 修改分区表前若检测到 BitLocker 保护开启，会通过 `manage-bde -protectors -disable C: -rc 2` 自动挂起保护，结束后 `manage-bde -protectors -enable C:` 恢复；状态未知时也会尝试挂起；失败路径同样执行清理。
  - 执行前弹出确认框，列出预计步骤。
- **仅启用 WinRE**
  - 不新建分区，只针对已有恢复分区重新写入镜像并重新注册（适用于 WinRE 被禁用或注册损坏的情况）。
- **从安装镜像提取 `winre.wim`**
  - 支持 `install.wim`、`install.esd` 和 Windows ISO（通过 `virtdisk.dll` 的 `AttachVirtualDisk` / `DetachVirtualDisk` 原生挂载/卸载 ISO，不依赖 PowerShell）。
  - 通过 `dism /Mount-Image /ReadOnly` 只读挂载，复制 `\Windows\System32\Recovery\winre.wim` 后 `/Discard` 卸载，不修改原镜像。
- **其他**
  - 非管理员启动时只读展示信息，并提供「以管理员身份重启」（UAC）按钮。
  - 支持把 `winre.wim` / `install.wim` / `install.esd` / `.iso` 直接拖入窗口。
  - 操作日志实时显示、可复制/保存，命令原始输出会解码 GBK 后展示（`encoding_rs`）。
  - 信息采集分两阶段：先显示 `reagentc` 状态与磁盘/恢复分区（原生 Win32 读取，通常几十毫秒），再后台补充 BitLocker 状态；外部命令均带超时（`reagentc` 8 秒、`manage-bde` 6 秒、`diskpart` 120 秒、DISM 600 秒），卡住时会被终止并提示，不会无限停留在“正在收集系统信息”。后台线程 panic 或异常退出也会在界面和日志中提示。
  - 不使用 PowerShell（避免部分机器在管理员进程中 PowerShell 启动/执行挂起的问题）。

## 构建与运行

需要 Windows 10/11 与 Rust 工具链（edition 2024）。

```powershell
cargo run --release
```

生成的可执行文件位于 `target\release\winre-fix.exe`。发布模式不带控制台窗口；修复、提取功能需要管理员权限，可在界面右上角点击「以管理员身份重启」。

## 使用建议

1. 以管理员身份启动，等待总览页收集完系统信息。
2. 如果本地缺少 `winre.wim`，先到「提取 WinRE」选择同版本的 `install.wim` / `install.esd` / ISO 提取；也可以在「修复 / 重建」页直接指定安装镜像或 `winre.wim`。
3. 在「修复 / 重建」页检查预计步骤、分区大小（默认 1024 MB）和选项，点击「开始修复」并在确认框中确认。
4. 修复完成后重启，进入「疑难解答 → 高级选项」实际验证一次 WinRE 是否可用。

## 安全说明

- 新建恢复分区会压缩系统盘并写入分区表（`diskpart shrink` / `create partition`）。请提前备份重要数据并保证供电稳定。
- 只在必要时新建分区；检测到可用恢复分区时优先复用。
- 操作的每一步原始命令与输出都写入日志，失败时不会隐藏 `diskpart` / `reagentc` / `dism` 的错误信息。
- 非破坏性检查只读取系统状态；`reagentc /info`、DISM 挂载需要管理员权限。

## 代码结构

| 文件 | 说明 |
| --- | --- |
| `src/main.rs` | 程序入口、eframe 窗口初始化 |
| `src/app.rs` | egui 界面、后台任务消息循环、确认对话框 |
| `src/ops.rs` | 修复流程、DISM 提取、diskpart 脚本、BitLocker（manage-bde）挂起/恢复、清理逻辑 |
| `src/sysinfo.rs` | `reagentc /info` 解析、`manage-bde` 状态解析、信息采集两阶段流程 |
| `src/windisk.rs` | Win32 原生磁盘/卷/恢复分区枚举（`DeviceIoControl`、卷 GUID、`FindFirstVolume`）与 ISO 挂载 |
| `src/cmd.rs` | 带超时的外部命令执行（读取线程不阻塞）、输出编码解码（UTF-8/GBK） |
| `src/sys.rs` | 少量 Win32 FFI：管理员判断、UAC 提权、逻辑盘符、本地时间 |

## 引用文章

https://www.sysgeek.cn/recreate-recovery-partition-windows/
