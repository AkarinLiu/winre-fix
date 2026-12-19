//! egui front-end for the WinRE repair tool.

use crate::ops::{self, LogKind, RepairOptions};
use crate::sys;
use crate::sysinfo::{self, fmt_size, ReStatus, SystemInfo};
use eframe::egui::{
    self, Align, Color32, CornerRadius, FontData, FontDefinitions, FontFamily, FontId, Frame,
    Layout, Margin, RichText, ScrollArea, Stroke, TextStyle, Vec2,
};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::thread;

const BG: Color32 = Color32::from_rgb(13, 17, 23);
const PANEL: Color32 = Color32::from_rgb(20, 25, 34);
const CARD: Color32 = Color32::from_rgb(25, 31, 43);
const CARD_BORDER: Color32 = Color32::from_rgb(46, 56, 74);
const ACCENT: Color32 = Color32::from_rgb(88, 166, 255);
const BLUE_BTN: Color32 = Color32::from_rgb(31, 111, 235);
const GREEN: Color32 = Color32::from_rgb(63, 185, 80);
const AMBER: Color32 = Color32::from_rgb(210, 153, 34);
const RED: Color32 = Color32::from_rgb(248, 81, 73);
const TEXT: Color32 = Color32::from_rgb(230, 237, 243);
const MUTED: Color32 = Color32::from_rgb(139, 148, 158);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Overview,
    Repair,
    Extract,
    Logs,
}

enum WorkerMsg {
    Log(LogKind, String),
    Done(Result<String, String>),
    /// System information snapshot; the bool is true when this is the final snapshot.
    Info(Box<SystemInfo>, bool),
    RefreshFailed(String),
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "未知内部错误".to_string()
    }
}

struct LogLine {
    time: String,
    kind: LogKind,
    text: String,
}

struct Banner {
    ok: bool,
    text: String,
}

#[derive(Clone)]
struct ConfirmData {
    opts: RepairOptions,
    plan: Vec<String>,
    only_enable: bool,
}

pub struct WinreFixApp {
    info: Option<SystemInfo>,
    rx: Option<Receiver<WorkerMsg>>,
    busy: Option<String>,
    progress: String,
    refreshing: bool,
    tab: Tab,
    is_admin: bool,
    logs: Vec<LogLine>,

    // Repair form
    custom_wim: String,
    install_image: String,
    install_index: u32,
    partition_size_mb: u32,
    suspend_bitlocker: bool,
    force_redeploy: bool,

    // Extract form
    extract_image: String,
    extract_index: u32,
    extract_out: String,

    // UI state
    confirm: Option<ConfirmData>,
    banner: Option<Banner>,
    show_raw_reagent: bool,
    log_autoscroll: bool,
}

impl WinreFixApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        setup_style(&cc.egui_ctx);
        let is_admin = sys::is_admin();
        let mut app = Self {
            info: None,
            rx: None,
            busy: None,
            progress: String::new(),
            refreshing: false,
            tab: Tab::Overview,
            is_admin,
            logs: Vec::new(),
            custom_wim: String::new(),
            install_image: String::new(),
            install_index: 1,
            partition_size_mb: 1024,
            suspend_bitlocker: true,
            force_redeploy: false,
            extract_image: String::new(),
            extract_index: 1,
            extract_out: sysinfo::recovery_dir()
                .join("Winre.wim")
                .to_string_lossy()
                .to_string(),
            confirm: None,
            banner: None,
            show_raw_reagent: false,
            log_autoscroll: true,
        };
        app.push_log(
            LogKind::Info,
            format!(
                "WinRE 修复工具 v{} 已启动（{}）。",
                env!("CARGO_PKG_VERSION"),
                if is_admin {
                    "管理员"
                } else {
                    "非管理员，只读模式"
                }
            ),
        );
        app.start_refresh(&cc.egui_ctx);
        app
    }

    fn push_log(&mut self, kind: LogKind, text: impl AsRef<str>) {
        if self.logs.len() > 5000 {
            self.logs.drain(..1000);
        }
        self.logs.push(LogLine {
            time: sys::now_hms(),
            kind,
            text: text.as_ref().to_string(),
        });
    }

    fn logs_text(&self) -> String {
        self.logs
            .iter()
            .map(|l| format!("[{}] {}", l.time, l.text))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn start_refresh(&mut self, ctx: &egui::Context) {
        if self.busy.is_some() || self.refreshing {
            return;
        }
        self.refreshing = true;
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx = ctx.clone();
        thread::spawn(move || {
            // Phase 1: fast data (reagentc + disk/partition layout). Show it immediately.
            let fast = std::panic::catch_unwind(sysinfo::collect_fast);
            let mut info = match fast {
                Ok(info) => info,
                Err(payload) => {
                    let _ = tx.send(WorkerMsg::RefreshFailed(format!(
                        "收集系统信息时发生内部错误: {}",
                        panic_message(payload)
                    )));
                    ctx.request_repaint();
                    return;
                }
            };
            let need_slow = info.bitlocker_loading;
            let _ = tx.send(WorkerMsg::Info(Box::new(info.clone()), !need_slow));
            ctx.request_repaint();

            // Phase 2: slow, timeout-bounded query (BitLocker state via manage-bde).
            if need_slow {
                let slow = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    sysinfo::collect_slow(&mut info);
                }));
                match slow {
                    Ok(()) => {
                        let _ = tx.send(WorkerMsg::Info(Box::new(info), true));
                    }
                    Err(payload) => {
                        let _ = tx.send(WorkerMsg::RefreshFailed(format!(
                            "检测 BitLocker 时发生内部错误: {}",
                            panic_message(payload)
                        )));
                    }
                }
                ctx.request_repaint();
            }
        });
    }

    fn start_op<F>(&mut self, ctx: &egui::Context, label: &str, f: F)
    where
        F: FnOnce(&mut dyn FnMut(LogKind, String)) -> Result<String, String> + Send + 'static,
    {
        if self.busy.is_some() || self.refreshing {
            return;
        }
        self.banner = None;
        self.busy = Some(label.to_string());
        self.progress = label.to_string();
        self.tab = Tab::Logs;
        self.push_log(LogKind::Step, &format!("开始：{label}"));
        let (tx, rx) = mpsc::channel();
        self.rx = Some(rx);
        let ctx2 = ctx.clone();
        thread::spawn(move || {
            let mut log = |kind: LogKind, text: String| {
                let _ = tx.send(WorkerMsg::Log(kind, text));
                ctx2.request_repaint();
            };
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(&mut log)));
            let res = match res {
                Ok(r) => r,
                Err(payload) => Err(format!(
                    "操作过程中发生内部错误: {}",
                    panic_message(payload)
                )),
            };
            let _ = tx.send(WorkerMsg::Done(res));
            ctx2.request_repaint();
        });
    }

    fn poll_messages(&mut self, ctx: &egui::Context) {
        let mut msgs = Vec::new();
        let mut disconnected = false;
        if let Some(rx) = &self.rx {
            loop {
                match rx.try_recv() {
                    Ok(m) => msgs.push(m),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if msgs.is_empty() && !disconnected {
            return;
        }
        let mut need_refresh = false;
        let mut channel_done = false;
        for m in msgs {
            match m {
                WorkerMsg::Log(kind, text) => {
                    self.push_log(kind, &text);
                    if kind == LogKind::Step {
                        self.progress = text;
                    }
                }
                WorkerMsg::Info(info, done) => {
                    let errors = info.errors.clone();
                    self.info = Some(*info);
                    if done {
                        self.refreshing = false;
                        channel_done = true;
                        for e in errors {
                            self.push_log(LogKind::Warn, format!("系统信息：{e}"));
                        }
                    }
                }
                WorkerMsg::RefreshFailed(text) => {
                    self.refreshing = false;
                    channel_done = true;
                    self.push_log(LogKind::Err, &text);
                    self.banner = Some(Banner {
                        ok: false,
                        text,
                    });
                }
                WorkerMsg::Done(res) => {
                    self.busy = None;
                    self.progress.clear();
                    channel_done = true;
                    match res {
                        Ok(msg) => {
                            if !msg.is_empty() {
                                self.banner = Some(Banner { ok: true, text: msg });
                            }
                        }
                        Err(e) => {
                            self.push_log(LogKind::Err, &format!("操作失败：{e}"));
                            self.banner = Some(Banner { ok: false, text: e });
                        }
                    }
                    need_refresh = true;
                }
            }
        }
        if channel_done {
            self.rx = None;
        } else if disconnected {
            // Channel closed without a final message: the worker thread died unexpectedly.
            self.rx = None;
            if self.refreshing {
                self.refreshing = false;
                let text = "后台刷新线程意外结束，请点击“刷新信息”重试。".to_string();
                self.push_log(LogKind::Err, &text);
                self.banner = Some(Banner { ok: false, text });
            }
            if self.busy.is_some() {
                self.busy = None;
                self.progress.clear();
                let text = "后台任务意外结束，请查看日志后重试。".to_string();
                self.push_log(LogKind::Err, &text);
                self.banner = Some(Banner { ok: false, text });
            }
        }
        if need_refresh && !self.refreshing && self.busy.is_none() {
            self.start_refresh(ctx);
        }
    }

    fn build_options(&self, only_enable: bool) -> RepairOptions {
        let custom = self.custom_wim.trim();
        let image = self.install_image.trim();
        RepairOptions {
            custom_wim: if custom.is_empty() {
                None
            } else {
                Some(PathBuf::from(custom))
            },
            install_image: if image.is_empty() {
                None
            } else {
                Some(PathBuf::from(image))
            },
            install_index: self.install_index.max(1),
            partition_size_mb: self.partition_size_mb.max(300),
            create_partition: !only_enable,
            suspend_bitlocker: self.suspend_bitlocker,
            force: self.force_redeploy,
        }
    }

    fn validate_options(&self, opts: &RepairOptions) -> Result<(), String> {
        if !self.is_admin {
            return Err("当前不是管理员，无法执行修复。请点击“以管理员身份重启”。".to_string());
        }
        if let Some(c) = &opts.custom_wim {
            if !c.is_file() {
                return Err(format!("指定的 winre.wim 不存在：{}", c.display()));
            }
        }
        if let Some(img) = &opts.install_image {
            if !img.is_file() {
                return Err(format!("安装镜像不存在：{}", img.display()));
            }
        }
        if opts.partition_size_mb < 300 {
            return Err("恢复分区大小至少为 300 MB（建议 1024 MB）。".to_string());
        }
        Ok(())
    }

    fn on_repair_clicked(&mut self, _ctx: &egui::Context, only_enable: bool) {
        let Some(info) = self.info.clone() else {
            self.banner = Some(Banner {
                ok: false,
                text: "系统信息尚未加载完成，请稍候再试。".to_string(),
            });
            return;
        };
        let opts = self.build_options(only_enable);
        if let Err(e) = self.validate_options(&opts) {
            self.banner = Some(Banner { ok: false, text: e });
            return;
        }
        let plan = ops::describe_plan(&info, &opts);
        self.confirm = Some(ConfirmData {
            opts,
            plan,
            only_enable,
        });
    }

    fn on_extract_clicked(&mut self, ctx: &egui::Context) {
        let image = self.extract_image.trim().to_string();
        let out = self.extract_out.trim().to_string();
        let index = self.extract_index.max(1);
        if image.is_empty() {
            self.banner = Some(Banner {
                ok: false,
                text: "请选择安装镜像文件（install.wim / install.esd / ISO）。".to_string(),
            });
            return;
        }
        let image_path = PathBuf::from(&image);
        if !image_path.is_file() {
            self.banner = Some(Banner {
                ok: false,
                text: format!("安装镜像不存在：{image}"),
            });
            return;
        }
        if out.is_empty() {
            self.banner = Some(Banner {
                ok: false,
                text: "请填写 winre.wim 的输出路径。".to_string(),
            });
            return;
        }
        if !self.is_admin {
            self.banner = Some(Banner {
                ok: false,
                text: "DISM 挂载映像需要管理员权限，请点击“以管理员身份重启”。".to_string(),
            });
            return;
        }
        let out_path = PathBuf::from(out);
        self.start_op(ctx, "提取 winre.wim", move |log| {
            let p = ops::extract_winre(&image_path, index, &out_path, log)?;
            let size = std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            Ok(format!(
                "提取完成：{}（{}）",
                p.display(),
                fmt_size(size)
            ))
        });
    }

    fn handle_dropped(&mut self, path: PathBuf) {
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        if ext == "wim" && name.contains("winre") {
            self.custom_wim = path.to_string_lossy().to_string();
            self.banner = Some(Banner {
                ok: true,
                text: format!("已选择 WinRE 镜像：{}", path.display()),
            });
            if self.tab == Tab::Overview {
                self.tab = Tab::Repair;
            }
        } else if ext == "wim" || ext == "esd" || ext == "iso" {
            let s = path.to_string_lossy().to_string();
            self.install_image = s.clone();
            self.extract_image = s;
            self.banner = Some(Banner {
                ok: true,
                text: format!("已选择安装镜像：{}", path.display()),
            });
            if self.tab == Tab::Overview {
                self.tab = Tab::Repair;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Styling helpers
// ---------------------------------------------------------------------------

fn setup_style(ctx: &egui::Context) {
    // Load a CJK-capable system font so Chinese UI text renders properly.
    let candidates = [
        "C:\\Windows\\Fonts\\msyh.ttc",
        "C:\\Windows\\Fonts\\msyh.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\simsun.ttc",
        "C:\\Windows\\Fonts\\Deng.ttf",
    ];
    let mut fonts = FontDefinitions::default();
    for path in candidates {
        if let Ok(bytes) = std::fs::read(path) {
            if bytes.is_empty() {
                continue;
            }
            fonts
                .font_data
                .insert("cjk".to_string(), Arc::new(FontData::from_owned(bytes)));
            if let Some(family) = fonts.families.get_mut(&FontFamily::Proportional) {
                family.push("cjk".to_string());
            }
            if let Some(family) = fonts.families.get_mut(&FontFamily::Monospace) {
                family.push("cjk".to_string());
            }
            break;
        }
    }
    ctx.set_fonts(fonts);

    ctx.set_theme(egui::ThemePreference::Dark);
    ctx.all_styles_mut(|style| {
        let mut v = egui::Visuals::dark();
        v.panel_fill = BG;
        v.window_fill = PANEL;
        v.window_stroke = Stroke::new(1.0, CARD_BORDER);
        v.faint_bg_color = CARD;
        v.extreme_bg_color = Color32::from_rgb(10, 14, 20);
        v.hyperlink_color = ACCENT;
        v.selection.bg_fill = Color32::from_rgba_unmultiplied(88, 166, 255, 90);
        v.selection.stroke = Stroke::new(1.0, ACCENT);

        v.widgets.noninteractive.bg_fill = PANEL;
        v.widgets.noninteractive.weak_bg_fill = PANEL;
        v.widgets.noninteractive.bg_stroke = Stroke::new(1.0, CARD_BORDER);
        v.widgets.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.noninteractive.corner_radius = CornerRadius::same(6);

        v.widgets.inactive.bg_fill = Color32::from_rgb(36, 45, 60);
        v.widgets.inactive.weak_bg_fill = Color32::from_rgb(36, 45, 60);
        v.widgets.inactive.bg_stroke = Stroke::new(1.0, CARD_BORDER);
        v.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.inactive.corner_radius = CornerRadius::same(7);

        v.widgets.hovered.bg_fill = Color32::from_rgb(48, 60, 82);
        v.widgets.hovered.weak_bg_fill = Color32::from_rgb(48, 60, 82);
        v.widgets.hovered.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        v.widgets.hovered.corner_radius = CornerRadius::same(7);

        v.widgets.active.bg_fill = Color32::from_rgb(56, 72, 100);
        v.widgets.active.weak_bg_fill = Color32::from_rgb(56, 72, 100);
        v.widgets.active.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
        v.widgets.active.corner_radius = CornerRadius::same(7);

        v.widgets.open.bg_fill = Color32::from_rgb(40, 50, 68);
        v.widgets.open.weak_bg_fill = Color32::from_rgb(40, 50, 68);
        v.widgets.open.bg_stroke = Stroke::new(1.0, ACCENT);
        v.widgets.open.fg_stroke = Stroke::new(1.0, TEXT);
        v.widgets.open.corner_radius = CornerRadius::same(7);

        style.visuals = v;
        style.text_styles = [
            (
                TextStyle::Heading,
                FontId::new(23.0, FontFamily::Proportional),
            ),
            (TextStyle::Body, FontId::new(14.5, FontFamily::Proportional)),
            (
                TextStyle::Button,
                FontId::new(14.0, FontFamily::Proportional),
            ),
            (
                TextStyle::Small,
                FontId::new(12.0, FontFamily::Proportional),
            ),
            (TextStyle::Monospace, FontId::new(13.0, FontFamily::Monospace)),
        ]
        .into();
        style.spacing.item_spacing = Vec2::new(8.0, 8.0);
        style.spacing.button_padding = Vec2::new(12.0, 6.0);
        style.spacing.interact_size.y = 28.0;
    });
}

fn accent_button(text: &str, enabled: bool) -> egui::Button<'static> {
    egui::Button::new(
        RichText::new(text)
            .color(if enabled { Color32::WHITE } else { MUTED })
            .strong(),
    )
    .fill(if enabled {
        BLUE_BTN
    } else {
        Color32::from_rgb(38, 46, 60)
    })
    .stroke(Stroke::new(
        1.0,
        if enabled { ACCENT } else { CARD_BORDER },
    ))
    .corner_radius(8)
    .min_size(Vec2::new(0.0, 34.0))
}

fn secondary_button(text: &str) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text).color(TEXT))
        .fill(Color32::from_rgb(35, 43, 58))
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(8)
        .min_size(Vec2::new(0.0, 32.0))
}

fn card(ui: &mut egui::Ui, title: &str, add_contents: impl FnOnce(&mut egui::Ui)) {
    Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, CARD_BORDER))
        .corner_radius(10)
        .inner_margin(Margin::same(14))
        .outer_margin(Margin::symmetric(0, 5))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new(title).size(15.5).strong().color(TEXT));
            ui.add_space(4.0);
            add_contents(ui);
        });
}

fn status_chip(ui: &mut egui::Ui, text: &str, color: Color32) {
    Frame::new()
        .fill(color.gamma_multiply(0.16))
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.5)))
        .corner_radius(20)
        .inner_margin(Margin::symmetric(9, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(12.0).color(color).strong());
        });
}

fn kv(ui: &mut egui::Ui, key: &str, value: &str) {
    ui.horizontal_wrapped(|ui| {
        ui.label(RichText::new(key).color(MUTED).size(12.5));
        ui.label(RichText::new(value).color(TEXT).size(13.0));
    });
}

fn log_color(kind: LogKind) -> Color32 {
    match kind {
        LogKind::Info => Color32::from_rgb(205, 214, 226),
        LogKind::Step => ACCENT,
        LogKind::Ok => GREEN,
        LogKind::Warn => AMBER,
        LogKind::Err => RED,
        LogKind::Cmd => Color32::from_rgb(150, 160, 174),
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push('…');
        out
    }
}

// ---------------------------------------------------------------------------
// eframe::App
// ---------------------------------------------------------------------------

impl eframe::App for WinreFixApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.poll_messages(&ctx);

        // Accept dropped files: winre.wim -> custom source, install.wim/esd/iso -> install image.
        let dropped = ctx.input(|i| i.raw.dropped_files.clone());
        for f in dropped {
            let path = f.path().to_path_buf();
            if !path.as_os_str().is_empty() {
                self.handle_dropped(path);
            }
        }

        if self.busy.is_some() || self.refreshing {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        egui::Panel::top("top_panel")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(20, 12))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(34, 42, 56))),
            )
            .show(ui, |ui| {
                self.show_top_bar(ui, &ctx);
            });

        if !self.is_admin {
            let mut elevate = false;
            egui::Panel::top("admin_warning")
                .frame(
                    Frame::new()
                        .fill(AMBER.gamma_multiply(0.10))
                        .inner_margin(Margin::symmetric(20, 7)),
                )
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                "当前以非管理员身份运行：可以查看磁盘状态，但无法读取 reagentc 信息或执行修复/提取。",
                            )
                            .color(AMBER)
                            .size(13.0),
                        );
                        if ui.add(secondary_button("以管理员身份重启")).clicked() {
                            elevate = true;
                        }
                    });
                });
            if elevate {
                match sys::relaunch_elevated() {
                    Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                    Err(e) => self.banner = Some(Banner { ok: false, text: e }),
                }
            }
        }

        egui::Panel::bottom("status_panel")
            .frame(
                Frame::new()
                    .fill(PANEL)
                    .inner_margin(Margin::symmetric(20, 7))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(34, 42, 56))),
            )
            .show(ui, |ui| {
                self.show_status_bar(ui);
            });

        egui::CentralPanel::default()
            .frame(
                Frame::new()
                    .fill(BG)
                    .inner_margin(Margin::symmetric(20, 14)),
            )
            .show(ui, |ui| {
                self.show_banner(ui);
                match self.tab {
                    Tab::Overview => self.show_overview(ui),
                    Tab::Repair => self.show_repair(ui),
                    Tab::Extract => self.show_extract(ui),
                    Tab::Logs => self.show_logs(ui),
                }
            });

        self.show_confirm_modal(&ctx);
    }
}

impl WinreFixApp {
    fn show_banner(&mut self, ui: &mut egui::Ui) {
        let Some(banner) = &self.banner else {
            return;
        };
        let (color, bg_mul) = if banner.ok { (GREEN, 0.12) } else { (RED, 0.12) };
        let text = banner.text.clone();
        let ok = banner.ok;
        let mut dismiss = false;
        Frame::new()
            .fill(color.gamma_multiply(bg_mul))
            .stroke(Stroke::new(1.0, color.gamma_multiply(0.45)))
            .corner_radius(8)
            .inner_margin(Margin::symmetric(14, 9))
            .outer_margin(Margin::symmetric(0, 4))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal_wrapped(|ui| {
                    ui.label(
                        RichText::new(if ok { "成功" } else { "失败" })
                            .color(color)
                            .strong()
                            .size(13.0),
                    );
                    ui.label(RichText::new(text).color(TEXT).size(13.5));
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.small_button("关闭").clicked() {
                            dismiss = true;
                        }
                    });
                });
            });
        if dismiss {
            self.banner = None;
        }
    }

    fn show_top_bar(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let mut do_refresh = false;
        let mut do_elevate = false;
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new("WinRE 修复工具").size(21.0).strong().color(TEXT));
                ui.label(
                    RichText::new("Windows 恢复环境检查、提取与重建")
                        .size(12.0)
                        .color(MUTED),
                );
            });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.is_admin {
                    if ui.add(accent_button("以管理员身份重启", true)).clicked() {
                        do_elevate = true;
                    }
                }
                if self.is_admin {
                    status_chip(ui, "管理员", GREEN);
                } else {
                    status_chip(ui, "非管理员", RED);
                }
                let can_refresh = self.busy.is_none() && !self.refreshing;
                if ui
                    .add_enabled(can_refresh, secondary_button("刷新信息"))
                    .clicked()
                {
                    do_refresh = true;
                }
                if self.refreshing || self.busy.is_some() {
                    ui.spinner();
                }
            });
        });
        ui.add_space(8.0);
        let mut new_tab = None;
        ui.horizontal(|ui| {
            for (tab, label) in [
                (Tab::Overview, "总览"),
                (Tab::Repair, "修复 / 重建"),
                (Tab::Extract, "提取 WinRE"),
                (Tab::Logs, "日志"),
            ] {
                let selected = self.tab == tab;
                let btn = egui::Button::selectable(selected, RichText::new(label).size(14.0))
                    .corner_radius(8)
                    .min_size(Vec2::new(112.0, 32.0));
                if ui.add(btn).clicked() {
                    new_tab = Some(tab);
                }
            }
        });
        if let Some(t) = new_tab {
            self.tab = t;
        }
        if do_refresh {
            self.start_refresh(ctx);
        }
        if do_elevate {
            match sys::relaunch_elevated() {
                Ok(()) => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
                Err(e) => self.banner = Some(Banner { ok: false, text: e }),
            }
        }
    }

    fn show_status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if let Some(label) = &self.busy {
                ui.spinner();
                ui.label(
                    RichText::new(format!("{label}…"))
                        .color(ACCENT)
                        .size(12.5),
                );
                if !self.progress.is_empty() && self.progress != *label {
                    let last = self.progress.lines().last().unwrap_or("").trim();
                    if !last.is_empty() {
                        ui.label(
                            RichText::new(truncate_chars(last, 90))
                                .color(MUTED)
                                .size(12.0),
                        );
                    }
                }
            } else if self.refreshing {
                ui.spinner();
                ui.label(RichText::new("正在读取系统信息…").color(MUTED).size(12.5));
            } else {
                ui.label(RichText::new("就绪").color(GREEN).size(12.5));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(format!(
                        "日志 {} 条 · v{}",
                        self.logs.len(),
                        env!("CARGO_PKG_VERSION")
                    ))
                    .color(MUTED)
                    .size(12.0),
                );
            });
        });
    }

    fn show_overview(&mut self, ui: &mut egui::Ui) {
        let Some(info) = self.info.clone() else {
            ui.add_space(90.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.add_space(8.0);
                ui.label(RichText::new("正在收集系统信息…").color(MUTED));
            });
            return;
        };
        let busy = self.busy.is_some() || self.refreshing;
        let ready = info.is_admin && !busy;

        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.columns(2, |cols| {
                    card(&mut cols[0], "Windows RE 状态", |ui| {
                        ui.horizontal_wrapped(|ui| {
                            let (label, color) = match info.reagent.status {
                                ReStatus::Enabled => ("已启用", GREEN),
                                ReStatus::Disabled => ("已禁用", RED),
                                ReStatus::Unknown => ("未知", MUTED),
                            };
                            status_chip(ui, label, color);
                            if info.reagent.status == ReStatus::Enabled {
                                if info.enabled_location_healthy() {
                                    status_chip(ui, "状态正常", GREEN);
                                } else {
                                    status_chip(ui, "注册异常", AMBER);
                                }
                            }
                        });
                        ui.add_space(4.0);
                        kv(
                            ui,
                            "位置",
                            info.reagent.location.as_deref().unwrap_or("未注册"),
                        );
                        if let Some(err) = &info.reagent.error {
                            ui.add_space(2.0);
                            let first = err.lines().next().unwrap_or("").trim();
                            ui.label(RichText::new(first).color(AMBER).size(12.0));
                            if !info.is_admin {
                                ui.label(
                                    RichText::new("提示：读取 reagentc 状态需要管理员权限。")
                                        .color(MUTED)
                                        .size(12.0),
                                );
                            }
                        }
                        ui.add_space(4.0);
                        let label = if self.show_raw_reagent {
                            "隐藏 reagentc /info 原始输出"
                        } else {
                            "查看 reagentc /info 原始输出"
                        };
                        if ui.button(label).clicked() {
                            self.show_raw_reagent = !self.show_raw_reagent;
                        }
                        if self.show_raw_reagent {
                            let raw = if info.reagent.raw.trim().is_empty() {
                                "（无输出）".to_string()
                            } else {
                                info.reagent.raw.trim().to_string()
                            };
                            Frame::new()
                                .fill(Color32::from_rgb(10, 14, 20))
                                .stroke(Stroke::new(1.0, CARD_BORDER))
                                .corner_radius(6)
                                .inner_margin(Margin::same(10))
                                .show(ui, |ui| {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(raw)
                                                .monospace()
                                                .size(12.0)
                                                .color(Color32::from_rgb(200, 210, 225)),
                                        )
                                        .selectable(true),
                                    );
                                });
                        }
                    });

                    card(&mut cols[0], "恢复分区", |ui| {
                        if info.recovery_parts.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "未找到恢复分区", AMBER);
                            });
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(
                                    "“重置此电脑”和 WinRE 启动修复将不可用。可使用“一键修复”自动新建恢复分区。",
                                )
                                .color(MUTED)
                                .size(12.5),
                            );
                        } else {
                            for r in &info.recovery_parts {
                                ui.horizontal_wrapped(|ui| {
                                    ui.label(
                                        RichText::new(format!(
                                            "磁盘 {} 分区 {}",
                                            r.disk, r.partition
                                        ))
                                        .strong()
                                        .color(TEXT)
                                        .size(13.0),
                                    );
                                    ui.label(
                                        RichText::new(format!(
                                            "· {} · {}",
                                            r.size_text(),
                                            if r.fs.is_empty() {
                                                "未知文件系统".to_string()
                                            } else {
                                                r.fs.clone()
                                            }
                                        ))
                                        .color(MUTED)
                                        .size(12.5),
                                    );
                                });
                                ui.horizontal_wrapped(|ui| {
                                    if r.is_winre_type {
                                        status_chip(ui, "类型正确", GREEN);
                                    } else {
                                        status_chip(ui, "类型需修正", AMBER);
                                    }
                                    if r.has_wim {
                                        status_chip(ui, "包含 winre.wim", GREEN);
                                    } else {
                                        status_chip(ui, "缺少 winre.wim", AMBER);
                                    }
                                    if let Some(l) = r.letter {
                                        status_chip(ui, &format!("盘符 {l}:"), AMBER);
                                    }
                                });
                                ui.add_space(4.0);
                            }
                        }
                    });

                    card(&mut cols[1], "WinRE 镜像 (winre.wim)", |ui| {
                        let local_default = sysinfo::recovery_dir().join("Winre.wim");
                        if let Some(w) = &info.local_wim {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "本地镜像存在", GREEN);
                            });
                            ui.add_space(2.0);
                            kv(ui, "路径", &w.display().to_string());
                            kv(
                                ui,
                                "大小",
                                &info.local_wim_size.map(fmt_size).unwrap_or_default(),
                            );
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "本地未找到 winre.wim", AMBER);
                            });
                            ui.add_space(2.0);
                            ui.label(
                                RichText::new(format!(
                                    "通常位于 {}。可从 Windows 安装镜像（install.wim / install.esd / ISO）中提取，或从同版本系统复制。",
                                    local_default.display()
                                ))
                                .color(MUTED)
                                .size(12.5),
                            );
                            ui.add_space(2.0);
                            if ui.button("前往“提取 WinRE”").clicked() {
                                self.tab = Tab::Extract;
                            }
                        }
                    });

                    card(&mut cols[1], "系统盘与 BitLocker", |ui| {
                        let d = &info.disk;
                        if d.disk_style.is_empty() {
                            ui.colored_label(AMBER, "无法读取系统磁盘信息");
                        } else {
                            kv(
                                ui,
                                "系统盘",
                                &format!(
                                    "{}（磁盘 {} 分区 {}）",
                                    info.system_drive(),
                                    d.disk_number,
                                    d.part_number
                                ),
                            );
                            kv(
                                ui,
                                "磁盘信息",
                                &format!("{} · {}", d.disk_style, fmt_size(d.disk_size)),
                            );
                            kv(ui, "系统盘可用空间", &fmt_size(d.free_bytes));
                        }
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            if info.bitlocker_loading {
                                status_chip(ui, "正在检测 BitLocker…", MUTED);
                            } else if info.bitlocker.available {
                                if info.bitlocker.protection_on {
                                    status_chip(ui, "BitLocker 保护已开启", AMBER);
                                } else {
                                    status_chip(ui, "BitLocker 保护未开启", GREEN);
                                }
                            } else {
                                status_chip(ui, "BitLocker 状态未知", MUTED);
                            }
                        });
                        if !info.bitlocker_loading && !info.bitlocker.available {
                            ui.label(
                                RichText::new(if info.is_admin {
                                    "无法检测 BitLocker 状态（查询失败或超时，也可能系统不支持）。"
                                } else {
                                    "检测 BitLocker 状态需要管理员权限。"
                                })
                                .color(MUTED)
                                .size(12.0),
                            );
                        }
                    });
                });

                let shown_errors: Vec<&String> = info
                    .errors
                    .iter()
                    .filter(|e| !e.starts_with("reagentc /info:"))
                    .collect();
                if !shown_errors.is_empty() {
                    ui.add_space(2.0);
                    card(ui, "系统信息提示", |ui| {
                        for e in shown_errors {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("· {e}")).color(AMBER).size(12.5),
                                );
                            });
                        }
                    });
                }

                ui.add_space(2.0);
                card(ui, "快速操作", |ui| {
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .add_enabled(ready, accent_button("一键修复", ready))
                            .on_disabled_hover_text("需要管理员权限，且系统信息已加载完成")
                            .clicked()
                        {
                            self.on_repair_clicked(ui.ctx(), false);
                        }
                        if ui
                            .add_enabled(ready, secondary_button("仅启用 WinRE"))
                            .on_disabled_hover_text("需要管理员权限，且系统信息已加载完成")
                            .clicked()
                        {
                            self.on_repair_clicked(ui.ctx(), true);
                        }
                        if ui.add(secondary_button("重建恢复分区…")).clicked() {
                            self.tab = Tab::Repair;
                        }
                        if ui.add(secondary_button("提取 WinRE 镜像…")).clicked() {
                            self.tab = Tab::Extract;
                        }
                    });
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(
                            "一键修复会自动判断：复用现有恢复分区，或压缩系统盘新建恢复分区；随后写入 winre.wim 并执行 reagentc 注册。执行前会显示确认步骤。",
                        )
                        .color(MUTED)
                        .size(12.5),
                    );
                    if !info.is_admin {
                        ui.add_space(2.0);
                        ui.colored_label(
                            AMBER,
                            "当前不是管理员，修复操作不可用。请点击右上角“以管理员身份重启”。",
                        );
                    }
                });
            });
    }

    fn show_repair(&mut self, ui: &mut egui::Ui) {
        let info = self.info.clone();
        let busy = self.busy.is_some() || self.refreshing;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                card(ui, "1. WinRE 镜像来源", |ui| {
                    if let Some(info) = &info {
                        if let Some(w) = &info.local_wim {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "本地镜像存在", GREEN);
                                ui.label(
                                    RichText::new(format!(
                                        "{}（{}）",
                                        w.display(),
                                        info.local_wim_size.map(fmt_size).unwrap_or_default()
                                    ))
                                    .color(MUTED)
                                    .size(12.5),
                                );
                            });
                        } else {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "本地未找到 winre.wim", AMBER);
                                ui.label(
                                    RichText::new("将使用下方指定镜像，或从安装镜像自动提取。")
                                        .color(MUTED)
                                        .size(12.5),
                                );
                            });
                        }
                    } else {
                        ui.label(RichText::new("系统信息加载中…").color(MUTED));
                    }
                    ui.add_space(6.0);

                    ui.label(
                        RichText::new("指定 winre.wim（可选，优先级最高）")
                            .color(TEXT)
                            .size(13.0),
                    );
                    ui.horizontal(|ui| {
                        let btn_w = 86.0;
                        let edit = egui::TextEdit::singleline(&mut self.custom_wim)
                            .hint_text("留空则自动使用本地 WinRE 镜像")
                            .desired_width((ui.available_width() - btn_w).max(120.0));
                        ui.add(edit);
                        if ui.add(secondary_button("浏览…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("WinRE 镜像", &["wim"])
                                .set_title("选择 winre.wim")
                                .pick_file()
                            {
                                self.custom_wim = p.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.add_space(4.0);

                    ui.label(
                        RichText::new("Windows 安装镜像（可选：本地缺少 winre.wim 时自动用 DISM 提取）")
                            .color(TEXT)
                            .size(13.0),
                    );
                    ui.horizontal(|ui| {
                        let right_w = 190.0;
                        let edit = egui::TextEdit::singleline(&mut self.install_image)
                            .hint_text("install.wim / install.esd / Windows ISO")
                            .desired_width((ui.available_width() - right_w).max(120.0));
                        ui.add(edit);
                        if ui.add(secondary_button("浏览…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter(
                                    "Windows 安装镜像",
                                    &["wim", "esd", "iso"],
                                )
                                .set_title("选择安装镜像")
                                .pick_file()
                            {
                                self.install_image = p.to_string_lossy().to_string();
                            }
                        }
                        ui.label(RichText::new("索引").color(MUTED).size(12.5));
                        ui.add(egui::DragValue::new(&mut self.install_index).range(1..=20));
                    });
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(
                            "优先级：指定 winre.wim → 本地 C:\\Windows\\System32\\Recovery\\Winre.wim → 从安装镜像提取。",
                        )
                        .color(MUTED)
                        .size(12.0),
                    );
                });

                card(ui, "2. 恢复分区与选项", |ui| {
                    if let Some(info) = &info {
                        if info.recovery_parts.is_empty() {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "未找到恢复分区", AMBER);
                                ui.label(
                                    RichText::new("修复时将压缩系统盘并新建恢复分区。")
                                        .color(MUTED)
                                        .size(12.5),
                                );
                            });
                        } else if let Some(p) = info.preferred_recovery_partition() {
                            ui.horizontal_wrapped(|ui| {
                                status_chip(ui, "检测到恢复分区", GREEN);
                                ui.label(
                                    RichText::new(format!(
                                        "磁盘 {} 分区 {}（{}）{}",
                                        p.disk,
                                        p.partition,
                                        p.size_text(),
                                        if p.has_wim {
                                            "，已包含 winre.wim"
                                        } else {
                                            ""
                                        }
                                    ))
                                    .color(MUTED)
                                    .size(12.5),
                                );
                            });
                        }
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(
                                RichText::new("新建分区大小").color(TEXT).size(13.0),
                            );
                            ui.add(
                                egui::DragValue::new(&mut self.partition_size_mb)
                                    .range(300..=8192)
                                    .speed(16)
                                    .suffix(" MB"),
                            );
                            ui.label(
                                RichText::new(format!(
                                    "仅新建分区时使用；压缩 {} 的空间由 diskpart 在修复时确认",
                                    info.system_drive()
                                ))
                                .color(MUTED)
                                .size(12.0),
                            );
                        });
                    } else {
                        ui.label(RichText::new("系统信息加载中…").color(MUTED));
                    }
                    ui.add_space(2.0);
                    ui.checkbox(
                        &mut self.suspend_bitlocker,
                        "修改分区前自动挂起 BitLocker 保护（完成后恢复）",
                    );
                    ui.checkbox(
                        &mut self.force_redeploy,
                        "即使 Windows RE 已启用且正常，也强制重新部署镜像",
                    );
                });

                if let Some(info) = &info {
                    let opts = self.build_options(false);
                    let plan = ops::describe_plan(info, &opts);
                    card(ui, "预计执行步骤", |ui| {
                        for (i, step) in plan.iter().enumerate() {
                            ui.horizontal_wrapped(|ui| {
                                ui.label(
                                    RichText::new(format!("{}.", i + 1))
                                        .color(ACCENT)
                                        .strong()
                                        .size(13.0),
                                );
                                let color = if step.starts_with('⚠') { AMBER } else { TEXT };
                                ui.label(RichText::new(step).color(color).size(13.0));
                            });
                            ui.add_space(1.0);
                        }
                    });
                }

                let admin = info.as_ref().map(|i| i.is_admin).unwrap_or(false);
                let ready = admin && !busy;
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui
                        .add_enabled(ready, accent_button("开始修复", ready))
                        .on_disabled_hover_text("需要管理员权限，且系统信息已加载完成")
                        .clicked()
                    {
                        self.on_repair_clicked(ui.ctx(), false);
                    }
                    if ui
                        .add_enabled(
                            ready,
                            secondary_button("仅启用 WinRE（不新建分区）"),
                        )
                        .on_disabled_hover_text("需要管理员权限，且系统信息已加载完成")
                        .clicked()
                    {
                        self.on_repair_clicked(ui.ctx(), true);
                    }
                });
                if !admin {
                    ui.add_space(4.0);
                    ui.colored_label(
                        AMBER,
                        "需要管理员权限才能执行修复。请点击右上角“以管理员身份重启”。",
                    );
                }
                ui.add_space(8.0);
            });
    }

    fn show_extract(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy.is_some() || self.refreshing;
        let admin = self.is_admin;
        ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(ui, |ui| {
                card(ui, "从 Windows 安装镜像提取 winre.wim", |ui| {
                    ui.label(
                        RichText::new(
                            "支持 install.wim、install.esd 或 Windows ISO。工具会通过 DISM 只读挂载映像（ISO 会自动挂载/卸载），复制 \\Windows\\System32\\Recovery\\winre.wim 后立即卸载，不会修改原始镜像。",
                        )
                        .color(MUTED)
                        .size(12.5),
                    );
                    ui.add_space(8.0);

                    ui.label(RichText::new("安装镜像文件").color(TEXT).size(13.0));
                    ui.horizontal(|ui| {
                        let btn_w = 86.0;
                        ui.add(
                            egui::TextEdit::singleline(&mut self.extract_image)
                                .hint_text("例如 D:\\sources\\install.wim 或 D:\\Win11.iso")
                                .desired_width((ui.available_width() - btn_w).max(120.0)),
                        );
                        if ui.add(secondary_button("浏览…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("Windows 安装镜像", &["wim", "esd", "iso"])
                                .set_title("选择安装镜像")
                                .pick_file()
                            {
                                self.extract_image = p.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.add_space(4.0);

                    ui.horizontal_wrapped(|ui| {
                        ui.label(RichText::new("映像索引").color(TEXT).size(13.0));
                        ui.add(egui::DragValue::new(&mut self.extract_index).range(1..=99));
                        ui.label(
                            RichText::new("install.wim / install.esd 通常从 1 开始")
                                .color(MUTED)
                                .size(12.0),
                        );
                    });
                    ui.add_space(4.0);

                    ui.label(RichText::new("输出路径").color(TEXT).size(13.0));
                    ui.horizontal(|ui| {
                        let btn_w = 86.0;
                        ui.add(
                            egui::TextEdit::singleline(&mut self.extract_out)
                                .desired_width((ui.available_width() - btn_w).max(120.0)),
                        );
                        if ui.add(secondary_button("浏览…")).clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("WIM 镜像", &["wim"])
                                .set_file_name("Winre.wim")
                                .set_title("保存 winre.wim 到")
                                .save_file()
                            {
                                self.extract_out = p.to_string_lossy().to_string();
                            }
                        }
                    });
                    ui.add_space(2.0);
                    ui.label(
                        RichText::new(
                            "默认输出到 C:\\Windows\\System32\\Recovery\\Winre.wim，修复功能会自动识别该文件。",
                        )
                        .color(MUTED)
                        .size(12.0),
                    );
                });

                let ready = admin && !busy;
                ui.add_space(4.0);
                if ui
                    .add_enabled(ready, accent_button("开始提取", ready))
                    .on_disabled_hover_text("挂载映像需要管理员权限，且需等待当前任务完成")
                    .clicked()
                {
                    self.on_extract_clicked(ui.ctx());
                }
                if !admin {
                    ui.add_space(4.0);
                    ui.colored_label(
                        AMBER,
                        "DISM 挂载映像需要管理员权限。请点击右上角“以管理员身份重启”。",
                    );
                }
                ui.add_space(8.0);
            });
    }

    fn show_logs(&mut self, ui: &mut egui::Ui) {
        let mut save_error = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("操作日志").size(16.0).strong().color(TEXT));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.checkbox(&mut self.log_autoscroll, "自动滚动");
                if ui.button("清空").clicked() {
                    self.logs.clear();
                }
                if ui.button("保存…").clicked() {
                    let (date, _) = sys::now_parts();
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("日志文件", &["log", "txt"])
                        .set_file_name(format!("winre-fix-{date}.log"))
                        .save_file()
                    {
                        let text = self.logs_text();
                        if let Err(e) = std::fs::write(&p, text) {
                            save_error = Some(format!("保存日志失败：{e}"));
                        }
                    }
                }
                if ui.button("复制").clicked() {
                    ui.ctx().copy_text(self.logs_text());
                }
            });
        });
        if let Some(e) = save_error {
            self.banner = Some(Banner { ok: false, text: e });
        }
        ui.add_space(4.0);
        Frame::new()
            .fill(Color32::from_rgb(10, 13, 19))
            .stroke(Stroke::new(1.0, CARD_BORDER))
            .corner_radius(8)
            .inner_margin(Margin::same(12))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                let h = (ui.available_height() - 6.0).max(220.0);
                ui.set_min_height(h);
                ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .stick_to_bottom(self.log_autoscroll)
                    .show(ui, |ui| {
                        if self.logs.is_empty() {
                            ui.label(RichText::new("暂无日志").color(MUTED));
                        }
                        for line in &self.logs {
                            let text = format!("[{}] {}", line.time, line.text);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(text)
                                        .monospace()
                                        .size(12.5)
                                        .color(log_color(line.kind)),
                                )
                                .selectable(true),
                            );
                        }
                    });
            });
    }

    fn show_confirm_modal(&mut self, ctx: &egui::Context) {
        let Some(confirm) = self.confirm.clone() else {
            return;
        };
        let mut cancel = false;
        let mut execute = false;
        let modal = egui::Modal::new(egui::Id::unique("winre_confirm_modal")).show(ctx, |ui| {
            ui.set_max_width(600.0);
            ui.label(
                RichText::new(if confirm.only_enable {
                    "确认仅启用 WinRE"
                } else {
                    "确认执行 WinRE 修复"
                })
                .size(19.0)
                .strong()
                .color(TEXT),
            );
            ui.add_space(6.0);
            ui.label(RichText::new("即将执行以下操作：").color(MUTED).size(13.0));
            ui.add_space(2.0);
            ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                for (i, step) in confirm.plan.iter().enumerate() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(format!("{}.", i + 1))
                                .color(ACCENT)
                                .strong()
                                .size(13.0),
                        );
                        let color = if step.starts_with('⚠') { AMBER } else { TEXT };
                        ui.label(RichText::new(step).color(color).size(13.0));
                    });
                    ui.add_space(4.0);
                }
            });
            ui.add_space(4.0);
            Frame::new()
                .fill(AMBER.gamma_multiply(0.10))
                .stroke(Stroke::new(1.0, AMBER.gamma_multiply(0.4)))
                .corner_radius(6)
                .inner_margin(Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.label(
                        RichText::new(
                            "提示：如需新建恢复分区，工具会调整系统盘分区并新建恢复分区，请确保电源稳定并提前备份重要数据；操作过程中请勿关闭本窗口或强制关机。",
                        )
                        .color(AMBER)
                        .size(12.5),
                    );
                });
            ui.add_space(10.0);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(accent_button("确认执行", true)).clicked() {
                    execute = true;
                }
                if ui.add(secondary_button("取消")).clicked() {
                    cancel = true;
                }
            });
        });
        if modal.should_close() {
            cancel = true;
        }
        if execute {
            self.confirm = None;
            let opts = confirm.opts.clone();
            let label = if confirm.only_enable {
                "仅启用 WinRE"
            } else {
                "修复 WinRE"
            };
            self.start_op(ctx, label, move |log| ops::run_repair(&opts, log));
        } else if cancel {
            self.confirm = None;
        }
    }
}
