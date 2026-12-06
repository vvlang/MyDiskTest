pub mod block_map;
pub mod chip_panel;
pub mod repair_panel;
pub mod results_panel;
pub mod sidebar;
pub mod speed_chart;

use crate::chip::{probe_disk_chip, run_innostor_deep_probe, ChipDatabase, ChipInspection};
use crate::disk::{disk_info_for_custom_path, scan_disks, DiskInfo};
use crate::engine::repair::{spawn_repair_job, RepairRunState};
use crate::engine::report::{format_json_report, format_markdown_report};
use crate::engine::{spawn_test, LiveTestSnapshot, TestConfig, TestMode};
use chip_panel::{ChipPanelAction, ChipPanelState};
use repair_panel::{RepairPanelAction, RepairPanelState};
use egui::{Color32, CornerRadius, RichText, Stroke};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};

pub struct MyDiskTestApp {
    disks: Vec<DiskInfo>,
    selected_disk: Option<usize>,
    allow_system_disk: bool,
    /// Explicit destructive confirmation required before starting Write+Verify Error Scan
    error_scan_write_confirmed: bool,
    dark_mode: bool,
    config: TestConfig,
    /// When true, displays the ChipGenius-style Controller & NAND Flash inspection tab
    chip_view_active: bool,
    /// When true, displays the Bad-Block Masking & Fake-Capacity Shrink Repair Center tab
    repair_view_active: bool,
    chip_db: Arc<ChipDatabase>,
    chip_inspection: Option<ChipInspection>,
    chip_panel_state: ChipPanelState,
    repair_panel_state: RepairPanelState,
    repair_state: Option<Arc<Mutex<RepairRunState>>>,
    repair_cancel: Option<Arc<AtomicBool>>,
    /// Non-blocking background disk scan channel
    disk_scan_rx: Option<Receiver<(Vec<DiskInfo>, Option<PathBuf>, bool)>>,
    is_scanning_disks: bool,
    /// Non-blocking background chip/SCSI probe channel (generation-guarded against stale results)
    chip_probe_rx: Option<Receiver<(u64, ChipInspection, Option<String>)>>,
    chip_probe_gen: u64,
    is_probing_chip: bool,
    /// Active or most recently completed test snapshot
    active_state: Option<Arc<Mutex<LiveTestSnapshot>>>,
    cancel_flag: Option<Arc<AtomicBool>>,
    /// Embedded app logo texture for the header bar
    logo_texture: Option<egui::TextureHandle>,
    /// Brief toast/status message (e.g., report saved confirmation)
    toast: Option<String>,
}

impl MyDiskTestApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        crate::fonts::configure_cjk_fonts(&cc.egui_ctx);
        apply_visuals(&cc.egui_ctx, true);

        let logo_texture =
            eframe::icon_data::from_png_bytes(include_bytes!("../../assets/icon_256.png"))
                .ok()
                .map(|icon| {
                    let color_img = egui::ColorImage::from_rgba_unmultiplied(
                        [icon.width as usize, icon.height as usize],
                        &icon.rgba,
                    );
                    cc.egui_ctx.load_texture(
                        "app_logo",
                        color_img,
                        egui::TextureOptions::LINEAR,
                    )
                });

        let chip_db = Arc::new(ChipDatabase::load_default());

        let mut app = Self {
            disks: Vec::new(),
            selected_disk: None,
            allow_system_disk: false,
            error_scan_write_confirmed: false,
            dark_mode: true,
            config: TestConfig::default(),
            chip_view_active: false,
            repair_view_active: false,
            chip_db,
            chip_inspection: None,
            chip_panel_state: ChipPanelState::default(),
            repair_panel_state: RepairPanelState::default(),
            repair_state: None,
            repair_cancel: None,
            disk_scan_rx: None,
            is_scanning_disks: false,
            chip_probe_rx: None,
            chip_probe_gen: 0,
            is_probing_chip: false,
            active_state: None,
            cancel_flag: None,
            logo_texture,
            toast: None,
        };
        // Launch background disk scan immediately so the window opens in <50ms without blocking!
        app.start_disk_scan(&cc.egui_ctx, None, false);
        app
    }

    fn start_disk_scan(
        &mut self,
        ctx: &egui::Context,
        prev_mount: Option<PathBuf>,
        show_toast: bool,
    ) {
        let (tx, rx) = std::sync::mpsc::channel();
        self.disk_scan_rx = Some(rx);
        self.is_scanning_disks = true;
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            let disks = scan_disks();
            let _ = tx.send((disks, prev_mount, show_toast));
            egui_ctx.request_repaint();
        });
    }

    fn start_chip_probe(&mut self, ctx: &egui::Context, toast_on_done: Option<String>) {
        self.chip_probe_gen = self.chip_probe_gen.wrapping_add(1);
        let gen = self.chip_probe_gen;
        let Some(disk) = self.selected_disk.and_then(|i| self.disks.get(i)).cloned() else {
            self.chip_inspection = None;
            self.is_probing_chip = false;
            self.chip_probe_rx = None;
            return;
        };
        let db = Arc::clone(&self.chip_db);
        let (tx, rx) = std::sync::mpsc::channel();
        self.chip_probe_rx = Some(rx);
        self.is_probing_chip = true;
        let egui_ctx = ctx.clone();
        std::thread::spawn(move || {
            let insp = probe_disk_chip(&disk, &db);
            let _ = tx.send((gen, insp, toast_on_done));
            egui_ctx.request_repaint();
        });
    }

    fn poll_background_tasks(&mut self, ctx: &egui::Context) {
        let scan_done = self
            .disk_scan_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some((disks, prev_mount, show_toast)) = scan_done {
            self.disk_scan_rx = None;
            self.is_scanning_disks = false;
            let count = disks.len();
            self.disks = disks;
            self.selected_disk = prev_mount
                .and_then(|m| self.disks.iter().position(|d| d.mount_point == m))
                .or_else(|| {
                    self.disks
                        .iter()
                        .position(|d| d.kind.is_external_or_removable() && !d.is_system)
                })
                .or_else(|| if self.disks.is_empty() { None } else { Some(0) });
            if show_toast {
                self.toast = Some(format!("已刷新，发现 {} 个挂载卷。", count));
            }
            self.start_chip_probe(ctx, None);
        }

        let probe_done = self
            .chip_probe_rx
            .as_ref()
            .and_then(|rx| rx.try_recv().ok());
        if let Some((gen, insp, toast_msg)) = probe_done {
            self.chip_probe_rx = None;
            if gen == self.chip_probe_gen {
                self.is_probing_chip = false;
                self.chip_inspection = Some(insp);
                if let Some(msg) = toast_msg {
                    self.toast = Some(msg);
                }
            }
        }
    }

    fn is_running(&self) -> bool {
        let test_running = self
            .active_state
            .as_ref()
            .and_then(|s| s.lock().ok())
            .map(|s| s.running)
            .unwrap_or(false);
        let repair_running = self
            .repair_state
            .as_ref()
            .and_then(|s| s.lock().ok())
            .map(|s| s.running)
            .unwrap_or(false);
        test_running || repair_running
    }

    fn current_snapshot(&self) -> Option<LiveTestSnapshot> {
        self.active_state
            .as_ref()
            .and_then(|s| s.lock().ok())
            .map(|s| s.clone())
    }

    fn refresh_disks(&mut self, ctx: &egui::Context) {
        let prev_mount = self
            .selected_disk
            .and_then(|i| self.disks.get(i))
            .map(|d| d.mount_point.clone());
        self.start_disk_scan(ctx, prev_mount, true);
    }

    fn start_test(&mut self, ctx: &egui::Context) {
        let Some(disk) = self.selected_disk.and_then(|i| self.disks.get(i)).cloned() else {
            self.toast = Some("请先选择要检测的磁盘！".to_string());
            return;
        };
        let is_read_only_scan =
            self.config.mode == TestMode::ErrorScan && !self.config.error_scan_write;
        if self.config.mode == TestMode::ErrorScan && self.config.error_scan_write {
            if disk.is_system {
                self.toast = Some(
                    "安全拦截：禁止对系统启动盘执行写入模式错误扫描！请切换回「只读模式」。".to_string(),
                );
                return;
            }
            if !self.error_scan_write_confirmed {
                self.toast = Some(
                    "请先勾选确认已备份数据后再开始写入模式错误扫描！".to_string(),
                );
                return;
            }
            if disk.raw_disk_path.is_none() {
                self.toast = Some(
                    "写入模式错误扫描仅支持左侧选中的物理磁盘，不支持自定义文件夹。".to_string(),
                );
                return;
            }
        }
        if !is_read_only_scan {
            if disk.is_system && !self.allow_system_disk {
                self.toast = Some("已拦截系统盘写入测试：如需测试系统盘请先在左侧勾选解锁，或使用纯只读「错误扫描」。".to_string());
                return;
            }
            if disk.is_read_only {
                self.toast = Some("目标磁盘为只读状态，无法进行写入检测（可使用纯只读「错误扫描」）。".to_string());
                return;
            }
        }

        let egui_ctx = ctx.clone();
        let repaint_cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            egui_ctx.request_repaint();
        });

        let (state, cancel) = spawn_test(disk, self.config.clone(), Some(repaint_cb));
        self.active_state = Some(state);
        self.cancel_flag = Some(cancel);
        self.toast = None;
    }

    fn stop_test(&mut self) {
        if let Some(ref flag) = self.cancel_flag {
            flag.store(true, Ordering::Relaxed);
            self.toast = Some("正在安全停止测试并清理临时文件...".to_string());
        }
    }

    fn export_report(&mut self, as_json: bool) {
        let Some(snap) = self.current_snapshot() else {
            return;
        };
        let ext = if as_json { "json" } else { "md" };
        let default_name = format!(
            "MyDiskTest_Report_{}.{}",
            chrono::Local::now().format("%Y%m%d_%H%M%S"),
            ext
        );
        let dialog = rfd::FileDialog::new()
            .set_title("导出 MyDiskTest 检测报告")
            .set_file_name(&default_name);

        if let Some(path) = dialog.save_file() {
            let content_res = if as_json {
                format_json_report(&snap).map_err(|e| e.to_string())
            } else {
                Ok(format_markdown_report(&snap))
            };
            match content_res {
                Ok(content) => match std::fs::write(&path, content) {
                    Ok(()) => {
                        self.toast = Some(format!("报告已保存至：{}", path.display()));
                    }
                    Err(e) => {
                        self.toast = Some(format!("保存报告失败：{}", e));
                    }
                },
                Err(e) => {
                    self.toast = Some(format!("生成报告失败：{}", e));
                }
            }
        }
    }
}

impl eframe::App for MyDiskTestApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background_tasks(ctx);
        let is_running = self.is_running();
        if is_running || self.is_scanning_disks || self.is_probing_chip {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }

        // Top App Bar
        egui::TopBottomPanel::top("top_header")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(14, 10)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    if let Some(ref tex) = self.logo_texture {
                        ui.add(
                            egui::Image::new(tex)
                                .fit_to_exact_size(egui::vec2(26.0, 26.0))
                                .corner_radius(CornerRadius::same(6)),
                        );
                    }
                    ui.label(
                        RichText::new("MyDiskTest Next")
                            .strong()
                            .size(18.0)
                            .color(Color32::from_rgb(56, 189, 248)),
                    );
                    ui.label(
                        RichText::new("v1.8.2  •  扩容检测 / 坏块扫描 / 坏块屏蔽维修 / 主控闪存 / 速度基准 / 老化拷机")
                            .weak()
                            .small(),
                    );

                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let theme_lbl = if self.dark_mode { "☀ 浅色" } else { "🌙 深色" };
                        if ui.button(theme_lbl).clicked() {
                            self.dark_mode = !self.dark_mode;
                            apply_visuals(ctx, self.dark_mode);
                        }

                        let has_snap = self.active_state.is_some();
                        if ui
                            .add_enabled(has_snap && !is_running, egui::Button::new("导出 JSON"))
                            .clicked()
                        {
                            self.export_report(true);
                        }
                        if ui
                            .add_enabled(has_snap && !is_running, egui::Button::new("📄 导出报告"))
                            .clicked()
                        {
                            self.export_report(false);
                        }

                        if let Some(ref toast) = self.toast {
                            ui.separator();
                            ui.label(
                                RichText::new(toast)
                                    .small()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                        }
                    });
                });
            });

        // Bottom Copyright Footer Bar
        egui::TopBottomPanel::bottom("copyright_footer")
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(14, 5)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new("MyDiskTest Next v1.8.2")
                            .small()
                            .weak(),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            RichText::new("Copyright © 2026 AIYeon  •  Developed by AIYeon")
                                .small()
                                .weak(),
                        );
                    });
                });
            });

        // Left Sidebar: Drive list + Hardware info
        egui::SidePanel::left("drive_sidebar")
            .default_width(275.0)
            .min_width(240.0)
            .max_width(360.0)
            .frame(
                egui::Frame::side_top_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(12, 12)),
            )
            .show(ctx, |ui| {
                match sidebar::render_sidebar(
                    ui,
                    &self.disks,
                    self.selected_disk,
                    self.chip_inspection.as_ref(),
                    is_running,
                    self.is_scanning_disks,
                    self.is_probing_chip,
                    &mut self.allow_system_disk,
                ) {
                    sidebar::SidebarAction::Refresh => self.refresh_disks(ctx),
                    sidebar::SidebarAction::SelectDisk(idx) => {
                        self.selected_disk = Some(idx);
                        self.allow_system_disk = false;
                        self.error_scan_write_confirmed = false;
                        // Reset explicit repair confirmation & auto shrink value whenever switching disks!
                        self.repair_panel_state.confirm_backup_done = false;
                        self.repair_panel_state.shrink_target_gb = 0.0;
                        self.start_chip_probe(ctx, None);
                    }
                    sidebar::SidebarAction::PickCustomFolder => {
                        if let Some(folder) = rfd::FileDialog::new()
                            .set_title("选择要测试的挂载目录或文件夹")
                            .pick_folder()
                        {
                            let custom = disk_info_for_custom_path(folder);
                            self.disks.insert(0, custom);
                            self.selected_disk = Some(0);
                            self.start_chip_probe(ctx, None);
                            self.toast = Some("已添加并选中自定义测试目录。".to_string());
                        }
                    }
                    sidebar::SidebarAction::None => {}
                }
            });

        // Main Content Panel
        egui::CentralPanel::default()
            .frame(
                egui::Frame::central_panel(&ctx.style())
                    .inner_margin(egui::Margin::symmetric(16, 14)),
            )
            .show(ctx, |ui| {
                // 1. Mode Selector Bar
                self.render_mode_tabs(ui, is_running);
                ui.add_space(10.0);

                if self.chip_view_active {
                    let selected = self.selected_disk.and_then(|i| self.disks.get(i)).cloned();
                    egui::ScrollArea::vertical()
                        .id_salt("chip_panel_main_scroll")
                        .show(ui, |ui| {
                            match chip_panel::render_chip_panel(
                                ui,
                                selected.as_ref(),
                                self.chip_inspection.as_ref(),
                                self.is_probing_chip,
                                &self.chip_db,
                                &mut self.chip_panel_state,
                            ) {
                                ChipPanelAction::Reprobe => {
                                    self.start_chip_probe(
                                        ctx,
                                        Some("已完成主控与闪存重新探测。".to_string()),
                                    );
                                }
                                ChipPanelAction::ImportWdb => {
                                    if let Some(path) = rfd::FileDialog::new()
                                        .set_title("选择新版 Chips.wdb 数据库文件")
                                        .add_filter("ChipGenius Database", &["wdb"])
                                        .pick_file()
                                    {
                                        match ChipDatabase::load_from_file(&path) {
                                            Ok(new_db) => {
                                                let msg = format!(
                                                    "已加载新版 Chips.wdb（日期 {}，{} 主控 / {} 闪存）",
                                                    new_db.db_date,
                                                    new_db.controllers.len(),
                                                    new_db.flashes.len()
                                                );
                                                self.chip_db = Arc::new(new_db);
                                                self.start_chip_probe(ctx, Some(msg));
                                            }
                                            Err(e) => {
                                                self.toast = Some(e);
                                            }
                                        }
                                    }
                                }
                                ChipPanelAction::CopiedReport => {
                                    self.toast = Some("已复制 ChipGenius 格式主控闪存报告到剪贴板！".to_string());
                                }
                                ChipPanelAction::InnostorDeepProbe(model) => {
                                    if let (Some(disk), Some(insp_snapshot)) =
                                        (selected.clone(), self.chip_inspection.clone())
                                    {
                                        if let Some(path) = rfd::FileDialog::new()
                                            .set_title(format!("选择银灿 {} RAM 诊断固件 (.bin)", model))
                                            .add_filter("Innostor RAM Applet", &["bin"])
                                            .pick_file()
                                        {
                                            match std::fs::read(&path) {
                                                Ok(bytes) => {
                                                    self.chip_probe_gen =
                                                        self.chip_probe_gen.wrapping_add(1);
                                                    let gen = self.chip_probe_gen;
                                                    let db = Arc::clone(&self.chip_db);
                                                    let (tx, rx) = std::sync::mpsc::channel();
                                                    self.chip_probe_rx = Some(rx);
                                                    self.is_probing_chip = true;
                                                    let egui_ctx = ctx.clone();
                                                    std::thread::spawn(move || {
                                                        let mut insp = insp_snapshot;
                                                        run_innostor_deep_probe(
                                                            &disk,
                                                            &db,
                                                            &model,
                                                            &bytes,
                                                            &mut insp,
                                                        );
                                                        let msg = if insp.flash_id_hex.is_some() {
                                                            "银灿 RAM 深度探测成功，已读出双通道闪存 ID！".to_string()
                                                        } else {
                                                            "已完成银灿 RAM 深度探测，请展开底层诊断明细查看结果。".to_string()
                                                        };
                                                        let _ = tx.send((gen, insp, Some(msg)));
                                                        egui_ctx.request_repaint();
                                                    });
                                                }
                                                Err(e) => {
                                                    self.toast = Some(format!("读取固件文件失败: {}", e));
                                                }
                                            }
                                        }
                                    }
                                }
                                ChipPanelAction::None => {}
                            }
                        });
                    return;
                }

                if self.repair_view_active {
                    let selected = self.selected_disk.and_then(|i| self.disks.get(i)).cloned();
                    let snap = self.current_snapshot();
                    let repair_snap = self
                        .repair_state
                        .as_ref()
                        .and_then(|s| s.lock().ok())
                        .map(|s| s.clone());
                    egui::ScrollArea::vertical()
                        .id_salt("repair_panel_main_scroll")
                        .show(ui, |ui| {
                            match repair_panel::render_repair_panel(
                                ui,
                                selected.as_ref(),
                                snap.as_ref(),
                                self.chip_inspection.as_ref(),
                                repair_snap.as_ref(),
                                &mut self.repair_panel_state,
                            ) {
                                RepairPanelAction::JumpToTestMode(mode) => {
                                    self.repair_view_active = false;
                                    self.chip_view_active = false;
                                    self.config.mode = mode;
                                }
                                RepairPanelAction::StartOperation(op) => {
                                    if let Some(disk) = selected.clone() {
                                        let egui_ctx = ctx.clone();
                                        let cb: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                                            egui_ctx.request_repaint();
                                        });
                                        let (st, canc) = spawn_repair_job(disk, op, Some(cb));
                                        self.repair_state = Some(st);
                                        self.repair_cancel = Some(canc);
                                        self.repair_panel_state.confirm_backup_done = false;
                                        self.toast = Some("已启动后台安全维修任务，请留意管理员授权弹窗。".to_string());
                                    }
                                }
                                RepairPanelAction::CancelOperation => {
                                    if let Some(ref c) = self.repair_cancel {
                                        c.store(true, Ordering::Relaxed);
                                        self.toast = Some("正在安全停止维修操作...".to_string());
                                    }
                                }
                                RepairPanelAction::RefreshDisks => {
                                    self.refresh_disks(ctx);
                                }
                                RepairPanelAction::None => {}
                            }
                        });
                    return;
                }

                // 2. Mode Options + Start/Stop Button
                self.render_config_and_controls(ui, ctx, is_running);
                ui.add_space(10.0);

                // 3. Live Test Progress, Verdict, Charts & Block Grid
                egui::ScrollArea::vertical()
                    .id_salt("main_content_scroll")
                    .show(ui, |ui| {
                        if let Some(snap) = self.current_snapshot() {
                            results_panel::render_verdict_banner(ui, &snap.verdict);

                            // Progress bar + phase
                            ui.horizontal(|ui| {
                                ui.strong(&snap.phase_label);
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let dio_badge = if snap.direct_io_active {
                                            ("⚡ Direct I/O 无缓冲直写", Color32::from_rgb(34, 197, 94))
                                        } else {
                                            ("🔄 同步落盘模式", Color32::from_rgb(245, 158, 11))
                                        };
                                        ui.label(RichText::new(dio_badge.0).small().color(dio_badge.1));
                                    },
                                );
                            });
                            ui.add_space(4.0);
                            ui.add(
                                egui::ProgressBar::new(snap.progress.clamp(0.0, 1.0))
                                    .show_percentage()
                                    .animate(snap.running)
                                    .desired_height(18.0),
                            );
                            ui.add_space(10.0);

                            // KPI tiles
                            results_panel::render_kpi_cards(ui, &snap);
                            ui.add_space(12.0);

                            // Mode-specific visualizations
                            match snap.config.mode {
                                TestMode::QuickExpand | TestMode::FullVerify => {
                                    block_map::render_block_map(ui, &snap.blocks);
                                    ui.add_space(12.0);
                                    speed_chart::render_speed_chart(
                                        ui,
                                        snap.config.mode,
                                        &snap.write_curve,
                                        &snap.read_curve,
                                        200.0,
                                    );
                                }
                                TestMode::ErrorScan => {
                                    block_map::render_block_map(ui, &snap.blocks);
                                    ui.add_space(10.0);
                                    results_panel::render_bad_sectors_table(ui, &snap.bad_sectors);
                                    ui.add_space(12.0);
                                    speed_chart::render_speed_chart(
                                        ui,
                                        snap.config.mode,
                                        &snap.write_curve,
                                        &snap.read_curve,
                                        190.0,
                                    );
                                }
                                TestMode::Benchmark => {
                                    results_panel::render_benchmark_table(ui, &snap.benchmark);
                                    ui.add_space(12.0);
                                    speed_chart::render_speed_chart(
                                        ui,
                                        snap.config.mode,
                                        &snap.write_curve,
                                        &snap.read_curve,
                                        230.0,
                                    );
                                }
                                TestMode::Aging => {
                                    results_panel::render_aging_table(ui, &snap.aging_records);
                                    ui.add_space(12.0);
                                    speed_chart::render_speed_chart(
                                        ui,
                                        snap.config.mode,
                                        &snap.write_curve,
                                        &snap.read_curve,
                                        210.0,
                                    );
                                }
                            }

                            ui.add_space(12.0);
                            render_log_console(ui, &snap.logs);
                        } else {
                            self.render_welcome_placeholder(ui);
                        }
                    });
            });
    }
}

impl MyDiskTestApp {
    fn render_mode_tabs(&mut self, ui: &mut egui::Ui, is_running: bool) {
        let modes = [
            (TestMode::QuickExpand, "⚡ 快速扩容"),
            (TestMode::FullVerify, "🛡 全盘坏块"),
            (TestMode::ErrorScan, "🔍 错误扫描"),
            (TestMode::Benchmark, "🚀 读写基准"),
            (TestMode::Aging, "🔥 老化拷机"),
        ];

        ui.columns(7, |cols| {
            for (i, (mode, label)) in modes.iter().enumerate() {
                let selected = !self.chip_view_active
                    && !self.repair_view_active
                    && self.config.mode == *mode;
                let btn = egui::Button::new(
                    RichText::new(*label)
                        .strong()
                        .size(12.0)
                        .color(if selected {
                            Color32::WHITE
                        } else {
                            cols[i].visuals().text_color()
                        }),
                )
                .fill(if selected {
                    Color32::from_rgb(37, 99, 235)
                } else {
                    cols[i].visuals().widgets.inactive.weak_bg_fill
                })
                .corner_radius(CornerRadius::same(8))
                .min_size(egui::vec2(cols[i].available_width(), 36.0));

                if cols[i].add_enabled(!is_running, btn).clicked() {
                    self.chip_view_active = false;
                    self.repair_view_active = false;
                    self.config.mode = *mode;
                    // Adjust sensible defaults when switching modes
                    match mode {
                        TestMode::QuickExpand => {
                            self.config.target_size_mb = 0;
                            if self.config.grid_blocks > 256 {
                                self.config.grid_blocks = 128;
                            }
                        }
                        TestMode::FullVerify => {
                            self.config.target_size_mb = 0;
                            self.config.grid_blocks = 400;
                        }
                        TestMode::ErrorScan => {
                            self.config.grid_blocks = 1000;
                        }
                        TestMode::Benchmark => {
                            if self.config.target_size_mb == 0 {
                                self.config.target_size_mb = 1024;
                            }
                        }
                        TestMode::Aging => {
                            if self.config.target_size_mb == 0 {
                                self.config.target_size_mb = 1024;
                            }
                        }
                    }
                }
            }

            // 6th Tab: USB Controller & NAND Flash Inspector (Chips.wdb)
            let chip_selected = self.chip_view_active;
            let chip_btn = egui::Button::new(
                RichText::new("🔬 主控闪存")
                    .strong()
                    .size(12.0)
                    .color(if chip_selected {
                        Color32::WHITE
                    } else {
                        cols[5].visuals().text_color()
                    }),
            )
            .fill(if chip_selected {
                Color32::from_rgb(14, 116, 144)
            } else {
                cols[5].visuals().widgets.inactive.weak_bg_fill
            })
            .corner_radius(CornerRadius::same(8))
            .min_size(egui::vec2(cols[5].available_width(), 36.0));

            if cols[5].add_enabled(!is_running, chip_btn).clicked() {
                self.chip_view_active = true;
                self.repair_view_active = false;
                if self.chip_inspection.is_none() && !self.is_probing_chip {
                    self.start_chip_probe(cols[5].ctx(), None);
                }
            }

            // 7th Tab: Bad-Block Masking & Fake-Capacity Shrink Repair Center
            let repair_selected = self.repair_view_active;
            let repair_btn = egui::Button::new(
                RichText::new("🛠 坏块维修")
                    .strong()
                    .size(12.0)
                    .color(if repair_selected {
                        Color32::WHITE
                    } else {
                        cols[6].visuals().text_color()
                    }),
            )
            .fill(if repair_selected {
                Color32::from_rgb(180, 83, 9)
            } else {
                cols[6].visuals().widgets.inactive.weak_bg_fill
            })
            .corner_radius(CornerRadius::same(8))
            .min_size(egui::vec2(cols[6].available_width(), 36.0));

            if cols[6].add_enabled(!is_running, repair_btn).clicked() {
                self.repair_view_active = true;
                self.chip_view_active = false;
            }
        });
    }

    fn render_config_and_controls(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        is_running: bool,
    ) {
        let dark = ui.visuals().dark_mode;
        let bg = if dark {
            Color32::from_rgb(25, 30, 38)
        } else {
            Color32::from_rgb(245, 248, 252)
        };
        let border = if dark {
            Color32::from_rgb(48, 56, 68)
        } else {
            Color32::from_rgb(214, 222, 232)
        };

        egui::Frame::new()
            .fill(bg)
            .stroke(Stroke::new(1.0_f32, border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.label(
                    RichText::new(self.config.mode.description_zh())
                        .small()
                        .weak(),
                );
                ui.add_space(8.0);

                ui.horizontal_wrapped(|ui| {
                    let selected_has_raw = self
                        .selected_disk
                        .and_then(|i| self.disks.get(i))
                        .map(|d| d.raw_disk_path.is_some() && !d.is_system)
                        .unwrap_or(false);

                    ui.add_enabled_ui(!is_running, |ui| {
                        if self.config.mode == TestMode::QuickExpand && selected_has_raw {
                            ui.checkbox(
                                &mut self.config.use_raw_lba_probe,
                                "⚡ 极速底层 LBA 探针（5~15秒测完任意容量，需管理员授权，无损备份还原）",
                            )
                            .on_hover_text(
                                "与原版 MyDiskTest / ValiDrive 相同原理：直接对全盘跨边界 LBA 写入极小指纹探针并回读校验，测前备份原扇区、测后逆序无损还原并自动重新挂载，128GB~2TB 均只需约 5~15 秒。",
                            );
                            ui.separator();
                        }

                        let raw_mode_active = self.config.mode == TestMode::QuickExpand
                            && selected_has_raw
                            && self.config.use_raw_lba_probe;

                        if self.config.mode == TestMode::ErrorScan {
                            let sel_is_sys = self
                                .selected_disk
                                .and_then(|i| self.disks.get(i))
                                .map(|d| d.is_system)
                                .unwrap_or(false);
                            if sel_is_sys && self.config.error_scan_write {
                                self.config.error_scan_write = false;
                                self.error_scan_write_confirmed = false;
                            }

                            ui.label("扫描模式:");
                            let mode_text = if self.config.error_scan_write {
                                "⚠️ 写入+回读校验"
                            } else {
                                "🔒 只读扫描"
                            };
                            egui::ComboBox::from_id_salt("escan_rw_mode_combo")
                                .selected_text(mode_text)
                                .width(135.0)
                                .show_ui(ui, |ui| {
                                    if ui
                                        .selectable_value(
                                            &mut self.config.error_scan_write,
                                            false,
                                            "🔒 只读扫描（零写入无损）",
                                        )
                                        .clicked()
                                    {
                                        self.error_scan_write_confirmed = false;
                                    }
                                    ui.add_enabled_ui(!sel_is_sys, |ui| {
                                        if ui
                                            .selectable_value(
                                                &mut self.config.error_scan_write,
                                                true,
                                                "⚠️ 写入+回读校验（清空数据）",
                                            )
                                            .clicked()
                                        {
                                            self.error_scan_write_confirmed = false;
                                        }
                                    });
                                });
                            ui.separator();

                            ui.checkbox(&mut self.config.error_scan_quick, "⚡ 快速扫描 (Quick Scan)")
                                .on_hover_text("快速扫描：每格抽测 1 MiB（只读或写入+回读校验），几秒~几十秒覆盖大容量；取消勾选则逐字节 100% 完整表面扫描。");
                            ui.separator();

                            ui.label("网格精度:");
                            egui::ComboBox::from_id_salt("escan_grid_combo")
                                .selected_text(format!("{} 格", self.config.grid_blocks))
                                .width(110.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.config.grid_blocks, 400, "400 格");
                                    ui.selectable_value(
                                        &mut self.config.grid_blocks,
                                        1000,
                                        "1000 格 (经典 50×20)",
                                    );
                                    ui.selectable_value(
                                        &mut self.config.grid_blocks,
                                        2500,
                                        "2500 格 (超精细 50×50)",
                                    );
                                });
                            ui.separator();

                            ui.label("范围(GB):");
                            ui.add(
                                egui::DragValue::new(&mut self.config.error_scan_start_gb)
                                    .range(0.0..=16384.0)
                                    .speed(1.0)
                                    .prefix("起 "),
                            );
                            ui.add(
                                egui::DragValue::new(&mut self.config.error_scan_end_gb)
                                    .range(0.0..=16384.0)
                                    .speed(1.0)
                                    .prefix("止 "),
                            )
                            .on_hover_text("结束位置设为 0 表示扫描至磁盘末尾");
                            ui.separator();

                            ui.label("慢速预警:");
                            ui.add(
                                egui::DragValue::new(&mut self.config.slow_threshold_mb_s)
                                    .range(0.5..=200.0)
                                    .speed(0.5)
                                    .suffix(" MB/s"),
                            );
                            ui.separator();
                            ui.label("突发掉速:");
                            ui.add(
                                egui::DragValue::new(&mut self.config.speed_drop_pct)
                                    .range(0.0..=90.0)
                                    .speed(5.0)
                                    .prefix("≥ ")
                                    .suffix("%"),
                            )
                            .on_hover_text(
                                "当写入或读取速度较当前正常滚动基准骤降达到或超过此比例时，自动标记为橙色【突发掉速】区并记录精确 LBA（设为 0% 关闭）",
                            );
                            ui.separator();
                            if self.config.error_scan_write {
                                ui.colored_label(
                                    Color32::from_rgb(249, 115, 22),
                                    "⚠️ 破坏性写入校验",
                                );
                            } else {
                                ui.colored_label(
                                    Color32::from_rgb(52, 211, 153),
                                    "🔒 纯只读零写入",
                                );
                            }
                        } else if raw_mode_active {
                            ui.label("采样探针数:");
                            egui::ComboBox::from_id_salt("probe_count_combo")
                                .selected_text(format!("{} 点（含容量边界）", self.config.grid_blocks))
                                .width(150.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.config.grid_blocks, 64, "64 点（超快 ~3秒）");
                                    ui.selectable_value(&mut self.config.grid_blocks, 128, "128 点（推荐 ~8秒）");
                                    ui.selectable_value(&mut self.config.grid_blocks, 256, "256 点（精细 ~15秒）");
                                });
                        } else {
                            // Target capacity preset selector
                            ui.label("测试容量:");
                            let size_label = match self.config.target_size_mb {
                                0 => "全部可用空间（推荐）".to_string(),
                                256 => "256 MiB（极速验证）".to_string(),
                                512 => "512 MiB".to_string(),
                                1024 => "1 GiB".to_string(),
                                2048 => "2 GiB".to_string(),
                                4096 => "4 GiB".to_string(),
                                16384 => "16 GiB".to_string(),
                                other => format!("{} MiB", other),
                            };
                            egui::ComboBox::from_id_salt("target_size_combo")
                                .selected_text(size_label)
                                .width(155.0)
                                .show_ui(ui, |ui| {
                                    if matches!(
                                        self.config.mode,
                                        TestMode::QuickExpand | TestMode::FullVerify | TestMode::Aging
                                    ) {
                                        ui.selectable_value(
                                            &mut self.config.target_size_mb,
                                            0,
                                            "全部可用空间（推荐）",
                                        );
                                    }
                                    ui.selectable_value(
                                        &mut self.config.target_size_mb,
                                        256,
                                        "256 MiB（极速验证）",
                                    );
                                    ui.selectable_value(&mut self.config.target_size_mb, 512, "512 MiB");
                                    ui.selectable_value(&mut self.config.target_size_mb, 1024, "1 GiB");
                                    ui.selectable_value(&mut self.config.target_size_mb, 2048, "2 GiB");
                                    ui.selectable_value(&mut self.config.target_size_mb, 4096, "4 GiB");
                                    ui.selectable_value(
                                        &mut self.config.target_size_mb,
                                        16384,
                                        "16 GiB",
                                    );
                                });
                        }

                        if matches!(
                            self.config.mode,
                            TestMode::QuickExpand | TestMode::FullVerify
                        ) {
                            ui.separator();
                            ui.label("慢速预警阈值:");
                            ui.add(
                                egui::DragValue::new(&mut self.config.slow_threshold_mb_s)
                                    .range(0.5..=200.0)
                                    .speed(0.5)
                                    .suffix(" MB/s"),
                            );
                        }

                        if self.config.mode == TestMode::Aging {
                            ui.separator();
                            ui.label("拷机轮次:");
                            let cyc_label = if self.config.aging_cycles == 0 {
                                "无限循环（手动停止）".to_string()
                            } else {
                                format!("{} 轮", self.config.aging_cycles)
                            };
                            egui::ComboBox::from_id_salt("aging_cycles_combo")
                                .selected_text(cyc_label)
                                .width(140.0)
                                .show_ui(ui, |ui| {
                                    ui.selectable_value(&mut self.config.aging_cycles, 3, "3 轮");
                                    ui.selectable_value(&mut self.config.aging_cycles, 5, "5 轮");
                                    ui.selectable_value(&mut self.config.aging_cycles, 10, "10 轮");
                                    ui.selectable_value(&mut self.config.aging_cycles, 20, "20 轮");
                                    ui.selectable_value(
                                        &mut self.config.aging_cycles,
                                        0,
                                        "无限循环（手动停止）",
                                    );
                                });
                        }

                        if !raw_mode_active && self.config.mode != TestMode::ErrorScan {
                            ui.separator();
                            ui.checkbox(&mut self.config.auto_cleanup, "测试后自动清理临时文件")
                                .on_hover_text("测试采用安全文件模式，不会破坏磁盘原有分区与数据，完成后自动删除临时测试文件");
                        }
                    });

                    // Start / Stop primary button aligned right
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if is_running {
                            let stop_btn = egui::Button::new(
                                RichText::new("⏹ 停止测试").strong().color(Color32::WHITE),
                            )
                            .fill(Color32::from_rgb(220, 38, 38))
                            .corner_radius(CornerRadius::same(6))
                            .min_size(egui::vec2(120.0, 32.0));
                            if ui.add(stop_btn).clicked() {
                                self.stop_test();
                            }
                        } else {
                            let read_only_mode = self.config.mode == TestMode::ErrorScan
                                && !self.config.error_scan_write;
                            let write_error_scan = self.config.mode == TestMode::ErrorScan
                                && self.config.error_scan_write;
                            let can_start = self
                                .selected_disk
                                .and_then(|i| self.disks.get(i))
                                .map(|d| {
                                    if read_only_mode {
                                        true
                                    } else if write_error_scan {
                                        !d.is_system
                                            && !d.is_read_only
                                            && d.raw_disk_path.is_some()
                                            && self.error_scan_write_confirmed
                                    } else {
                                        !d.is_read_only && (!d.is_system || self.allow_system_disk)
                                    }
                                })
                                .unwrap_or(false);

                            let btn_text = if write_error_scan {
                                "▶ 开始写入扫描"
                            } else if read_only_mode {
                                "▶ 开始扫描"
                            } else {
                                "▶ 开始测试"
                            };
                            let start_btn = egui::Button::new(
                                RichText::new(btn_text).strong().color(Color32::WHITE),
                            )
                            .fill(if !can_start {
                                Color32::from_rgb(75, 85, 99)
                            } else if write_error_scan {
                                Color32::from_rgb(217, 119, 6)
                            } else {
                                Color32::from_rgb(22, 163, 74)
                            })
                            .corner_radius(CornerRadius::same(6))
                            .min_size(egui::vec2(128.0, 32.0));

                            if ui.add_enabled(can_start, start_btn).clicked() {
                                self.start_test(ctx);
                            }
                        }
                    });
                });

                if self.config.mode == TestMode::ErrorScan && self.config.error_scan_write {
                    ui.add_space(8.0);
                    egui::Frame::new()
                        .fill(Color32::from_rgba_unmultiplied(239, 68, 68, 28))
                        .stroke(Stroke::new(1.0_f32, Color32::from_rgb(239, 68, 68)))
                        .corner_radius(CornerRadius::same(6))
                        .inner_margin(8.0)
                        .show(ui, |ui| {
                            ui.set_width(ui.available_width());
                            ui.horizontal_wrapped(|ui| {
                                ui.add_enabled_ui(!is_running, |ui| {
                                    ui.checkbox(
                                        &mut self.error_scan_write_confirmed,
                                        RichText::new(
                                            "⚠️ 我已备份该盘重要数据，确认直接覆写物理扇区进行【写入+回读校验】扫描（所选区间数据将被永久清空，从 0 GB 扫描后需重新格式化）",
                                        )
                                        .strong()
                                        .color(Color32::from_rgb(248, 113, 113)),
                                    );
                                });
                            });
                        });
                }
            });
    }

    fn render_welcome_placeholder(&self, ui: &mut egui::Ui) {
        ui.add_space(16.0);
        egui::Frame::group(ui.style())
            .inner_margin(20.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.heading("欢迎使用 MyDiskTest Next");
                ui.add_space(6.0);
                ui.label("专为最新 Windows 11 与 macOS (Apple Silicon / Intel) 打造的原生高性能磁盘扩容与健康检测工具。");
                ui.add_space(10.0);

                ui.label(RichText::new("核心安全与精准保障：").strong());
                ui.label("• 绕过系统缓存直写直读（macOS F_NOCACHE + F_FULLFSYNC / Windows FILE_FLAG_NO_BUFFERING），杜绝内存缓存导致的虚高速度与漏检扩容盘。");
                ui.label("• 采用安全文件分片测试（自动适配 FAT32 单文件 4GB 限制），绝不破坏磁盘分区表与原有文件，测试结束或取消均自动清理临时文件。");
                ui.label("• 每个 4KB 扇区内置唯一批次 ID、全局逻辑偏移与 64 位校验和，可精准捕获「循环覆盖扩容」「黑洞丢弃扩容」与「闪存位翻转坏块」。");
                ui.add_space(8.0);
                ui.weak("请在左侧选择待测 U 盘 / SD 卡 / 移动硬盘（或选择自定义测试目录），点击右上角「▶ 开始测试」。");
            });
    }
}

fn render_log_console(ui: &mut egui::Ui, logs: &[String]) {
    ui.horizontal(|ui| {
        ui.strong("实时诊断日志");
        ui.weak(format!("（共 {} 条）", logs.len()));
    });
    ui.add_space(4.0);

    egui::Frame::group(ui.style())
        .inner_margin(8.0)
        .show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("log_console_scroll")
                .max_height(150.0)
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    for line in logs {
                        let color = if line.contains('🚨') || line.contains('❌') {
                            Color32::from_rgb(248, 113, 113)
                        } else if line.contains('⚠') {
                            Color32::from_rgb(251, 191, 36)
                        } else if line.contains('✅') {
                            Color32::from_rgb(74, 222, 128)
                        } else {
                            ui.visuals().text_color()
                        };
                        ui.label(RichText::new(line).monospace().size(12.0).color(color));
                    }
                });
        });
}

fn apply_visuals(ctx: &egui::Context, dark: bool) {
    let mut visuals = if dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    visuals.window_corner_radius = CornerRadius::same(8);
    if dark {
        visuals.panel_fill = Color32::from_rgb(17, 20, 26);
        visuals.extreme_bg_color = Color32::from_rgb(13, 16, 22);
    }
    ctx.set_visuals(visuals);
}
