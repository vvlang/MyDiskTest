use crate::chip::ChipInspection;
use crate::disk::{format_bytes, format_bytes_decimal, DiskInfo};
use crate::engine::repair::{
    analyze_repair_plan, validate_repair_target, ByteRange, RepairOperation, RepairRunState,
    RepairSeverity,
};
use crate::engine::{LiveTestSnapshot, TestMode};
use egui::{Color32, CornerRadius, RichText, Stroke, Ui};

const MIB: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepartitionStrategy {
    ShrinkSingle,
    IsolateBadZones,
}

pub struct RepairPanelState {
    /// Safety margin (in MiB) added around bad/slow zones during isolation repartitioning
    pub margin_mb: u64,
    /// Include slow / degraded NAND blocks (`BlockState::Slow` or below `slow_cutoff_mb_s`) in repair & masking
    pub include_slow_blocks: bool,
    /// Speed threshold (MB/s) for slow-zone masking & post-refresh verification (0 = all yellow Slow blocks)
    pub slow_cutoff_mb_s: f64,
    /// Optional manual bad range override (in MiB)
    pub manual_bad_start_mb: f64,
    pub manual_bad_end_mb: f64,
    pub use_manual_bad_range: bool,
    /// Allow marking clusters currently marked as allocated by files in FAT32/exFAT
    pub force_mark_allocated: bool,
    /// Repartition strategy
    pub strategy: RepartitionStrategy,
    /// Manual target shrink size in GiB (0.0 = use auto-diagnosed safe size)
    pub shrink_target_gb: f64,
    /// Target filesystem: "EXFAT" or "FAT32"
    pub target_fs: String,
    pub volume_label: String,
    /// Explicit user confirmation checkbox (reset automatically when switching disks!)
    pub confirm_backup_done: bool,
}

impl Default for RepairPanelState {
    fn default() -> Self {
        Self {
            margin_mb: 16,
            include_slow_blocks: false,
            slow_cutoff_mb_s: 5.0,
            manual_bad_start_mb: 0.0,
            manual_bad_end_mb: 0.0,
            use_manual_bad_range: false,
            force_mark_allocated: false,
            strategy: RepartitionStrategy::ShrinkSingle,
            shrink_target_gb: 0.0,
            target_fs: "EXFAT".to_string(),
            volume_label: "REPAIRED".to_string(),
            confirm_backup_done: false,
        }
    }
}

pub enum RepairPanelAction {
    None,
    JumpToTestMode(TestMode),
    StartOperation(RepairOperation),
    CancelOperation,
    RefreshDisks,
}

pub fn render_repair_panel(
    ui: &mut Ui,
    disk: Option<&DiskInfo>,
    snapshot: Option<&LiveTestSnapshot>,
    chip: Option<&ChipInspection>,
    repair_run: Option<&RepairRunState>,
    panel_state: &mut RepairPanelState,
) -> RepairPanelAction {
    let mut action = RepairPanelAction::None;
    let dark = ui.visuals().dark_mode;
    let card_bg = if dark {
        Color32::from_rgb(24, 29, 38)
    } else {
        Color32::from_rgb(246, 248, 252)
    };
    let card_border = if dark {
        Color32::from_rgb(48, 56, 70)
    } else {
        Color32::from_rgb(214, 222, 232)
    };

    let Some(disk) = disk else {
        ui.centered_and_justified(|ui| {
            ui.label("请先在左侧选择一个要检测或维修的 U 盘 / 移动存储设备。");
        });
        return action;
    };

    // Only reuse test snapshot if it belongs to the currently selected disk!
    let matching_snap = snapshot.filter(|s| s.disk.mount_point == disk.mount_point);
    let diag = analyze_repair_plan(
        disk,
        matching_snap,
        chip,
        panel_state.margin_mb,
        panel_state.include_slow_blocks,
        panel_state.slow_cutoff_mb_s,
    );
    let is_repair_running = repair_run.map(|r| r.running).unwrap_or(false);
    let target_check = validate_repair_target(disk);

    // ---- Card 1: Smart Repair Diagnosis & Controller MPTool Advisor ----
    egui::Frame::new()
        .fill(card_bg)
        .stroke(Stroke::new(1.0_f32, card_border))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(14.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.strong(RichText::new("🛠 坏块屏蔽与扩容盘维修中心（逻辑层安全修复 + 主控量产向导）").size(15.0));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .add_enabled(!is_repair_running, egui::Button::new("🔍 去错误扫描"))
                        .on_hover_text("先用零写入 HD Tune 错误扫描定位精确坏块坐标")
                        .clicked()
                    {
                        action = RepairPanelAction::JumpToTestMode(TestMode::ErrorScan);
                    }
                    if ui
                        .add_enabled(!is_repair_running, egui::Button::new("⚡ 去快速扩容"))
                        .on_hover_text("5~15 秒极速定位扩容盘真实闪存容量")
                        .clicked()
                    {
                        action = RepairPanelAction::JumpToTestMode(TestMode::QuickExpand);
                    }
                });
            });
            ui.separator();

            // Severity Banner
            let (badge_txt, badge_color) = match diag.severity {
                RepairSeverity::Healthy => ("✅ 未发现故障 / 待扫描", Color32::from_rgb(34, 197, 94)),
                RepairSeverity::RecoverableBadBlocks => {
                    ("🟡 检测到局部坏块 — 建议软修重映射 / FAT坏簇屏蔽", Color32::from_rgb(245, 158, 11))
                }
                RepairSeverity::FakeCapacityShrink => {
                    ("🔴 检测到扩容假盘 — 建议一键安全缩容修复", Color32::from_rgb(239, 68, 68))
                }
                RepairSeverity::NeedsMpTool => {
                    ("🚨 严重损坏或硬件写保护 — 建议使用官方主控量产工具开卡", Color32::from_rgb(239, 68, 68))
                }
            };

            egui::Frame::new()
                .fill(badge_color.linear_multiply(0.14))
                .stroke(Stroke::new(1.0_f32, badge_color))
                .corner_radius(CornerRadius::same(6))
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.label(RichText::new(badge_txt).strong().color(badge_color));
                    ui.add_space(2.0);
                    ui.label(&diag.summary_zh);
                    ui.add_space(4.0);
                    for tip in &diag.action_advice {
                        ui.small(RichText::new(format!("• {}", tip)).weak());
                    }
                });

            // Matched Controller & MPTool Advisory Card
            if let Some(ref mp) = diag.mp_tool {
                ui.add_space(8.0);
                egui::Frame::new()
                    .fill(if dark {
                        Color32::from_rgb(20, 32, 46)
                    } else {
                        Color32::from_rgb(236, 245, 255)
                    })
                    .stroke(Stroke::new(1.0_f32, Color32::from_rgb(14, 116, 144)))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(10.0)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.label(
                            RichText::new("🔬 物理层主控量产开卡建议（基于已识别主控与颗粒）")
                                .strong()
                                .color(Color32::from_rgb(56, 189, 248)),
                        );
                        ui.horizontal_wrapped(|ui| {
                            ui.small(format!("主控芯片：{}", mp.controller_label));
                            ui.separator();
                            ui.small(
                                RichText::new(format!("推荐工具：{}", mp.tool_name))
                                    .strong()
                                    .color(Color32::from_rgb(52, 211, 153)),
                            );
                        });
                        if let Some(ref fs) = mp.flash_summary {
                            ui.small(format!("闪存识别码：{}", fs));
                        }
                        ui.small(RichText::new(&mp.notes).weak());
                    });
            }
        });

    ui.add_space(10.0);

    // ---- Global Hard Safety Gate Banner ----
    if let Err(ref block_reason) = target_check {
        egui::Frame::new()
            .fill(Color32::from_rgb(239, 68, 68).linear_multiply(0.15))
            .stroke(Stroke::new(1.2_f32, Color32::from_rgb(239, 68, 68)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(12.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(format!("🔒 安全硬锁已生效：{}", block_reason))
                        .strong()
                        .color(Color32::from_rgb(248, 113, 113)),
                );
            });
    } else {
        egui::Frame::new()
            .fill(Color32::from_rgb(245, 158, 11).linear_multiply(0.12))
            .stroke(Stroke::new(1.0_f32, Color32::from_rgb(245, 158, 11)))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(10.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.checkbox(
                    &mut panel_state.confirm_backup_done,
                    RichText::new(format!(
                        "⚠️ 我已备份重要数据，确认对「{} ({})」执行底层写入 / 屏蔽维修操作（操作期间将短暂卸载该盘）",
                        disk.name,
                        disk.raw_disk_path.as_deref().unwrap_or(&disk.device_id)
                    ))
                    .strong()
                    .color(Color32::from_rgb(245, 158, 11)),
                );
            });
    }

    let can_execute = target_check.is_ok() && panel_state.confirm_backup_done && !is_repair_running;

    // Effective bad ranges: prefer persistent ranges from a just-finished soft remap, else diagnosed ranges,
    // or manual override if user enabled it.
    let mut effective_bad_ranges = if panel_state.use_manual_bad_range
        && panel_state.manual_bad_end_mb > panel_state.manual_bad_start_mb
    {
        vec![ByteRange {
            start: (panel_state.manual_bad_start_mb.max(1.0) * MIB as f64) as u64,
            end: ((panel_state.manual_bad_end_mb * MIB as f64) as u64).min(diag.disk_bytes),
        }]
    } else if let Some(rr) = repair_run {
        if !rr.persistent_bad_ranges.is_empty() {
            rr.persistent_bad_ranges.clone()
        } else {
            diag.bad_ranges.clone()
        }
    } else {
        diag.bad_ranges.clone()
    };
    effective_bad_ranges.retain(|r| r.end > r.start);

    ui.add_space(10.0);

    // ---- Two-Column Repair Tools: Left = Soft Remap + FAT Bad Cluster Mask | Right = Shrink / Isolate Repartition ----
    ui.columns(2, |cols| {
        // ---- Left Column: Soft Remap + FAT32/exFAT Bad-Cluster Mask ----
        egui::Frame::new()
            .fill(card_bg)
            .stroke(Stroke::new(1.0_f32, card_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(14.0)
            .show(&mut cols[0], |ui| {
                ui.set_width(ui.available_width());
                ui.strong(RichText::new("🔧 一、精细坏块/慢区软修复与 FAT 坏簇永久屏蔽").size(14.0));
                ui.small(
                    RichText::new("支持零散坏块与老化慢速区：先覆写刷新电荷/唤醒 FTL 重映射，仍不达标的再写入 FAT32/exFAT 永久坏簇表。")
                        .weak(),
                );
                ui.separator();

                // Slow-zone inclusion & custom speed threshold control
                ui.horizontal_wrapped(|ui| {
                    let slow_lbl = if diag.slow_block_count > 0 {
                        format!(
                            "🟡 同时纳入慢速/弱块区域（已检出 {} 块 / {}）",
                            diag.slow_block_count,
                            format_bytes(diag.total_slow_bytes)
                        )
                    } else {
                        "🟡 同时纳入慢速/弱块区域（提前屏蔽老化降速区）".to_string()
                    };
                    ui.checkbox(&mut panel_state.include_slow_blocks, slow_lbl);
                });
                if panel_state.include_slow_blocks {
                    ui.horizontal(|ui| {
                        ui.small("慢速判定阈值 (< MB/s，0 = 全部黄色慢块):");
                        ui.add(
                            egui::DragValue::new(&mut panel_state.slow_cutoff_mb_s)
                                .range(0.0..=500.0)
                                .speed(0.5)
                                .fixed_decimals(1),
                        );
                    });
                }
                ui.add_space(4.0);

                if effective_bad_ranges.is_empty() {
                    ui.colored_label(
                        Color32::from_rgb(148, 163, 184),
                        "当前无已定位的坏块/慢速区间（请先运行「🔍 错误扫描」、勾选上方纳入慢速区，或手动输入区间）。",
                    );
                } else {
                    let total_bad: u64 = effective_bad_ranges.iter().map(|r| r.len()).sum();
                    ui.label(
                        RichText::new(format!(
                            "已锁定 {} 段目标修复/屏蔽区间（合计 {}）：",
                            effective_bad_ranges.len(),
                            format_bytes(total_bad)
                        ))
                        .strong(),
                    );
                    for (i, r) in effective_bad_ranges.iter().take(5).enumerate() {
                        ui.small(format!(
                            "  #{}: {} ~ {}（{}）",
                            i + 1,
                            format_bytes(r.start),
                            format_bytes(r.end),
                            format_bytes(r.len())
                        ));
                    }
                    if effective_bad_ranges.len() > 5 {
                        ui.small(format!("  ... 及另外 {} 段", effective_bad_ranges.len() - 5));
                    }
                }

                ui.add_space(6.0);
                ui.checkbox(&mut panel_state.use_manual_bad_range, "手动指定故障/慢速区间 (MiB)");
                if panel_state.use_manual_bad_range {
                    ui.horizontal(|ui| {
                        ui.small("起始 MiB:");
                        ui.add(
                            egui::DragValue::new(&mut panel_state.manual_bad_start_mb)
                                .range(1.0..=2_000_000.0)
                                .speed(1.0),
                        );
                        ui.small("结束 MiB:");
                        ui.add(
                            egui::DragValue::new(&mut panel_state.manual_bad_end_mb)
                                .range(1.0..=2_000_000.0)
                                .speed(1.0),
                        );
                    });
                }

                ui.add_space(8.0);
                let has_bad = !effective_bad_ranges.is_empty();

                // Action 1: Soft FTL Remap & NAND Charge Refresh (with optional speed check for slow blocks!)
                let remap_btn = egui::Button::new(
                    RichText::new("⚡ 步骤 1：定向覆写刷新 / 唤醒主控 FTL 重映射")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(37, 99, 235))
                .min_size(egui::vec2(ui.available_width(), 34.0));
                if ui
                    .add_enabled(can_execute && has_bad, remap_btn)
                    .on_hover_text("向故障或慢速扇区覆写清零+校验码并测速回读：读干扰造成的慢区常能恢复全速，仍不达标的自动留给步骤 2 永久屏蔽")
                    .clicked()
                {
                    let min_good = if panel_state.include_slow_blocks {
                        panel_state.slow_cutoff_mb_s
                    } else {
                        0.0
                    };
                    action = RepairPanelAction::StartOperation(RepairOperation::SoftRemap {
                        ranges: effective_bad_ranges.clone(),
                        min_good_mb_s: min_good,
                    });
                }

                ui.add_space(8.0);
                ui.checkbox(
                    &mut panel_state.force_mark_allocated,
                    "同时强制标记已被文件占用的损坏簇（默认仅标记空闲簇以保护好文件）",
                );

                // Action 2: FAT32/exFAT Bad Cluster Mask
                let mask_btn = egui::Button::new(
                    RichText::new("🛡 步骤 2：写入 FAT32 / exFAT 永久坏簇屏蔽表")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(14, 116, 144))
                .min_size(egui::vec2(ui.available_width(), 34.0));
                if ui
                    .add_enabled(can_execute && has_bad, mask_btn)
                    .on_hover_text("直接向 FAT32 (0x0FFFFFF7) 或 exFAT (0xFFFFFFF7) 簇表写入永久坏簇标记，全平台永不分配")
                    .clicked()
                {
                    action = RepairPanelAction::StartOperation(RepairOperation::MarkFatBadClusters {
                        ranges: effective_bad_ranges.clone(),
                        force_mark_allocated: panel_state.force_mark_allocated,
                    });
                }
            });

        // ---- Right Column: Shrink Fake Capacity / Bad-Zone Isolation Repartition ----
        egui::Frame::new()
            .fill(card_bg)
            .stroke(Stroke::new(1.0_f32, card_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(14.0)
            .show(&mut cols[1], |ui| {
                ui.set_width(ui.available_width());
                ui.strong(RichText::new("✂️ 二、扩容盘安全缩容 / 坏区隔离重分区").size(14.0));
                ui.small(
                    RichText::new("重建标准 MBR 分区表并自动格式化，将尾部扩容假区或中间大片坏区彻底隔离为未分配空间（会清空该盘数据）。")
                        .weak(),
                );
                ui.separator();

                ui.horizontal(|ui| {
                    ui.radio_value(
                        &mut panel_state.strategy,
                        RepartitionStrategy::ShrinkSingle,
                        "扩容盘安全缩容（单健康分区）",
                    );
                    ui.radio_value(
                        &mut panel_state.strategy,
                        RepartitionStrategy::IsolateBadZones,
                        "坏区隔离（最多 4 健康分区）",
                    );
                });

                ui.add_space(6.0);
                let planned_ranges: Vec<ByteRange> = match panel_state.strategy {
                    RepartitionStrategy::ShrinkSingle => {
                        let default_gb = diag
                            .recommended_shrink_bytes
                            .map(|b| (b as f64) / (1024.0 * 1024.0 * 1024.0))
                            .unwrap_or_else(|| {
                                ((diag.disk_bytes as f64) / (1024.0 * 1024.0 * 1024.0) * 0.90)
                                    .max(0.1)
                            });
                        if panel_state.shrink_target_gb <= 0.0 {
                            panel_state.shrink_target_gb = (default_gb * 100.0).round() / 100.0;
                        }
                        let max_gb = ((diag.disk_bytes.saturating_sub(2 * MIB)) as f64)
                            / (1024.0 * 1024.0 * 1024.0);
                        ui.horizontal(|ui| {
                            ui.label("保留安全容量 (GiB):");
                            ui.add(
                                egui::DragValue::new(&mut panel_state.shrink_target_gb)
                                    .range(0.06..=max_gb.max(0.1))
                                    .speed(0.1)
                                    .fixed_decimals(2),
                            );
                            if let Some(rec) = diag.recommended_shrink_bytes {
                                if ui.small_button("填入推荐值").clicked() {
                                    panel_state.shrink_target_gb =
                                        ((rec as f64) / (1024.0 * 1024.0 * 1024.0) * 100.0).round()
                                            / 100.0;
                                }
                            }
                        });
                        let target_bytes =
                            ((panel_state.shrink_target_gb * 1024.0 * 1024.0 * 1024.0) as u64
                                / MIB)
                                * MIB;
                        let end = (MIB + target_bytes).min(diag.disk_bytes);
                        if end > MIB + 32 * MIB {
                            vec![ByteRange { start: MIB, end }]
                        } else {
                            Vec::new()
                        }
                    }
                    RepartitionStrategy::IsolateBadZones => {
                        ui.horizontal(|ui| {
                            ui.label("坏区前后隔离保护缓冲 (MiB):");
                            ui.add(
                                egui::DragValue::new(&mut panel_state.margin_mb)
                                    .range(0..=512)
                                    .speed(4),
                            );
                        });
                        diag.healthy_segments.clone()
                    }
                };

                ui.horizontal(|ui| {
                    ui.label("文件系统:");
                    ui.radio_value(&mut panel_state.target_fs, "EXFAT".to_string(), "exFAT (通用大文件)");
                    ui.radio_value(&mut panel_state.target_fs, "FAT32".to_string(), "FAT32 (≤32GB兼容)");
                });
                ui.horizontal(|ui| {
                    ui.label("新卷标:");
                    ui.add(
                        egui::TextEdit::singleline(&mut panel_state.volume_label)
                            .desired_width(120.0)
                            .char_limit(11),
                    );
                });

                ui.add_space(4.0);
                if planned_ranges.is_empty() {
                    ui.colored_label(
                        Color32::from_rgb(239, 68, 68),
                        "未能计算出 ≥ 64 MiB 的连续健康分区。",
                    );
                } else {
                    let total_ok: u64 = planned_ranges.iter().map(|r| r.len()).sum();
                    ui.small(
                        RichText::new(format!(
                            "分区预览：将创建 {} 个健康分区（总可用 {}，原盘标称 {}）：",
                            planned_ranges.len(),
                            format_bytes(total_ok),
                            format_bytes_decimal(diag.disk_bytes)
                        ))
                        .color(Color32::from_rgb(52, 211, 153)),
                    );
                    for (i, r) in planned_ranges.iter().enumerate() {
                        ui.small(format!(
                            "  分区 #{}: {} ~ {}（{}）",
                            i + 1,
                            format_bytes(r.start),
                            format_bytes(r.end),
                            format_bytes(r.len())
                        ));
                    }
                }

                ui.add_space(8.0);
                let repart_btn = egui::Button::new(
                    RichText::new("✂️ 执行安全缩容 / 坏区隔离重分区并格式化")
                        .strong()
                        .color(Color32::WHITE),
                )
                .fill(Color32::from_rgb(220, 38, 38))
                .min_size(egui::vec2(ui.available_width(), 34.0));
                if ui
                    .add_enabled(can_execute && !planned_ranges.is_empty(), repart_btn)
                    .on_hover_text("重写标准 MBR 仅保留健康区间并自动格式化，彻底隔离扩容假区与大片坏块")
                    .clicked()
                {
                    action = RepairPanelAction::StartOperation(RepairOperation::RepartitionHealthy {
                        healthy_ranges: planned_ranges,
                        filesystem: panel_state.target_fs.clone(),
                        volume_label: panel_state.volume_label.clone(),
                    });
                }
            });
    });

    // ---- Card 4: Live Repair Progress & Operation Logs ----
    if let Some(rr) = repair_run {
        ui.add_space(10.0);
        egui::Frame::new()
            .fill(card_bg)
            .stroke(Stroke::new(1.0_f32, card_border))
            .corner_radius(CornerRadius::same(8))
            .inner_margin(14.0)
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.horizontal(|ui| {
                    ui.strong(&rr.phase_label);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if rr.running {
                            if ui.button("⏹ 安全停止").clicked() {
                                action = RepairPanelAction::CancelOperation;
                            }
                        } else if ui.button("🔄 刷新磁盘列表").clicked() {
                            action = RepairPanelAction::RefreshDisks;
                        }
                    });
                });
                ui.add_space(4.0);
                ui.add(
                    egui::ProgressBar::new(rr.progress.clamp(0.0, 1.0))
                        .show_percentage()
                        .animate(rr.running)
                        .desired_height(16.0),
                );
                if let Some(ref sum) = rr.summary {
                    ui.add_space(6.0);
                    let col = if rr.success == Some(true) {
                        Color32::from_rgb(52, 211, 153)
                    } else {
                        Color32::from_rgb(248, 113, 113)
                    };
                    ui.label(RichText::new(sum).strong().color(col));
                }
                if !rr.logs.is_empty() {
                    ui.add_space(6.0);
                    egui::ScrollArea::vertical()
                        .id_salt("repair_logs_scroll")
                        .max_height(130.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in &rr.logs {
                                ui.small(RichText::new(line).monospace());
                            }
                        });
                }
            });
    }

    action
}
