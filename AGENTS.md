# AGENTS.md

Windows-only Rust GUI app (edition 2024, egui/eframe) for inspecting/repairing WinRE. UI text and log output are Chinese.

## Commands

- Build/run: `cargo run --release` (release has no console via `windows_subsystem = "windows"`).
- Tests: `cargo test`. All tests are pure unit tests with synthetic command output / temp files; they must not require admin or mutate disks.
- Live environment diagnostic (ignored by default): `cargo test collect_timing -- --ignored --nocapture`.

## Architecture

- `src/main.rs`: eframe entrypoint only.
- `src/app.rs`: egui UI, worker threads via `mpsc`, two-phase refresh, confirmation modal, file drag-and-drop.
- `src/sysinfo.rs`: `reagentc /info` and `manage-bde` parsing, `collect_fast()` -> `collect_slow()` phases.
- `src/ops.rs`: repair/extract flow, diskpart script generation, BitLocker suspend/resume, cleanup, plan description.
- `src/windisk.rs`: Win32 `DeviceIoControl` disk/volume enumeration and ISO attach/detach via `virtdisk`.
- `src/cmd.rs`: timeout-bounded process runner with UTF-16/UTF-8/GBK decoding.
- `src/sys.rs`: small Win32 FFI (admin check, UAC relaunch, drive letters, time).

## Constraints / Gotchas

- Do not use PowerShell: disk/volume inspection and ISO mounting intentionally use native Win32 APIs to avoid hangs in elevated processes.
- All external tool calls (`reagentc`, `diskpart`, `dism`, `manage-bde`) go through `cmd::run_timeout` with a timeout; keep stdout/stderr drained on threads.
- Repair invariant: any temporary drive letter or suspended BitLocker must be cleaned up on both success and failure paths (`CleanupState::cleanup`, called even when `repair_inner` errors).
- CLI tool output is localized: parsers must handle both English and Chinese output; `decode` handles UTF-16LE, UTF-8, and GBK.
- UI font is loaded from Windows system fonts (`C:\Windows\Fonts\msyh.ttc` etc.) in `app::setup_style`.
- `README.md` is user-facing Chinese documentation; keep it in sync if user-visible behavior changes.
