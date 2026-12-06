use crate::chip::ChipInspection;
use crate::disk::direct_io::{AlignedBuffer, DirectFile};
use crate::disk::{format_bytes, format_bytes_decimal, DiskInfo};
use crate::engine::pattern::{fill_buffer, generate_run_id, verify_buffer, VerifyStatus};
use crate::engine::{BlockState, LiveTestSnapshot, Verdict};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECTOR_SIZE: u64 = 512;
const MIB: u64 = 1024 * 1024;
const PART_ALIGN_BYTES: u64 = 1024 * 1024; // Standard 1 MiB (2048 sectors) partition alignment
const REMAP_IO_SIZE: usize = 64 * 1024; // 64 KiB aligned overwrite/verify chunk
const MBR_MAX_SECTORS: u64 = u32::MAX as u64; // 2 TiB MBR limit

/// Contiguous byte range `[start, end)` on the physical disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn len(&self) -> u64 {
        self.end.saturating_sub(self.start)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RepairSeverity {
    /// No faults detected yet (or drive passed cleanly)
    Healthy,
    /// Localized bad blocks detected: soft FTL remap and/or FAT32/exFAT bad-cluster mask recommended
    RecoverableBadBlocks,
    /// Fake/expanded capacity detected: shrink partition to real flash capacity recommended
    FakeCapacityShrink,
    /// Severe physical degradation or hardware write-protect: official controller MPTool recommended
    NeedsMpTool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MpToolAdvice {
    pub controller_label: String,
    pub tool_name: String,
    pub flash_summary: Option<String>,
    pub notes: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RepairDiagnosis {
    pub severity: RepairSeverity,
    pub disk_bytes: u64,
    pub bad_ranges: Vec<ByteRange>,
    pub slow_ranges: Vec<ByteRange>,
    pub healthy_segments: Vec<ByteRange>,
    pub total_bad_bytes: u64,
    pub total_slow_bytes: u64,
    pub bad_block_count: usize,
    pub slow_block_count: usize,
    pub estimated_real_bytes: Option<u64>,
    pub recommended_shrink_bytes: Option<u64>,
    pub summary_zh: String,
    pub action_advice: Vec<String>,
    pub mp_tool: Option<MpToolAdvice>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op")]
pub enum RepairOperation {
    /// Overwrites damaged or slow LBA ranges with zeros + verification pattern and reads back
    /// to trigger controller FTL internal spare-block remapping or NAND charge refresh.
    SoftRemap {
        ranges: Vec<ByteRange>,
        /// If > 0.0, blocks that verify OK but still read slower than this MB/s threshold
        /// remain in `persistent_bad_ranges` so they can be permanently masked in Step 2!
        #[serde(default)]
        min_good_mb_s: f64,
    },
    /// Marks damaged byte ranges as permanent Bad Clusters in FAT32 (`0x0FFFFFF7`) or
    /// exFAT (`0xFFFFFFF7`) FAT tables so the OS never allocates them again.
    MarkFatBadClusters {
        ranges: Vec<ByteRange>,
        /// If true, also mark clusters that are currently marked as allocated by files.
        force_mark_allocated: bool,
    },
    /// Writes a clean MBR containing only the specified healthy partition range(s)
    /// (shrink for fake-capacity drives, or multi-partition bad-zone isolation) and formats them.
    RepartitionHealthy {
        healthy_ranges: Vec<ByteRange>,
        /// Target filesystem label ("EXFAT" or "FAT32")
        filesystem: String,
        volume_label: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct RepairJobSpec {
    raw_disk_path: String,
    mount_point: String,
    disk_bytes: u64,
    operation: RepairOperation,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
enum RepairEvent {
    Phase { label: String },
    Progress { progress: f32 },
    Log { msg: String },
    Done {
        success: bool,
        summary: String,
        remapped_count: usize,
        persistent_bad_ranges: Vec<ByteRange>,
        masked_clusters: usize,
    },
}

#[derive(Debug, Clone)]
pub struct RepairRunState {
    pub running: bool,
    pub progress: f32,
    pub phase_label: String,
    pub logs: Vec<String>,
    pub success: Option<bool>,
    pub summary: Option<String>,
    pub remapped_count: usize,
    pub persistent_bad_ranges: Vec<ByteRange>,
    pub masked_clusters: usize,
}

impl Default for RepairRunState {
    fn default() -> Self {
        Self {
            running: false,
            progress: 0.0,
            phase_label: "就绪".to_string(),
            logs: Vec::new(),
            success: None,
            summary: None,
            remapped_count: 0,
            persistent_bad_ranges: Vec::new(),
            masked_clusters: 0,
        }
    }
}

// =============================================================================
// 1. Smart Repair Diagnosis & Controller MPTool Advisor
// =============================================================================

pub fn analyze_repair_plan(
    disk: &DiskInfo,
    snapshot: Option<&LiveTestSnapshot>,
    chip: Option<&ChipInspection>,
    margin_mb: u64,
    include_slow_blocks: bool,
    slow_cutoff_mb_s: f64,
) -> RepairDiagnosis {
    let disk_bytes = disk.physical_bytes.max(disk.total_bytes);
    let margin_bytes = margin_mb * MIB;

    let mut raw_bad: Vec<ByteRange> = Vec::new();
    let mut raw_slow: Vec<ByteRange> = Vec::new();
    let mut bad_block_count = 0usize;
    let mut slow_block_count = 0usize;
    let mut estimated_real_bytes: Option<u64> = None;
    let mut is_fake = false;

    if let Some(snap) = snapshot {
        if let Verdict::FakeCapacity {
            estimated_real_bytes: real,
            ..
        } = snap.verdict
        {
            is_fake = true;
            estimated_real_bytes = Some(real);
        }

        for cell in &snap.blocks {
            let cell_end = cell
                .offset_bytes
                .saturating_add(cell.size_bytes.max(64 * 1024))
                .min(disk_bytes);
            match cell.state {
                BlockState::Bad | BlockState::Wrapped => {
                    bad_block_count += 1;
                    if cell_end > cell.offset_bytes {
                        raw_bad.push(ByteRange {
                            start: cell.offset_bytes,
                            end: cell_end,
                        });
                    }
                }
                BlockState::Slow => {
                    slow_block_count += 1;
                    let meets_cutoff = slow_cutoff_mb_s <= 0.0
                        || cell.read_mb_s <= 0.0
                        || (cell.read_mb_s as f64) < slow_cutoff_mb_s;
                    if meets_cutoff && cell_end > cell.offset_bytes {
                        raw_slow.push(ByteRange {
                            start: cell.offset_bytes,
                            end: cell_end,
                        });
                    }
                }
                BlockState::SpeedDrop => {
                    // Sudden speed-drop blocks are always eligible for slow/degraded zone refresh & masking!
                    slow_block_count += 1;
                    if cell_end > cell.offset_bytes {
                        raw_slow.push(ByteRange {
                            start: cell.offset_bytes,
                            end: cell_end,
                        });
                    }
                }
                BlockState::Good => {
                    // If user set a stricter custom slow threshold (e.g. < 15 MB/s), catch slow-ish Good blocks too!
                    if slow_cutoff_mb_s > 0.0
                        && cell.read_mb_s > 0.0
                        && (cell.read_mb_s as f64) < slow_cutoff_mb_s
                        && cell_end > cell.offset_bytes
                    {
                        slow_block_count += 1;
                        raw_slow.push(ByteRange {
                            start: cell.offset_bytes,
                            end: cell_end,
                        });
                    }
                }
                _ => {}
            }
        }
        for bs in &snap.bad_sectors {
            let end = bs.offset_bytes.saturating_add(64 * 1024).min(disk_bytes);
            if end <= bs.offset_bytes {
                continue;
            }
            if bs.is_hard_error {
                raw_bad.push(ByteRange {
                    start: bs.offset_bytes,
                    end,
                });
            } else if bs.reason.contains("突发掉速")
                || slow_cutoff_mb_s <= 0.0
                || bs.speed_mb_s < slow_cutoff_mb_s
            {
                raw_slow.push(ByteRange {
                    start: bs.offset_bytes,
                    end,
                });
            }
        }
    }

    let slow_ranges = merge_ranges(raw_slow, 0);
    let total_slow_bytes: u64 = slow_ranges.iter().map(|r| r.len()).sum();

    if include_slow_blocks {
        raw_bad.extend(slow_ranges.iter().copied());
    }
    let bad_ranges = merge_ranges(raw_bad, 0);
    let total_bad_bytes: u64 = bad_ranges.iter().map(|r| r.len()).sum();

    // Compute healthy usable partitions (up to 4 MBR primary partitions, skipping bad ranges + safety margin)
    let mut excluded = Vec::new();
    if let Some(real) = estimated_real_bytes {
        if real < disk_bytes {
            let safe_cut = align_down(real.saturating_sub(margin_bytes.max(16 * MIB)), PART_ALIGN_BYTES);
            excluded.push(ByteRange {
                start: safe_cut,
                end: disk_bytes,
            });
        }
    }
    for r in &bad_ranges {
        excluded.push(ByteRange {
            start: r.start.saturating_sub(margin_bytes),
            end: r.end.saturating_add(margin_bytes).min(disk_bytes),
        });
    }
    let excluded_merged = merge_ranges(excluded, PART_ALIGN_BYTES);
    let healthy_segments = compute_healthy_segments(disk_bytes, &excluded_merged);

    let recommended_shrink_bytes = if let Some(real) = estimated_real_bytes {
        // Leave 4% safety buffer (min 16 MiB) below the wrap boundary, aligned down to 16 MiB
        let buf = (real / 25).max(16 * MIB);
        let safe = align_down(real.saturating_sub(buf), 16 * MIB);
        if safe >= 64 * MIB {
            Some(safe)
        } else {
            None
        }
    } else if let Some(first_seg) = healthy_segments.first() {
        if !bad_ranges.is_empty() && first_seg.len() >= 64 * MIB {
            Some(align_down(first_seg.len(), 16 * MIB))
        } else {
            None
        }
    } else {
        None
    };

    let mp_tool = chip.and_then(build_mp_tool_advice);

    let bad_ratio = if disk_bytes > 0 {
        total_bad_bytes as f64 / disk_bytes as f64
    } else {
        0.0
    };

    let (severity, summary_zh, mut action_advice) = if disk.is_read_only {
        (
            RepairSeverity::NeedsMpTool,
            "目标设备已进入只读/硬件写保护状态，逻辑层无法写入修复！".to_string(),
            vec![
                "U 盘主控在检测到大量 NAND 坏块或固件异常时会自动锁死为只读保护数据。".to_string(),
                "逻辑层坏簇屏蔽与重分区均无法解除主控硬件写保护，请先抢救备份重要数据。".to_string(),
                "如需复活该 U 盘，请使用下方匹配的主控量产工具（MPTool）进行低格开卡。".to_string(),
            ],
        )
    } else if is_fake {
        let real = estimated_real_bytes.unwrap_or(0);
        let rec = recommended_shrink_bytes
            .map(format_bytes)
            .unwrap_or_else(|| "无法安全缩容".to_string());
        (
            RepairSeverity::FakeCapacityShrink,
            format!(
                "检测到扩容假容量设备（标称 {}，实测真实闪存约 {}）！",
                format_bytes_decimal(disk_bytes),
                format_bytes(real)
            ),
            vec![
                format!(
                    "推荐执行「一键安全缩容修复」：重写 MBR 分区表，仅保留前 {} 安全健康空间并屏蔽尾部假容量区。",
                    rec
                ),
                "缩容后无论插在 Windows / macOS / 车载 / 电视上都不会再发生文件循环覆盖损坏。".to_string(),
                "如果希望彻底修改 U 盘固件标称容量，也可结合下方主控量产工具重新开卡。".to_string(),
            ],
        )
    } else if !bad_ranges.is_empty() && bad_ratio >= 0.25 {
        (
            RepairSeverity::NeedsMpTool,
            format!(
                "检测到严重大面积坏块（{} 个故障区间，受损约 {:.1}%），闪存颗粒可能已接近寿命终点。",
                bad_ranges.len(),
                bad_ratio * 100.0
            ),
            vec![
                "受损比例过高，不建议继续存放重要资料；如需抢救性使用，可尝试先做「主控重映射」或「坏区隔离重分区」。".to_string(),
                "若闪存仍可擦写，建议使用对应主控量产工具（MPTool）重新扫描物理坏块表并降容开卡。".to_string(),
            ],
        )
    } else if !bad_ranges.is_empty() {
        let mode_hint = if include_slow_blocks && !slow_ranges.is_empty() {
            format!(
                "已纳入 {} 处故障/慢速弱块区间（硬坏块 {} / 慢速块 {}），可执行刷新提速或永久屏蔽！",
                bad_ranges.len(),
                bad_block_count,
                slow_block_count
            )
        } else {
            format!(
                "发现 {} 处损坏区间（共 {} 坏块 / {} 慢速块），可通过软件逻辑层屏蔽修复！",
                bad_ranges.len(),
                bad_block_count,
                slow_block_count
            )
        };
        (
            RepairSeverity::RecoverableBadBlocks,
            mode_hint,
            vec![
                "第 1 步（推荐）：点击「定向覆写唤醒主控重映射 / 刷新电荷」——对慢速区尤其有效（常可将读干扰掉速块直接恢复全速），仍未达标/损坏的块会自动留给第 2 步。".to_string(),
                "第 2 步：对刷新后仍慢速或损坏的区间，点击「FAT32 / exFAT 坏簇表精准屏蔽」将其永久标为坏簇。".to_string(),
                "备选方案：若坏块或慢区集中在某一大段，可直接执行「坏区隔离重分区」，彻底绕开整段区域。".to_string(),
            ],
        )
    } else if !slow_ranges.is_empty() {
        (
            RepairSeverity::RecoverableBadBlocks,
            format!(
                "未发现硬坏块，但检测到 {} 处慢速/弱块区域（共 {} 个慢速块，合计 {}）。",
                slow_ranges.len(),
                slow_block_count,
                format_bytes(total_slow_bytes)
            ),
            vec![
                "勾选下方「同时纳入慢速/弱块区域」即可一键对这些慢区执行定向覆写刷新（补充 NAND 电荷、恢复读写速度）！".to_string(),
                "如果覆写刷新后依然很慢，说明该区域闪存颗粒已明显老化，可直接写入 FAT32/exFAT 坏簇屏蔽表或隔离重分区永久避开。".to_string(),
            ],
        )
    } else {
        (
            RepairSeverity::Healthy,
            if snapshot.is_some() {
                "当前检测结果未发现硬坏块或扩容异常，设备健康，无需屏蔽维修。".to_string()
            } else {
                "尚未对当前设备执行坏块扫描或扩容测试；请先运行「🔍 错误扫描」或「⚡ 快速扩容」定位故障区域，或在下方手动指定缩容容量。".to_string()
            },
            vec![
                "推荐流程：先运行「🔍 错误扫描」（零写入）或「⚡ 快速扩容」定位准确坏块坐标或真实容量，再回到本页一键修复。".to_string(),
                "如果您已经知道扩容盘的真实容量（如 128GB 假盘实际 16GB），也可以直接在下方手动输入目标容量执行安全缩容。".to_string(),
            ],
        )
    };

    if let Some(insp) = chip {
        if let Some(ref fr) = insp.flash_record {
            if fr.is_downgraded {
                action_advice.push(
                    "⚠️ 检测到 SpecTek (美光大S) 降级/白片颗粒：此类颗粒寿命与坏块率偏高，屏蔽维修后也请勿存放唯一重要数据。".to_string(),
                );
            }
        }
    }

    RepairDiagnosis {
        severity,
        disk_bytes,
        bad_ranges,
        slow_ranges,
        healthy_segments,
        total_bad_bytes,
        total_slow_bytes,
        bad_block_count,
        slow_block_count,
        estimated_real_bytes,
        recommended_shrink_bytes,
        summary_zh,
        action_advice,
        mp_tool,
    }
}

fn build_mp_tool_advice(insp: &ChipInspection) -> Option<MpToolAdvice> {
    let vendor = insp
        .firmware_vendor_hint
        .as_deref()
        .or_else(|| insp.controller_match.as_ref().map(|m| m.primary.chip_vendor.as_str()))
        .unwrap_or("");
    let ctrl = insp
        .firmware_controller_hint
        .as_deref()
        .or_else(|| insp.controller_match.as_ref().map(|m| m.primary.controller.as_str()))
        .unwrap_or("");
    if vendor.is_empty() && ctrl.is_empty() {
        return None;
    }

    let combined = format!("{} {}", vendor, ctrl).to_ascii_uppercase();
    let (tool_name, notes) = if combined.contains("IS918") || combined.contains("18002") || combined.contains("ASOLID") || combined.contains("AS325") {
        (
            "Innostor IS918 MPTool / ASolid 点序量产工具",
            "点序/银灿 IS918/AS325x 系列需匹配对应颗粒的 IS918MPTool（支持 3D TLC/QLC 与三星/铠侠/美光颗粒配置）。",
        )
    } else if combined.contains("IS902") || combined.contains("IS903") || combined.contains("IS916") || combined.contains("IS917") || combined.contains("INNOSTOR") {
        (
            "Innostor 银灿量产工具 (IS902/IS903/IS917 MPTool)",
            "银灿经典 USB 3.0 主控请按精确型号（如 IS902E / IS903 / IS917）下载对应版本 MPTool 进行开卡与物理坏块屏蔽。",
        )
    } else if combined.contains("PS2251") || combined.contains("PS23") || combined.contains("PHISON") {
        (
            "Phison 群联 MPALL / ST-TOOL / Phison Restore",
            "群联主控可先尝试官方 Phison Restore 救砖，或使用 MPALL / ST-TOOL 匹配精确主控代号（如 PS2251-19 / PS2251-09）量产。",
        )
    } else if combined.contains("SM32") || combined.contains("SMI") || combined.contains("SILICON MOTION") {
        (
            "SMI 慧荣量产工具 (SMI MPTool / Dyna MPTool)",
            "慧荣 SM3267/SM3268/SM3271/SM3280/SM3281/SM3282 支持极佳，按主控型号匹配对应年份的 SMI MPTool 即可自动扫坏块降容开卡。",
        )
    } else if combined.contains("AU69") || combined.contains("SC908") || combined.contains("ALCOR") {
        (
            "AlcorMP 安国量产工具",
            "安国 AU6989SN-GT/GTA/GTB/GTE 等主控请使用对应版本的 AlcorMP（注意勾选低格扫坏块与匹配 Flash ID）。",
        )
    } else if combined.contains("CBM20") || combined.contains("CBM21") || combined.contains("CHIPSBANK") {
        (
            "Chipsbank 芯邦 UMPTool / APTool",
            "芯邦 CBM2098/CBM2099/CBM2199 系列可直接使用芯邦官方 UMPTool 一键量产屏蔽坏块。",
        )
    } else if combined.contains("FC117") || combined.contains("FC130") || combined.contains("FIRSTCHIP") {
        (
            "FirstChip 一芯 MpTools",
            "一芯 FC1178/FC1179 主控请使用对应版本的 FirstChip MpTools。",
        )
    } else if combined.contains("SG158") || combined.contains("DM82") || combined.contains("YEESTOR") || combined.contains("YS908") {
        (
            "Yeestor 得一微 / SiliconGo 量产工具 (MPTool)",
            "得一微/硅格主控需按 SG1580/SG1581/YS908x 型号匹配官方 MPTool。",
        )
    } else if combined.contains("SSS66") || combined.contains("TC58NC") {
        (
            "SSS 鑫创 3S USB MP Utility",
            "鑫创/东芝联名主控（SSS6690..SSS6698）需在 3S MP Utility 中选择匹配的 ISP 与 INI 配置。",
        )
    } else if combined.contains("SK62") || combined.contains("SKYMEDI") {
        (
            "Skymedi 擎泰 PDT 量产工具",
            "擎泰 SK6211/SK6221/SK6226/SK6231 使用对应版本的 Skymedi PDT 工具开卡。",
        )
    } else if combined.contains("IT11") || combined.contains("UT16") || combined.contains("ITE") {
        (
            "ITE 联阳 DtMPTool / UFDUtility",
            "联阳 IT1167/IT1176/UT165 系列使用联阳官方 DtMPTool。",
        )
    } else {
        (
            "对应主控厂商量产工具 (MPTool)",
            "如需物理层重建 FTL 坏块表，请依据主控型号与闪存识别码在量产网/USBDev 查找对应 MPTool。",
        )
    };

    let flash_summary = insp.flash_id_hex.as_ref().map(|fid| {
        if let Some(ref fr) = insp.flash_record {
            let part = fr
                .part_numbers
                .first()
                .map(|s| format!(" {}", s))
                .unwrap_or_default();
            format!("{} — {} [{}]{}", fid, fr.manufacturer, fr.flash_type, part)
        } else {
            fid.clone()
        }
    });

    Some(MpToolAdvice {
        controller_label: format!("{} {}", vendor, ctrl).trim().to_string(),
        tool_name: tool_name.to_string(),
        flash_summary,
        notes: notes.to_string(),
    })
}

pub fn merge_ranges(mut ranges: Vec<ByteRange>, gap_tolerance: u64) -> Vec<ByteRange> {
    ranges.retain(|r| r.end > r.start);
    if ranges.is_empty() {
        return ranges;
    }
    ranges.sort_by_key(|r| (r.start, r.end));
    let mut merged = Vec::with_capacity(ranges.len());
    let mut cur = ranges[0];
    for r in ranges.into_iter().skip(1) {
        if r.start <= cur.end.saturating_add(gap_tolerance) {
            cur.end = cur.end.max(r.end);
        } else {
            merged.push(cur);
            cur = r;
        }
    }
    merged.push(cur);
    merged
}

pub fn compute_healthy_segments(disk_bytes: u64, excluded: &[ByteRange]) -> Vec<ByteRange> {
    let usable_start = PART_ALIGN_BYTES;
    let usable_end = align_down(
        disk_bytes.min(MBR_MAX_SECTORS * SECTOR_SIZE),
        PART_ALIGN_BYTES,
    );
    if usable_end <= usable_start + 32 * MIB {
        return Vec::new();
    }

    let mut segs = Vec::new();
    let mut cursor = usable_start;
    for ex in excluded {
        let ex_s = ex.start.max(usable_start);
        let ex_e = ex.end.min(usable_end);
        if ex_e <= ex_s {
            continue;
        }
        if ex_s > cursor {
            let s = align_up(cursor, PART_ALIGN_BYTES);
            let e = align_down(ex_s, PART_ALIGN_BYTES);
            if e.saturating_sub(s) >= 64 * MIB {
                segs.push(ByteRange { start: s, end: e });
            }
        }
        cursor = cursor.max(ex_e);
    }
    if usable_end > cursor {
        let s = align_up(cursor, PART_ALIGN_BYTES);
        let e = align_down(usable_end, PART_ALIGN_BYTES);
        if e.saturating_sub(s) >= 64 * MIB {
            segs.push(ByteRange { start: s, end: e });
        }
    }
    // MBR supports at most 4 primary partitions; keep the 4 largest healthy segments in LBA order
    if segs.len() > 4 {
        segs.sort_by(|a, b| b.len().cmp(&a.len()));
        segs.truncate(4);
        segs.sort_by_key(|r| r.start);
    }
    segs
}

fn align_down(v: u64, align: u64) -> u64 {
    (v / align) * align
}

fn align_up(v: u64, align: u64) -> u64 {
    ((v.saturating_add(align - 1)) / align) * align
}

// =============================================================================
// 2. Pure Binary Disk Format Implementations (Tested on Synthetic Images!)
// =============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FatKind {
    Fat32,
    ExFat,
}

#[derive(Debug, Clone)]
pub struct FatVolumeLayout {
    pub kind: FatKind,
    pub partition_offset: u64,
    #[allow(dead_code)]
    pub bytes_per_sector: u64,
    #[allow(dead_code)]
    pub sectors_per_cluster: u64,
    pub cluster_size: u64,
    pub fat_start_offset: u64,
    pub fat_length_bytes: u64,
    pub num_fats: u64,
    pub data_start_offset: u64,
    pub max_cluster: u64,
}

/// Inspects a raw disk (or volume) to locate the primary FAT32 or exFAT data partition layout.
/// Supports:
/// 1. Superfloppy / logical volume VBR directly at LBA 0
/// 2. GPT partition tables (`EFI PART` at LBA 1 — automatically skips small EFI System Partitions
///    and selects the largest user FAT32/exFAT data partition)
/// 3. Standard MBR primary partitions (0x1BE..0x1FE) AND Extended MBR (0x05 / 0x0F) logical partitions
pub fn parse_fat_volume_layout(dev: &mut DirectFile) -> Result<FatVolumeLayout, String> {
    let mut head = AlignedBuffer::new(4096);
    dev.read_at(0, &mut head)
        .map_err(|e| format!("读取扇区 0 失败: {}", e))?;
    let s0 = &head.as_slice()[..512];

    // 1. Check if sector 0 itself is a VBR (superfloppy / logical volume)
    if let Some(layout) = parse_vbr_bytes(s0, 0) {
        return Ok(layout);
    }

    let mut candidates: Vec<(bool /* is_efi */, u64 /* total_bytes */, FatVolumeLayout)> = Vec::new();
    let mut diag_notes: Vec<String> = Vec::new();

    // 2. Check GPT Header at LBA 1 (byte offset 512 inside our 4 KiB read; also check 4K-sector GPT at offset 4096 if needed)
    let gpt_hdr_slice = &head.as_slice()[512..1024];
    if &gpt_hdr_slice[0..8] == b"EFI PART" {
        let part_entry_lba = u64::from_le_bytes(gpt_hdr_slice[72..80].try_into().unwrap());
        let num_entries = u32::from_le_bytes(gpt_hdr_slice[80..84].try_into().unwrap()).min(128) as usize;
        let entry_size = u32::from_le_bytes(gpt_hdr_slice[84..88].try_into().unwrap()) as usize;
        diag_notes.push(format!("GPT(表项={}, 起始LBA={})", num_entries, part_entry_lba));

        if entry_size >= 128 && entry_size <= 512 && num_entries > 0 {
            let table_byte_off = part_entry_lba.saturating_mul(SECTOR_SIZE);
            let aligned_off = align_down(table_byte_off, 4096);
            let lead_delta = (table_byte_off - aligned_off) as usize;
            let need_bytes = align_up((lead_delta + num_entries * entry_size) as u64, 4096) as usize;
            let mut tbl_buf = AlignedBuffer::new(need_bytes.max(4096));
            if dev.read_at(aligned_off, &mut tbl_buf).is_ok() {
                // EFI System Partition GUID: C12A7328-F81F-11D2-BA4B-00A0C93EC93B (mixed-endian)
                const EFI_SYS_GUID: [u8; 16] = [
                    0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9,
                    0x3E, 0xC9, 0x3B,
                ];
                let slice = tbl_buf.as_slice();
                for i in 0..num_entries {
                    let e_off = lead_delta + i * entry_size;
                    if e_off + 128 > slice.len() {
                        break;
                    }
                    let entry = &slice[e_off..e_off + 128];
                    if entry[0..16].iter().all(|&b| b == 0) {
                        continue;
                    }
                    let is_efi = entry[0..16] == EFI_SYS_GUID;
                    let first_lba = u64::from_le_bytes(entry[32..40].try_into().unwrap());
                    let last_lba = u64::from_le_bytes(entry[40..48].try_into().unwrap());
                    if first_lba == 0 || last_lba <= first_lba {
                        continue;
                    }
                    let part_off = first_lba.saturating_mul(SECTOR_SIZE);
                    let part_len = (last_lba - first_lba + 1).saturating_mul(SECTOR_SIZE);
                    if let Some(layout) = read_and_parse_vbr_at(dev, part_off) {
                        candidates.push((is_efi, part_len, layout));
                    }
                }
            }
        }
    }

    // 3. Check MBR partition entries (4 x 16B at 0x1BE..0x1FE), including Extended MBR (0x05 / 0x0F)
    if s0[510] == 0x55 && s0[511] == 0xAA {
        for i in 0..4 {
            let off = 0x1BE + i * 16;
            let ptype = s0[off + 4];
            let lba_start =
                u32::from_le_bytes([s0[off + 8], s0[off + 9], s0[off + 10], s0[off + 11]]) as u64;
            let lba_len =
                u32::from_le_bytes([s0[off + 12], s0[off + 13], s0[off + 14], s0[off + 15]]) as u64;
            if ptype == 0 || lba_start == 0 || lba_len == 0 {
                continue;
            }
            diag_notes.push(format!("MBR#{}(type=0x{:02X}, LBA={})", i + 1, ptype, lba_start));
            if ptype == 0xEE {
                // Protective MBR already handled by GPT parser above
                continue;
            }
            if ptype == 0x05 || ptype == 0x0F {
                // Extended Boot Record (EBR) logical partition chain (follow up to 8 logical volumes)
                let ext_base_lba = lba_start;
                let mut cur_ebr_lba = ext_base_lba;
                for _ in 0..8 {
                    let ebr_off = cur_ebr_lba.saturating_mul(SECTOR_SIZE);
                    let Some(ebr) = read_sector_512(dev, ebr_off) else {
                        break;
                    };
                    if ebr[510] != 0x55 || ebr[511] != 0xAA {
                        break;
                    }
                    let log_rel = u32::from_le_bytes([ebr[0x1C6], ebr[0x1C7], ebr[0x1C8], ebr[0x1C9]]) as u64;
                    let log_len = u32::from_le_bytes([ebr[0x1CA], ebr[0x1CB], ebr[0x1CC], ebr[0x1CD]]) as u64;
                    if log_rel > 0 && log_len > 0 {
                        let part_off = (cur_ebr_lba + log_rel).saturating_mul(SECTOR_SIZE);
                        if let Some(layout) = read_and_parse_vbr_at(dev, part_off) {
                            candidates.push((false, log_len.saturating_mul(SECTOR_SIZE), layout));
                        }
                    }
                    let next_rel = u32::from_le_bytes([ebr[0x1D6], ebr[0x1D7], ebr[0x1D8], ebr[0x1D9]]) as u64;
                    if next_rel == 0 {
                        break;
                    }
                    cur_ebr_lba = ext_base_lba + next_rel;
                }
                continue;
            }
            let part_off = lba_start.saturating_mul(SECTOR_SIZE);
            if let Some(layout) = read_and_parse_vbr_at(dev, part_off) {
                candidates.push((false, lba_len.saturating_mul(SECTOR_SIZE), layout));
            }
        }
    }

    if !candidates.is_empty() {
        // Prefer non-EFI user data partitions first, then largest partition size!
        candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(&a.1)));
        return Ok(candidates.into_iter().next().unwrap().2);
    }

    let detail = if diag_notes.is_empty() {
        "扇区 0 无有效 MBR/GPT/VBR 签名".to_string()
    } else {
        format!("已检查分区表: {}", diag_notes.join(", "))
    };
    Err(format!(
        "未在目标设备上识别到标准 FAT32 或 exFAT 分区（{}；NTFS/APFS 请改用「坏区隔离重分区」或系统 chkdsk /R）。",
        detail
    ))
}

fn read_sector_512(dev: &mut DirectFile, byte_offset: u64) -> Option<[u8; 512]> {
    let aligned_off = align_down(byte_offset, 4096);
    let delta = (byte_offset - aligned_off) as usize;
    let mut buf = AlignedBuffer::new(4096);
    if dev.read_at(aligned_off, &mut buf).is_ok() && delta + 512 <= buf.len() {
        let mut out = [0u8; 512];
        out.copy_from_slice(&buf.as_slice()[delta..delta + 512]);
        Some(out)
    } else {
        None
    }
}

fn read_and_parse_vbr_at(dev: &mut DirectFile, partition_offset: u64) -> Option<FatVolumeLayout> {
    let vbr = read_sector_512(dev, partition_offset)?;
    parse_vbr_bytes(&vbr, partition_offset)
}

pub fn parse_vbr_bytes(vbr: &[u8], partition_offset: u64) -> Option<FatVolumeLayout> {
    if vbr.len() < 512 || vbr[510] != 0x55 || vbr[511] != 0xAA {
        return None;
    }

    // 1. exFAT VBR: OEM Name "EXFAT   " at 0x03..0x0B
    if &vbr[3..11] == b"EXFAT   " {
        let bps_shift = vbr[0x6C];
        let spc_shift = vbr[0x6D];
        if !(9..=12).contains(&bps_shift) || spc_shift > 25 {
            return None;
        }
        let bytes_per_sector = 1u64 << bps_shift;
        let sectors_per_cluster = 1u64 << spc_shift;
        let cluster_size = bytes_per_sector.checked_mul(sectors_per_cluster)?;
        let fat_offset_sec = u32::from_le_bytes([vbr[0x50], vbr[0x51], vbr[0x52], vbr[0x53]]) as u64;
        let fat_len_sec = u32::from_le_bytes([vbr[0x54], vbr[0x55], vbr[0x56], vbr[0x57]]) as u64;
        let heap_offset_sec = u32::from_le_bytes([vbr[0x58], vbr[0x59], vbr[0x5A], vbr[0x5B]]) as u64;
        let cluster_count = u32::from_le_bytes([vbr[0x5C], vbr[0x5D], vbr[0x5E], vbr[0x5F]]) as u64;
        let num_fats = (vbr[0x6E] as u64).clamp(1, 2);
        if fat_len_sec == 0 || cluster_count == 0 {
            return None;
        }
        return Some(FatVolumeLayout {
            kind: FatKind::ExFat,
            partition_offset,
            bytes_per_sector,
            sectors_per_cluster,
            cluster_size,
            fat_start_offset: partition_offset + fat_offset_sec * bytes_per_sector,
            fat_length_bytes: fat_len_sec * bytes_per_sector,
            num_fats,
            data_start_offset: partition_offset + heap_offset_sec * bytes_per_sector,
            max_cluster: 2 + cluster_count,
        });
    }

    // Reject NTFS VBR explicitly before BPB check
    if &vbr[3..11] == b"NTFS    " {
        return None;
    }

    // 2. FAT32 VBR: accept either explicit "FAT32" label at 0x52..0x57 OR official Microsoft BPB
    //    FAT32 structure (root_entries == 0, fat_size_16 == 0, fat_size_32 > 0, clusters >= 65525)
    //    so third-party formatters (guiformat / DiskGenius / Rufus / mkfs.fat) always match!
    let has_fat32_label = &vbr[0x52..0x57] == b"FAT32";
    let bytes_per_sector = u16::from_le_bytes([vbr[0x0B], vbr[0x0C]]) as u64;
    let sectors_per_cluster = vbr[0x0D] as u64;
    let reserved_sectors = u16::from_le_bytes([vbr[0x0E], vbr[0x0F]]) as u64;
    let num_fats = vbr[0x10] as u64;
    let root_entries = u16::from_le_bytes([vbr[0x11], vbr[0x12]]) as u64;
    let fat_size_16 = u16::from_le_bytes([vbr[0x16], vbr[0x17]]) as u64;
    let fat_size_32 = u32::from_le_bytes([vbr[0x24], vbr[0x25], vbr[0x26], vbr[0x27]]) as u64;
    let tot_sec_16 = u16::from_le_bytes([vbr[0x13], vbr[0x14]]) as u64;
    let tot_sec_32 = u32::from_le_bytes([vbr[0x20], vbr[0x21], vbr[0x22], vbr[0x23]]) as u64;
    let total_sectors = if tot_sec_16 != 0 { tot_sec_16 } else { tot_sec_32 };

    let valid_bpb = (512..=4096).contains(&bytes_per_sector)
        && bytes_per_sector.is_power_of_two()
        && (1..=128).contains(&sectors_per_cluster)
        && sectors_per_cluster.is_power_of_two()
        && reserved_sectors > 0
        && (1..=4).contains(&num_fats)
        && fat_size_32 > 0;

    if valid_bpb {
        let data_start_sec = reserved_sectors + num_fats * fat_size_32;
        if total_sectors > data_start_sec {
            let data_clusters = (total_sectors - data_start_sec) / sectors_per_cluster;
            let matches_bpb_fat32 = root_entries == 0 && fat_size_16 == 0 && data_clusters >= 65525;
            if has_fat32_label || matches_bpb_fat32 {
                return Some(FatVolumeLayout {
                    kind: FatKind::Fat32,
                    partition_offset,
                    bytes_per_sector,
                    sectors_per_cluster,
                    cluster_size: bytes_per_sector * sectors_per_cluster,
                    fat_start_offset: partition_offset + reserved_sectors * bytes_per_sector,
                    fat_length_bytes: fat_size_32 * bytes_per_sector,
                    num_fats,
                    data_start_offset: partition_offset + data_start_sec * bytes_per_sector,
                    max_cluster: 2 + data_clusters,
                });
            }
        }
    }

    None
}

/// Marks every cluster overlapping `bad_ranges` as a Bad Cluster in all FAT copies
/// (`0x0FFFFFF7` for FAT32 preserving top 4 bits, `0xFFFFFFF7` for exFAT).
/// Returns `(newly_masked_count, already_bad_count, skipped_allocated_count)`.
pub fn mark_bad_clusters_in_fat(
    dev: &mut DirectFile,
    layout: &FatVolumeLayout,
    bad_ranges: &[ByteRange],
    force_mark_allocated: bool,
) -> Result<(usize, usize, usize), String> {
    let mut target_clusters: Vec<u64> = Vec::new();
    for r in bad_ranges {
        if r.end <= layout.data_start_offset {
            continue;
        }
        let s = r.start.max(layout.data_start_offset);
        let first_c = 2 + (s - layout.data_start_offset) / layout.cluster_size;
        let last_c = 2 + (r.end - 1 - layout.data_start_offset) / layout.cluster_size;
        let capped_last = last_c.min(layout.max_cluster.saturating_sub(1));
        for c in first_c..=capped_last {
            if c >= 2 && c < layout.max_cluster {
                target_clusters.push(c);
            }
        }
    }
    target_clusters.sort_unstable();
    target_clusters.dedup();
    if target_clusters.is_empty() {
        return Ok((0, 0, 0));
    }

    let mut newly_masked = 0usize;
    let mut already_bad = 0usize;
    let mut skipped_allocated = 0usize;
    let mut page_buf = AlignedBuffer::new(4096);

    for fat_idx in 0..layout.num_fats {
        let fat_base = layout.fat_start_offset + fat_idx * layout.fat_length_bytes;
        // Group cluster updates by 4 KiB page so we perform minimal aligned RMW disk I/O
        let mut idx = 0usize;
        while idx < target_clusters.len() {
            let entry_off = fat_base + target_clusters[idx] * 4;
            let page_off = align_down(entry_off, 4096);
            dev.read_at(page_off, &mut page_buf)
                .map_err(|e| format!("读取 FAT#{} 表页 0x{:X} 失败: {}", fat_idx, page_off, e))?;

            let mut dirty = false;
            while idx < target_clusters.len() {
                let c = target_clusters[idx];
                let e_off = fat_base + c * 4;
                if align_down(e_off, 4096) != page_off {
                    break;
                }
                let rel = (e_off - page_off) as usize;
                let slice = page_buf.as_mut_slice();
                let cur = u32::from_le_bytes([slice[rel], slice[rel + 1], slice[rel + 2], slice[rel + 3]]);

                match layout.kind {
                    FatKind::Fat32 => {
                        let low28 = cur & 0x0FFF_FFFF;
                        let high4 = cur & 0xF000_0000;
                        if low28 == 0x0FFF_FFF7 {
                            if fat_idx == 0 {
                                already_bad += 1;
                            }
                        } else if low28 == 0 || force_mark_allocated {
                            let bad_val = high4 | 0x0FFF_FFF7;
                            slice[rel..rel + 4].copy_from_slice(&bad_val.to_le_bytes());
                            dirty = true;
                            if fat_idx == 0 {
                                newly_masked += 1;
                            }
                        } else if fat_idx == 0 {
                            skipped_allocated += 1;
                        }
                    }
                    FatKind::ExFat => {
                        if cur == 0xFFFF_FFF7 {
                            if fat_idx == 0 {
                                already_bad += 1;
                            }
                        } else if cur == 0 || force_mark_allocated {
                            slice[rel..rel + 4].copy_from_slice(&0xFFFF_FFF7u32.to_le_bytes());
                            dirty = true;
                            if fat_idx == 0 {
                                newly_masked += 1;
                            }
                        } else if fat_idx == 0 {
                            skipped_allocated += 1;
                        }
                    }
                }
                idx += 1;
            }

            if dirty {
                dev.write_at(page_off, &page_buf)
                    .map_err(|e| format!("写入 FAT#{} 表页 0x{:X} 失败: {}", fat_idx, page_off, e))?;
            }
        }
    }

    dev.flush_to_media()
        .map_err(|e| format!("刷新 FAT 坏簇表落盘失败: {}", e))?;

    Ok((newly_masked, already_bad, skipped_allocated))
}

/// Builds a clean 512-byte MBR containing up to 4 primary partitions covering `healthy_ranges`.
/// `fs_type_byte`: `0x07` for exFAT, `0x0C` for FAT32 LBA.
pub fn build_healthy_mbr(healthy_ranges: &[ByteRange], fs_type_byte: u8) -> Result<[u8; 512], String> {
    if healthy_ranges.is_empty() || healthy_ranges.len() > 4 {
        return Err(format!(
            "MBR 主分区数量无效（当前 {} 个，须为 1..=4 个）。",
            healthy_ranges.len()
        ));
    }
    let mut mbr = [0u8; 512];
    // Disk signature (non-zero deterministic tag "MDTR")
    mbr[0x1B8..0x1BC].copy_from_slice(b"MDTR");

    for (i, r) in healthy_ranges.iter().enumerate() {
        let start_lba = r.start / SECTOR_SIZE;
        let len_lba = r.len() / SECTOR_SIZE;
        if start_lba < 2048 || len_lba < 2048 {
            return Err(format!("分区 #{} 范围过小或未对齐（起始 LBA {}，长度 {}）。", i + 1, start_lba, len_lba));
        }
        if start_lba > MBR_MAX_SECTORS || len_lba > MBR_MAX_SECTORS {
            return Err("分区超出 MBR 2TiB 寻址上限。".to_string());
        }
        let off = 0x1BE + i * 16;
        mbr[off] = 0x00; // non-bootable data partition
        // LBA-mode CHS sentinel (0xFE, 0xFF, 0xFF)
        mbr[off + 1] = 0xFE;
        mbr[off + 2] = 0xFF;
        mbr[off + 3] = 0xFF;
        mbr[off + 4] = fs_type_byte;
        mbr[off + 5] = 0xFE;
        mbr[off + 6] = 0xFF;
        mbr[off + 7] = 0xFF;
        mbr[off + 8..off + 12].copy_from_slice(&(start_lba as u32).to_le_bytes());
        mbr[off + 12..off + 16].copy_from_slice(&(len_lba as u32).to_le_bytes());
    }

    mbr[510] = 0x55;
    mbr[511] = 0xAA;
    Ok(mbr)
}

/// Executes targeted overwrite + read-back verification across `ranges` to trigger
/// controller FTL spare-block remapping or NAND charge refresh.
/// If `min_good_mb_s > 0.0`, blocks that verify OK but still read slower than `min_good_mb_s`
/// are kept in `persistent_bad_ranges` so Step 2 can permanently mask genuinely worn slow blocks.
pub fn execute_soft_remap<F: Fn(f32, &str)>(
    dev: &mut DirectFile,
    ranges: &[ByteRange],
    disk_bytes: u64,
    min_good_mb_s: f64,
    is_cancelled: &dyn Fn() -> bool,
    on_progress: &F,
) -> (usize, Vec<ByteRange>) {
    let run_id = generate_run_id();
    let mut zero_buf = AlignedBuffer::new(REMAP_IO_SIZE);
    zero_buf.as_mut_slice().fill(0x00);
    let mut pat_buf = AlignedBuffer::new(REMAP_IO_SIZE);
    let mut read_buf = AlignedBuffer::new(REMAP_IO_SIZE);

    // Count total 64KiB chunks
    let mut chunks: Vec<u64> = Vec::new();
    for r in ranges {
        let mut pos = align_down(r.start, REMAP_IO_SIZE as u64);
        let end = align_up(r.end, REMAP_IO_SIZE as u64).min(align_down(disk_bytes, REMAP_IO_SIZE as u64));
        // Never touch first 1 MiB (MBR / partition headers) during remap!
        if pos < PART_ALIGN_BYTES {
            pos = PART_ALIGN_BYTES;
        }
        while pos + REMAP_IO_SIZE as u64 <= end {
            chunks.push(pos);
            pos += REMAP_IO_SIZE as u64;
        }
    }
    chunks.sort_unstable();
    chunks.dedup();

    let total = chunks.len().max(1);
    let mut remapped = 0usize;
    let mut persistent: Vec<ByteRange> = Vec::new();

    for (idx, &off) in chunks.iter().enumerate() {
        if is_cancelled() {
            break;
        }
        // Pass 1: zero-fill (encourages FTL erase/reallocate & refreshes NAND cell charge)
        let _ = dev.write_at(off, &zero_buf);
        // Pass 2: deterministic pattern write + flush + timed read-back verify
        fill_buffer(&mut pat_buf, run_id, off);
        let w_ok = dev.write_at(off, &pat_buf).is_ok();
        if w_ok {
            let _ = dev.flush_to_media();
        }
        let t0 = Instant::now();
        let r_ok = w_ok && dev.read_at(off, &mut read_buf).is_ok();
        let dt = t0.elapsed().as_secs_f64().max(1e-6);
        let read_mb_s = (REMAP_IO_SIZE as f64 / (1024.0 * 1024.0)) / dt;
        let v_ok = r_ok && verify_buffer(&read_buf, run_id, off) == VerifyStatus::Ok;
        let speed_ok = min_good_mb_s <= 0.0 || read_mb_s >= min_good_mb_s;

        // Pass 3: leave clean zeros after successful remap
        if v_ok && speed_ok {
            let _ = dev.write_at(off, &zero_buf);
            remapped += 1;
        } else {
            if v_ok {
                let _ = dev.write_at(off, &zero_buf);
            }
            persistent.push(ByteRange {
                start: off,
                end: off + REMAP_IO_SIZE as u64,
            });
        }

        if idx % 4 == 0 || idx + 1 == chunks.len() {
            on_progress(
                (idx + 1) as f32 / total as f32,
                &format!(
                    "定向覆写刷新/重映射：{}/{} 块（已恢复 {}，持续坏/慢块 {}）",
                    idx + 1,
                    chunks.len(),
                    remapped,
                    persistent.len()
                ),
            );
        }
    }
    let _ = dev.flush_to_media();
    (remapped, merge_ranges(persistent, 0))
}

// =============================================================================
// 3. Elevated Subprocess Launcher & Worker (`--repair-worker`)
// =============================================================================

/// Hard safety validation: NEVER allow repair writes on a system boot disk!
pub fn validate_repair_target(disk: &DiskInfo) -> Result<String, String> {
    if disk.is_system {
        return Err("安全保护：绝对禁止对系统启动盘执行坏块覆写、坏簇修改或重分区操作！".to_string());
    }
    if disk.is_read_only {
        return Err("目标磁盘处于只读/硬件写保护状态，无法写入修复（请参考下方主控量产工具建议）。".to_string());
    }
    let Some(ref raw) = disk.raw_disk_path else {
        return Err("该目标没有底层物理磁盘节点，无法执行底层维修（请选中真实的物理 U 盘/移动硬盘）。".to_string());
    };
    let lower = raw.to_ascii_lowercase();
    if lower == "/dev/rdisk0" || lower == "/dev/disk0" {
        return Err("安全保护：拒绝操作主系统物理盘 disk0！".to_string());
    }
    let mp = disk.mount_point.to_string_lossy().to_ascii_uppercase();
    if mp == "/" || mp.starts_with("C:\\") || mp == "C:" {
        return Err("安全保护：拒绝操作 C: 或根目录 /！".to_string());
    }
    Ok(raw.clone())
}

/// Spawns a background thread that launches the elevated `--repair-worker` subprocess and
/// streams live progress/logs into the returned `Arc<Mutex<RepairRunState>>`.
pub fn spawn_repair_job(
    disk: DiskInfo,
    operation: RepairOperation,
    on_update: Option<Arc<dyn Fn() + Send + Sync>>,
) -> (Arc<Mutex<RepairRunState>>, Arc<AtomicBool>) {
    let state = Arc::new(Mutex::new(RepairRunState {
        running: true,
        progress: 0.0,
        phase_label: "正在校验设备安全并请求管理员权限...".to_string(),
        ..Default::default()
    }));
    let cancel = Arc::new(AtomicBool::new(false));

    let st_clone = Arc::clone(&state);
    let cancel_clone = Arc::clone(&cancel);

    std::thread::spawn(move || {
        let notify = || {
            if let Some(ref cb) = on_update {
                cb();
            }
        };
        let push_log = |msg: String| {
            if let Ok(mut s) = st_clone.lock() {
                s.logs.push(msg);
            }
            notify();
        };
        let finish_err = |err: String| {
            if let Ok(mut s) = st_clone.lock() {
                s.running = false;
                s.success = Some(false);
                s.phase_label = "维修未完成".to_string();
                s.summary = Some(err.clone());
                s.logs.push(format!("❌ {}", err));
            }
            notify();
        };

        let raw_path = match validate_repair_target(&disk) {
            Ok(p) => p,
            Err(e) => {
                finish_err(e);
                return;
            }
        };

        let run_id = generate_run_id();
        let spec_file = std::env::temp_dir().join(format!("mdt_rep_spec_{:08x}.json", run_id & 0xFFFF_FFFF));
        let status_file = std::env::temp_dir().join(format!("mdt_rep_stat_{:08x}.jsonl", run_id & 0xFFFF_FFFF));
        let cancel_file = std::env::temp_dir().join(format!("mdt_rep_canc_{:08x}.cancel", run_id & 0xFFFF_FFFF));
        let _ = std::fs::remove_file(&spec_file);
        let _ = std::fs::remove_file(&status_file);
        let _ = std::fs::remove_file(&cancel_file);

        let spec = RepairJobSpec {
            raw_disk_path: raw_path.clone(),
            mount_point: disk.mount_point.to_string_lossy().into_owned(),
            disk_bytes: disk.physical_bytes.max(disk.total_bytes),
            operation,
        };
        let spec_json = match serde_json::to_string_pretty(&spec) {
            Ok(j) => j,
            Err(e) => {
                finish_err(format!("序列化维修任务失败: {}", e));
                return;
            }
        };
        if let Err(e) = std::fs::write(&spec_file, spec_json) {
            finish_err(format!("写入临时维修配置失败: {}", e));
            return;
        }
        if let Err(e) = File::create(&status_file) {
            finish_err(format!("创建维修通信文件失败: {}", e));
            return;
        }
        let exe_path = match std::env::current_exe() {
            Ok(p) => p,
            Err(e) => {
                finish_err(format!("定位当前可执行文件失败: {}", e));
                return;
            }
        };

        push_log(format!(
            "准备对设备 {} ({}) 执行底层维修，正在请求系统管理员授权...",
            disk.name, raw_path
        ));

        let mut child = match spawn_elevated_repair_worker(
            &exe_path,
            &spec_file,
            &status_file,
            &cancel_file,
        ) {
            Ok(c) => c,
            Err(e) => {
                let _ = std::fs::remove_file(&spec_file);
                let _ = std::fs::remove_file(&status_file);
                finish_err(e);
                return;
            }
        };

        let mut lines_read = 0usize;
        let mut received_done = false;
        loop {
            if cancel_clone.load(Ordering::Relaxed) && !cancel_file.exists() {
                let _ = File::create(&cancel_file);
                push_log("已发送安全取消信号，等待底层操作安全收尾...".to_string());
            }

            if let Ok(f) = File::open(&status_file) {
                let reader = BufReader::new(f);
                for (idx, line) in reader.lines().enumerate() {
                    if idx < lines_read {
                        continue;
                    }
                    if let Ok(text) = line {
                        lines_read = idx + 1;
                        if let Ok(ev) = serde_json::from_str::<RepairEvent>(&text) {
                            match ev {
                                RepairEvent::Phase { label } => {
                                    if let Ok(mut s) = st_clone.lock() {
                                        s.phase_label = label;
                                    }
                                }
                                RepairEvent::Progress { progress } => {
                                    if let Ok(mut s) = st_clone.lock() {
                                        s.progress = progress.clamp(0.0, 1.0);
                                    }
                                }
                                RepairEvent::Log { msg } => {
                                    if let Ok(mut s) = st_clone.lock() {
                                        s.logs.push(msg);
                                    }
                                }
                                RepairEvent::Done {
                                    success,
                                    summary,
                                    remapped_count,
                                    persistent_bad_ranges,
                                    masked_clusters,
                                } => {
                                    received_done = true;
                                    if let Ok(mut s) = st_clone.lock() {
                                        s.running = false;
                                        s.progress = if success { 1.0 } else { s.progress };
                                        s.success = Some(success);
                                        s.phase_label = if success {
                                            "维修操作已完成".to_string()
                                        } else {
                                            "维修未能完成".to_string()
                                        };
                                        s.summary = Some(summary.clone());
                                        s.remapped_count = remapped_count;
                                        s.persistent_bad_ranges = persistent_bad_ranges;
                                        s.masked_clusters = masked_clusters;
                                        s.logs.push(format!(
                                            "{} {}",
                                            if success { "✅" } else { "❌" },
                                            summary
                                        ));
                                    }
                                }
                            }
                            notify();
                        }
                    }
                }
            }

            match child.try_wait() {
                Ok(Some(_)) => {
                    // Drain any final lines written right before process exit
                    std::thread::sleep(Duration::from_millis(80));
                    if let Ok(f) = File::open(&status_file) {
                        for (idx, line) in BufReader::new(f).lines().enumerate() {
                            if idx < lines_read {
                                continue;
                            }
                            if let Ok(text) = line {
                                if let Ok(RepairEvent::Done {
                                    success,
                                    summary,
                                    remapped_count,
                                    persistent_bad_ranges,
                                    masked_clusters,
                                }) = serde_json::from_str::<RepairEvent>(&text)
                                {
                                    received_done = true;
                                    if let Ok(mut s) = st_clone.lock() {
                                        s.running = false;
                                        s.progress = if success { 1.0 } else { s.progress };
                                        s.success = Some(success);
                                        s.summary = Some(summary);
                                        s.remapped_count = remapped_count;
                                        s.persistent_bad_ranges = persistent_bad_ranges;
                                        s.masked_clusters = masked_clusters;
                                    }
                                    notify();
                                }
                            }
                        }
                    }
                    break;
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(120)),
                Err(_) => break,
            }
        }

        let _ = std::fs::remove_file(&spec_file);
        let _ = std::fs::remove_file(&status_file);
        let _ = std::fs::remove_file(&cancel_file);

        if !received_done {
            finish_err("管理员授权被取消，或底层维修子进程意外中止。".to_string());
        }
    });

    (state, cancel)
}

#[cfg(target_os = "macos")]
fn spawn_elevated_repair_worker(
    exe_path: &Path,
    spec_file: &Path,
    status_file: &Path,
    cancel_file: &Path,
) -> Result<std::process::Child, String> {
    let sh_cmd = format!(
        "'{}' --repair-worker '{}' '{}' '{}'",
        shell_escape(&exe_path.display().to_string()),
        shell_escape(&spec_file.display().to_string()),
        shell_escape(&status_file.display().to_string()),
        shell_escape(&cancel_file.display().to_string()),
    );
    let applescript = format!(
        "do shell script \"{}\" with administrator privileges with prompt \"MyDiskTest Next 需要管理员权限以执行坏块屏蔽 / 安全缩容维修操作。\"",
        applescript_escape(&sh_cmd)
    );
    Command::new("osascript")
        .arg("-e")
        .arg(applescript)
        .spawn()
        .map_err(|e| format!("无法启动 macOS 管理员授权弹窗: {}", e))
}

#[cfg(target_os = "windows")]
fn spawn_elevated_repair_worker(
    exe_path: &Path,
    spec_file: &Path,
    status_file: &Path,
    cancel_file: &Path,
) -> Result<std::process::Child, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    // If we can already open the raw disk (process is already elevated), spawn directly with no extra UAC prompt!
    let ps_args = format!(
        "Start-Process -FilePath '{}' -ArgumentList '--repair-worker','{}','{}','{}' -Verb RunAs -WindowStyle Hidden -Wait",
        exe_path.display().to_string().replace('\'', "''"),
        spec_file.display().to_string().replace('\'', "''"),
        status_file.display().to_string().replace('\'', "''"),
        cancel_file.display().to_string().replace('\'', "''"),
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps_args])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法拉起 Windows UAC 管理员授权进程: {}", e))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn spawn_elevated_repair_worker(
    exe_path: &Path,
    spec_file: &Path,
    status_file: &Path,
    cancel_file: &Path,
) -> Result<std::process::Child, String> {
    Command::new(exe_path)
        .args([
            "--repair-worker",
            &spec_file.display().to_string(),
            &status_file.display().to_string(),
            &cancel_file.display().to_string(),
        ])
        .spawn()
        .map_err(|e| format!("启动维修进程失败: {}", e))
}

#[cfg(target_os = "macos")]
fn shell_escape(s: &str) -> String {
    s.replace('\'', "'\\''")
}

#[cfg(target_os = "macos")]
fn applescript_escape(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

/// CLI entrypoint for `--repair-worker <spec_json> <status_jsonl> <cancel_file>`.
pub fn run_cli_worker(args: &[String]) -> i32 {
    if args.len() < 3 {
        return 2;
    }
    let spec_path = PathBuf::from(&args[0]);
    let status_path = PathBuf::from(&args[1]);
    let cancel_path = PathBuf::from(&args[2]);

    let emit = |ev: &RepairEvent| {
        if let Ok(line) = serde_json::to_string(ev) {
            if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&status_path) {
                let _ = writeln!(f, "{}", line);
                let _ = f.flush();
            }
        }
    };

    let spec_text = match std::fs::read_to_string(&spec_path) {
        Ok(s) => s,
        Err(e) => {
            emit(&RepairEvent::Done {
                success: false,
                summary: format!("读取维修配置文件失败: {}", e),
                remapped_count: 0,
                persistent_bad_ranges: Vec::new(),
                masked_clusters: 0,
            });
            return 1;
        }
    };
    let spec: RepairJobSpec = match serde_json::from_str(&spec_text) {
        Ok(s) => s,
        Err(e) => {
            emit(&RepairEvent::Done {
                success: false,
                summary: format!("解析维修任务参数失败: {}", e),
                remapped_count: 0,
                persistent_bad_ranges: Vec::new(),
                masked_clusters: 0,
            });
            return 1;
        }
    };

    // Final worker-side system disk hard guard
    let lower_raw = spec.raw_disk_path.to_ascii_lowercase();
    let upper_mp = spec.mount_point.to_ascii_uppercase();
    if lower_raw == "/dev/rdisk0"
        || lower_raw == "/dev/disk0"
        || upper_mp == "/"
        || upper_mp.starts_with("C:\\")
        || upper_mp == "C:"
    {
        emit(&RepairEvent::Done {
            success: false,
            summary: "安全拦截：禁止对系统启动盘执行底层维修！".to_string(),
            remapped_count: 0,
            persistent_bad_ranges: Vec::new(),
            masked_clusters: 0,
        });
        return 1;
    }

    // Lock / unmount target disk before raw sector writes
    #[cfg(target_os = "macos")]
    let bsd_whole = spec.raw_disk_path.trim_start_matches("/dev/r").trim_start_matches("/dev/").to_string();
    #[cfg(target_os = "macos")]
    {
        emit(&RepairEvent::Phase {
            label: format!("正在安全卸载 {} 以便执行底层扇区维修...", bsd_whole),
        });
        let _ = Command::new("diskutil")
            .args(["unmountDisk", "force", &bsd_whole])
            .output();
    }

    #[cfg(target_os = "windows")]
    let _win_lock = {
        let require_exclusive = !matches!(spec.operation, RepairOperation::RepartitionHealthy { .. });
        emit(&RepairEvent::Phase {
            label: format!(
                "正在锁定并卸载 {} 上的所有挂载卷以便执行底层扇区维修...",
                spec.raw_disk_path
            ),
        });
        match crate::disk::direct_io::WinDiskVolumeGuard::lock_and_dismount_physical_disk(
            &spec.raw_disk_path,
            Some(&spec.mount_point),
            require_exclusive,
        ) {
            Ok(guard) => {
                emit(&RepairEvent::Log {
                    msg: guard.summary(),
                });
                guard
            }
            Err(err_msg) => {
                emit(&RepairEvent::Log {
                    msg: format!("🛑 {}", err_msg),
                });
                emit(&RepairEvent::Done {
                    success: false,
                    summary: err_msg,
                    remapped_count: 0,
                    persistent_bad_ranges: Vec::new(),
                    masked_clusters: 0,
                });
                return 0;
            }
        }
    };

    let mut dev = match DirectFile::open_rw(Path::new(&spec.raw_disk_path)) {
        Ok(d) => d,
        Err(e) => {
            #[cfg(target_os = "macos")]
            let _ = Command::new("diskutil").args(["mountDisk", &bsd_whole]).output();
            emit(&RepairEvent::Done {
                success: false,
                summary: format!("无法以独占读写打开底层设备 {}: {}", spec.raw_disk_path, e),
                remapped_count: 0,
                persistent_bad_ranges: Vec::new(),
                masked_clusters: 0,
            });
            return 1;
        }
    };

    let start = Instant::now();
    let result = match spec.operation {
        RepairOperation::SoftRemap {
            ranges,
            min_good_mb_s,
        } => {
            emit(&RepairEvent::Phase {
                label: "正在执行定向覆写刷新与回读测速校验（唤醒主控 FTL 重映射 / 恢复慢块）...".to_string(),
            });
            emit(&RepairEvent::Log {
                msg: format!(
                    "目标区间共 {} 段，逐 64 KiB 块定向覆写校验{}。",
                    ranges.len(),
                    if min_good_mb_s > 0.0 {
                        format!("（回读提速达标线 ≥ {:.1} MB/s）", min_good_mb_s)
                    } else {
                        String::new()
                    }
                ),
            });
            let (remapped, persistent) = execute_soft_remap(
                &mut dev,
                &ranges,
                spec.disk_bytes,
                min_good_mb_s,
                &|| cancel_path.exists(),
                &|p, msg| {
                    emit(&RepairEvent::Progress { progress: p });
                    emit(&RepairEvent::Phase {
                        label: msg.to_string(),
                    });
                },
            );
            drop(dev);
            #[cfg(target_os = "macos")]
            let _ = Command::new("diskutil").args(["mountDisk", &bsd_whole]).output();

            let summary = if persistent.is_empty() {
                format!(
                    "软修复/刷新完成（耗时 {:.1}s）：共 {} 个 64KiB 故障/慢速块覆写回读全部达标，主控已完成内部重映射或电荷刷新！建议重新扫描复核。",
                    start.elapsed().as_secs_f64(),
                    remapped
                )
            } else {
                format!(
                    "刷新重映射完成（耗时 {:.1}s）：成功恢复 {} 块，仍有 {} 段持续坏块或未达标慢区——请继续点击「FAT32/exFAT 坏簇屏蔽」或「坏区隔离重分区」将其永久屏蔽。",
                    start.elapsed().as_secs_f64(),
                    remapped,
                    persistent.len()
                )
            };
            RepairEvent::Done {
                success: true,
                summary,
                remapped_count: remapped,
                persistent_bad_ranges: persistent,
                masked_clusters: 0,
            }
        }
        RepairOperation::MarkFatBadClusters {
            ranges,
            force_mark_allocated,
        } => {
            emit(&RepairEvent::Phase {
                label: "正在解析 FAT32 / exFAT 文件系统结构并写入永久坏簇标记...".to_string(),
            });
            match parse_fat_volume_layout(&mut dev) {
                Ok(layout) => {
                    let fs_name = match layout.kind {
                        FatKind::Fat32 => "FAT32",
                        FatKind::ExFat => "exFAT",
                    };
                    emit(&RepairEvent::Log {
                        msg: format!(
                            "已识别 {} 分区（偏移 0x{:X}，簇大小 {}，共 {} 份 FAT 表）",
                            fs_name,
                            layout.partition_offset,
                            format_bytes(layout.cluster_size),
                            layout.num_fats
                        ),
                    });
                    emit(&RepairEvent::Progress { progress: 0.4 });
                    match mark_bad_clusters_in_fat(&mut dev, &layout, &ranges, force_mark_allocated) {
                        Ok((newly, already, skipped)) => {
                            drop(dev);
                            #[cfg(target_os = "macos")]
                            let _ = Command::new("diskutil").args(["mountDisk", &bsd_whole]).output();

                            let mut summary = format!(
                                "{} 坏簇屏蔽完成：新标记 {} 个永久坏簇（已有 {} 个坏簇",
                                fs_name, newly, already
                            );
                            if skipped > 0 {
                                summary.push_str(&format!(
                                    "，跳过 {} 个已存有文件的占用簇以保护数据",
                                    skipped
                                ));
                            }
                            summary.push_str("）。操作系统以后将永久绕开这些损坏簇！");
                            RepairEvent::Done {
                                success: true,
                                summary,
                                remapped_count: 0,
                                persistent_bad_ranges: Vec::new(),
                                masked_clusters: newly + already,
                            }
                        }
                        Err(e) => {
                            drop(dev);
                            #[cfg(target_os = "macos")]
                            let _ = Command::new("diskutil").args(["mountDisk", &bsd_whole]).output();
                            RepairEvent::Done {
                                success: false,
                                summary: format!("写入 FAT 坏簇表失败: {}", e),
                                remapped_count: 0,
                                persistent_bad_ranges: Vec::new(),
                                masked_clusters: 0,
                            }
                        }
                    }
                }
                Err(e) => {
                    drop(dev);
                    #[cfg(target_os = "macos")]
                    let _ = Command::new("diskutil").args(["mountDisk", &bsd_whole]).output();
                    RepairEvent::Done {
                        success: false,
                        summary: e,
                        remapped_count: 0,
                        persistent_bad_ranges: Vec::new(),
                        masked_clusters: 0,
                    }
                }
            }
        }
        RepairOperation::RepartitionHealthy {
            healthy_ranges,
            filesystem,
            volume_label,
        } => {
            let fs_upper = filesystem.to_ascii_uppercase();
            let fs_type_byte = if fs_upper == "FAT32" { 0x0C } else { 0x07 };
            emit(&RepairEvent::Phase {
                label: format!(
                    "正在重写安全 MBR 分区表（{} 个健康分区，屏蔽其余故障/假容量区）...",
                    healthy_ranges.len()
                ),
            });
            match build_healthy_mbr(&healthy_ranges, fs_type_byte) {
                Ok(mbr) => {
                    let mut sector0 = AlignedBuffer::new(4096);
                    sector0.as_mut_slice()[..512].copy_from_slice(&mbr);
                    let mut ok = dev.write_at(0, &sector0).is_ok();

                    // Wipe the first 64 KiB of each new healthy partition so stale VBR/FS headers are erased
                    let mut zeros = AlignedBuffer::new(64 * 1024);
                    zeros.as_mut_slice().fill(0);
                    for (i, r) in healthy_ranges.iter().enumerate() {
                        emit(&RepairEvent::Log {
                            msg: format!(
                                "建立健康分区 #{}: 偏移 {} ~ {}（容量 {}）",
                                i + 1,
                                format_bytes(r.start),
                                format_bytes(r.end),
                                format_bytes(r.len())
                            ),
                        });
                        if dev.write_at(r.start, &zeros).is_err() {
                            ok = false;
                        }
                    }
                    let _ = dev.flush_to_media();
                    drop(dev);

                    if !ok {
                        RepairEvent::Done {
                            success: false,
                            summary: "写入 MBR 分区表失败（设备可能已硬件写保护或掉盘）。".to_string(),
                            remapped_count: 0,
                            persistent_bad_ranges: Vec::new(),
                            masked_clusters: 0,
                        }
                    } else {
                        emit(&RepairEvent::Progress { progress: 0.65 });
                        emit(&RepairEvent::Phase {
                            label: "正在通知系统重新加载分区表并格式化健康分区...".to_string(),
                        });
                        #[cfg(target_os = "windows")]
                        drop(_win_lock);

                        let fmt_note = format_newly_created_partitions(
                            &spec.raw_disk_path,
                            healthy_ranges.len(),
                            &fs_upper,
                            &volume_label,
                        );
                        let total_healthy: u64 = healthy_ranges.iter().map(|r| r.len()).sum();
                        emit(&RepairEvent::Log {
                            msg: fmt_note.clone(),
                        });
                        RepairEvent::Done {
                            success: true,
                            summary: format!(
                                "安全缩容/坏区隔离重分区完成！已保留 {} 个健康分区（总可用 {}），坏区与假容量区已彻底隔离。{}",
                                healthy_ranges.len(),
                                format_bytes(total_healthy),
                                fmt_note
                            ),
                            remapped_count: 0,
                            persistent_bad_ranges: Vec::new(),
                            masked_clusters: 0,
                        }
                    }
                }
                Err(e) => {
                    drop(dev);
                    RepairEvent::Done {
                        success: false,
                        summary: e,
                        remapped_count: 0,
                        persistent_bad_ranges: Vec::new(),
                        masked_clusters: 0,
                    }
                }
            }
        }
    };

    emit(&result);
    0
}

#[cfg(target_os = "windows")]
fn format_newly_created_partitions(
    raw_disk_path: &str,
    part_count: usize,
    fs_upper: &str,
    label: &str,
) -> String {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let disk_num = raw_disk_path
        .to_ascii_lowercase()
        .rsplit("physicaldrive")
        .next()
        .and_then(|s| s.parse::<u32>().ok());
    let Some(num) = disk_num else {
        return "请重新插拔 U 盘并在资源管理器中快速格式化新建的健康分区。".to_string();
    };
    let safe_label: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(11)
        .collect();
    let lbl = if safe_label.is_empty() {
        "REPAIRED".to_string()
    } else {
        safe_label
    };
    let ps_fs = if fs_upper == "FAT32" { "FAT32" } else { "exFAT" };
    let script = format!(
        "Update-Disk -Number {num} -ErrorAction SilentlyContinue; \
         Start-Sleep -Milliseconds 800; \
         Get-Partition -DiskNumber {num} -ErrorAction SilentlyContinue | ForEach-Object {{ \
             if (-not $_.DriveLetter) {{ Add-PartitionAccessPath -InputObject $_ -AssignDriveLetter -ErrorAction SilentlyContinue }}; \
             Format-Volume -Partition $_ -FileSystem {ps_fs} -NewFileSystemLabel '{lbl}' -Confirm:$false -ErrorAction SilentlyContinue | Out-Null \
         }}",
    );
    match Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) if o.status.success() => {
            format!("已自动通知 Windows 刷新分区表并将 {} 个健康分区格式化为 {}。", part_count, ps_fs)
        }
        _ => "分区表已写入，若盘符未自动出现请重新插拔 U 盘后快速格式化即可。".to_string(),
    }
}

#[cfg(target_os = "macos")]
fn format_newly_created_partitions(
    raw_disk_path: &str,
    part_count: usize,
    fs_upper: &str,
    label: &str,
) -> String {
    let bsd_whole = raw_disk_path
        .trim_start_matches("/dev/r")
        .trim_start_matches("/dev/");
    let fs_arg = if fs_upper == "FAT32" { "MS-DOS FAT32" } else { "ExFAT" };
    let safe_label: String = label
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(11)
        .collect();
    let lbl = if safe_label.is_empty() {
        "REPAIRED".to_string()
    } else {
        safe_label
    };

    // Wait briefly for kernel to re-read the new MBR partitions, then format each slice
    std::thread::sleep(Duration::from_millis(600));
    let mut formatted = 0usize;
    for idx in 1..=part_count {
        let slice = format!("{}s{}", bsd_whole, idx);
        let name = if part_count == 1 {
            lbl.clone()
        } else {
            format!("{}_{}", &lbl[..lbl.len().min(9)], idx)
        };
        if let Ok(o) = Command::new("diskutil")
            .args(["eraseVolume", fs_arg, &name, &slice])
            .output()
        {
            if o.status.success() {
                formatted += 1;
            }
        }
    }
    let _ = Command::new("diskutil").args(["mountDisk", bsd_whole]).output();
    if formatted == part_count {
        format!("已自动将 {} 个健康分区格式化为 {} 并重新挂载。", formatted, fs_arg)
    } else {
        format!(
            "MBR 已成功写入（已格式化 {}/{} 个分区），如未自动挂载请重新插拔 U 盘。",
            formatted, part_count
        )
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
fn format_newly_created_partitions(
    _raw_disk_path: &str,
    _part_count: usize,
    _fs_upper: &str,
    _label: &str,
) -> String {
    "MBR 已成功写入，请重新插拔并格式化新建的健康分区。".to_string()
}

// =============================================================================
// 4. Unit Tests (FAT32 Bad-Cluster, exFAT Bad-Cluster, MBR Shrink & Isolation)
// =============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn healthy_segments_and_mbr_isolation_skip_middle_bad_zone() {
        let disk_64g = 64 * 1024 * MIB;
        let bad = vec![ByteRange {
            start: 18 * 1024 * MIB,
            end: 24 * 1024 * MIB,
        }];
        let segs = compute_healthy_segments(disk_64g, &bad);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].start, 1 * MIB);
        assert_eq!(segs[0].end, 18 * 1024 * MIB);
        assert_eq!(segs[1].start, 24 * 1024 * MIB);
        assert_eq!(segs[1].end, 64 * 1024 * MIB);

        let mbr = build_healthy_mbr(&segs, 0x07).expect("build MBR");
        assert_eq!(&mbr[510..512], &[0x55, 0xAA]);
        // Partition 1: start LBA 2048, type 0x07
        assert_eq!(mbr[0x1BE + 4], 0x07);
        let p1_lba = u32::from_le_bytes(mbr[0x1BE + 8..0x1BE + 12].try_into().unwrap());
        assert_eq!(p1_lba, 2048);
        // Partition 2: starts at 24 GiB
        assert_eq!(mbr[0x1CE + 4], 0x07);
        let p2_lba = u32::from_le_bytes(mbr[0x1CE + 8..0x1CE + 12].try_into().unwrap());
        assert_eq!(p2_lba as u64 * 512, 24 * 1024 * MIB);
    }

    #[test]
    fn fat32_bad_cluster_marking_updates_both_fat_copies_and_preserves_allocated() {
        let tmp = std::env::temp_dir().join("mdt_test_fat32_repair.img");
        let _ = std::fs::remove_file(&tmp);

        // Build a valid 4 MiB synthetic FAT32 image with 512B sectors, 8 sectors/cluster (4KiB cluster),
        // 32 reserved sectors, 2 FATs of 32 sectors each (data starts at sector 96 = 49152B).
        let img_size = 4 * 1024 * 1024usize;
        let mut img = vec![0u8; img_size];
        img[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        img[0x0D] = 8; // 4 KiB clusters
        img[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        img[0x10] = 2; // 2 FATs
        img[0x20..0x24].copy_from_slice(&((img_size / 512) as u32).to_le_bytes());
        img[0x24..0x28].copy_from_slice(&32u32.to_le_bytes());
        img[0x52..0x57].copy_from_slice(b"FAT32");
        img[510] = 0x55;
        img[511] = 0xAA;

        // Pre-mark cluster 5 as allocated (0x0FFFFFFF EOC) in FAT#0 and FAT#1; leave clusters 6 & 7 free
        let fat0_off = 32 * 512;
        let fat1_off = (32 + 32) * 512;
        img[fat0_off + 5 * 4..fat0_off + 6 * 4].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
        img[fat1_off + 5 * 4..fat1_off + 6 * 4].copy_from_slice(&0x0FFF_FFFFu32.to_le_bytes());
        std::fs::write(&tmp, &img).unwrap();

        let mut dev = DirectFile::open_rw(&tmp).unwrap();
        let layout = parse_fat_volume_layout(&mut dev).expect("parse FAT32");
        assert_eq!(layout.kind, FatKind::Fat32);
        assert_eq!(layout.cluster_size, 4096);
        assert_eq!(layout.data_start_offset, 96 * 512);

        // Bad range spanning clusters 5, 6, 7
        let bad = vec![ByteRange {
            start: layout.data_start_offset + 3 * 4096, // cluster 5
            end: layout.data_start_offset + 6 * 4096,   // through cluster 7
        }];
        let (newly, already, skipped) =
            mark_bad_clusters_in_fat(&mut dev, &layout, &bad, false).expect("mark fat32");
        assert_eq!(newly, 2); // clusters 6 & 7
        assert_eq!(already, 0);
        assert_eq!(skipped, 1); // cluster 5 preserved because allocated!
        drop(dev);

        let after = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        for base in [fat0_off, fat1_off] {
            let c5 = u32::from_le_bytes(after[base + 5 * 4..base + 6 * 4].try_into().unwrap());
            let c6 = u32::from_le_bytes(after[base + 6 * 4..base + 7 * 4].try_into().unwrap());
            let c7 = u32::from_le_bytes(after[base + 7 * 4..base + 8 * 4].try_into().unwrap());
            assert_eq!(c5, 0x0FFF_FFFF);
            assert_eq!(c6, 0x0FFF_FFF7);
            assert_eq!(c7, 0x0FFF_FFF7);
        }
    }

    #[test]
    fn exfat_bad_cluster_marking_writes_fffffff7() {
        let tmp = std::env::temp_dir().join("mdt_test_exfat_repair.img");
        let _ = std::fs::remove_file(&tmp);

        let img_size = 4 * 1024 * 1024usize;
        let mut img = vec![0u8; img_size];
        img[3..11].copy_from_slice(b"EXFAT   ");
        img[0x50..0x54].copy_from_slice(&24u32.to_le_bytes()); // fat_offset = 24 sectors
        img[0x54..0x58].copy_from_slice(&32u32.to_le_bytes()); // fat_length = 32 sectors
        img[0x58..0x5C].copy_from_slice(&64u32.to_le_bytes()); // cluster_heap_offset = 64 sectors
        img[0x5C..0x60].copy_from_slice(&500u32.to_le_bytes()); // 500 clusters
        img[0x6C] = 9; // 512B sector
        img[0x6D] = 3; // 8 sectors/cluster = 4KiB cluster
        img[0x6E] = 1; // 1 FAT
        img[510] = 0x55;
        img[511] = 0xAA;
        std::fs::write(&tmp, &img).unwrap();

        let mut dev = DirectFile::open_rw(&tmp).unwrap();
        let layout = parse_fat_volume_layout(&mut dev).expect("parse exFAT");
        assert_eq!(layout.kind, FatKind::ExFat);

        let bad = vec![ByteRange {
            start: layout.data_start_offset + 8 * 4096, // cluster 10
            end: layout.data_start_offset + 10 * 4096,  // clusters 10 & 11
        }];
        let (newly, _, _) =
            mark_bad_clusters_in_fat(&mut dev, &layout, &bad, false).expect("mark exfat");
        assert_eq!(newly, 2);
        drop(dev);

        let after = std::fs::read(&tmp).unwrap();
        let _ = std::fs::remove_file(&tmp);
        let fat_off = 24 * 512;
        let c10 = u32::from_le_bytes(after[fat_off + 10 * 4..fat_off + 11 * 4].try_into().unwrap());
        let c11 = u32::from_le_bytes(after[fat_off + 11 * 4..fat_off + 12 * 4].try_into().unwrap());
        assert_eq!(c10, 0xFFFF_FFF7);
        assert_eq!(c11, 0xFFFF_FFF7);
    }

    #[test]
    fn slow_zone_toggle_includes_slow_blocks_and_isolates_them_from_healthy_segments() {
        use crate::disk::DriveKind;
        use crate::engine::{BlockCell, TestConfig};
        let disk = DiskInfo {
            name: "Test USB".to_string(),
            mount_point: PathBuf::from("/Volumes/TEST"),
            device_id: "disk4".to_string(),
            raw_disk_path: Some("/dev/rdisk4".to_string()),
            filesystem: "exFAT".to_string(),
            total_bytes: 32 * 1024 * MIB,
            free_bytes: 32 * 1024 * MIB,
            physical_bytes: 32 * 1024 * MIB,
            protocol: "USB 3.00".to_string(),
            kind: DriveKind::RemovableUsb,
            is_system: false,
            is_read_only: false,
            vendor: String::new(),
            model: String::new(),
            vid: None,
            pid: None,
            bcd_device: None,
            scsi_vendor: None,
            scsi_product: None,
            scsi_rev: None,
            serial: None,
            link_speed: None,
            max_power_ma: None,
            usb_manufacturer: None,
            usb_product: None,
        };
        let mut snap = LiveTestSnapshot::new(disk.clone(), TestConfig::default());
        snap.blocks = vec![
            BlockCell {
                index: 0,
                state: BlockState::Good,
                offset_bytes: 0,
                size_bytes: 8 * 1024 * MIB,
                write_mb_s: 0.0,
                read_mb_s: 120.0,
                note: None,
            },
            BlockCell {
                index: 1,
                state: BlockState::Slow,
                offset_bytes: 10 * 1024 * MIB,
                size_bytes: 2 * 1024 * MIB,
                write_mb_s: 0.0,
                read_mb_s: 1.8,
                note: None,
            },
        ];

        // With include_slow_blocks=false, slow_ranges is populated but bad_ranges is empty
        let d_off = analyze_repair_plan(&disk, Some(&snap), None, 16, false, 5.0);
        assert!(d_off.bad_ranges.is_empty());
        assert_eq!(d_off.slow_ranges.len(), 1);
        assert_eq!(d_off.healthy_segments.len(), 1);

        // With include_slow_blocks=true, slow zone is pulled into bad_ranges and split out of healthy_segments!
        let d_on = analyze_repair_plan(&disk, Some(&snap), None, 16, true, 5.0);
        assert_eq!(d_on.bad_ranges.len(), 1);
        assert_eq!(d_on.healthy_segments.len(), 2);
        assert!(d_on.healthy_segments[0].end <= 10 * 1024 * MIB);
        assert!(d_on.healthy_segments[1].start >= 12 * 1024 * MIB);
    }

    #[test]
    fn gpt_fat32_skips_efi_and_accepts_bpb_without_fat32_label() {
        let tmp = std::env::temp_dir().join(format!(
            "mdt_gpt_fat32_test_{:x}.img",
            generate_run_id()
        ));
        let total_size = 8 * MIB;
        {
            let f = File::create(&tmp).unwrap();
            f.set_len(total_size).unwrap();
        }
        let mut dev = DirectFile::open_rw(&tmp).unwrap();

        // LBA 0: Protective MBR (type 0xEE) + LBA 1: GPT Header + LBA 2: 2 GPT Entries
        let mut head = AlignedBuffer::new(4096);
        let h = head.as_mut_slice();
        // Protective MBR
        h[0x1BE + 4] = 0xEE;
        h[0x1BE + 8..0x1BE + 12].copy_from_slice(&1u32.to_le_bytes());
        h[0x1BE + 12..0x1BE + 16].copy_from_slice(&16383u32.to_le_bytes());
        h[510] = 0x55;
        h[511] = 0xAA;

        // GPT Header at offset 512 (LBA 1)
        h[512..520].copy_from_slice(b"EFI PART");
        h[512 + 72..512 + 80].copy_from_slice(&2u64.to_le_bytes()); // part_entry_lba = 2
        h[512 + 80..512 + 84].copy_from_slice(&4u32.to_le_bytes()); // num_entries = 4
        h[512 + 84..512 + 88].copy_from_slice(&128u32.to_le_bytes()); // entry_size = 128

        // Entry 0 at LBA 2 (offset 1024): small EFI System Partition (LBA 2048..4095)
        let e0 = 1024;
        let efi_guid: [u8; 16] = [
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B,
        ];
        h[e0..e0 + 16].copy_from_slice(&efi_guid);
        h[e0 + 32..e0 + 40].copy_from_slice(&2048u64.to_le_bytes());
        h[e0 + 40..e0 + 48].copy_from_slice(&4095u64.to_le_bytes());

        // Entry 1 at LBA 2 + 128 (offset 1152): Basic Data Partition (LBA 4096..16383)
        let e1 = 1152;
        let basic_data_guid: [u8; 16] = [
            0xA2, 0xA0, 0xD0, 0xEB, 0xE5, 0xB9, 0x33, 0x44, 0x87, 0xC0, 0x68, 0xB6, 0xB7, 0x26,
            0x99, 0xC7,
        ];
        h[e1..e1 + 16].copy_from_slice(&basic_data_guid);
        h[e1 + 32..e1 + 40].copy_from_slice(&4096u64.to_le_bytes());
        h[e1 + 40..e1 + 48].copy_from_slice(&16383u64.to_le_bytes());
        dev.write_at(0, &head).unwrap();

        // Write valid FAT32 VBR for EFI at LBA 2048 (1 MiB)
        let mut efi_vbr = AlignedBuffer::new(4096);
        let ev = efi_vbr.as_mut_slice();
        ev[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        ev[0x0D] = 8;
        ev[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        ev[0x10] = 2;
        ev[0x20..0x24].copy_from_slice(&2048u32.to_le_bytes());
        ev[0x24..0x28].copy_from_slice(&16u32.to_le_bytes());
        ev[0x52..0x57].copy_from_slice(b"FAT32");
        ev[510] = 0x55;
        ev[511] = 0xAA;
        dev.write_at(2048 * SECTOR_SIZE, &efi_vbr).unwrap();

        // Write valid FAT32 VBR for User Data Partition at LBA 4096 (2 MiB) WITHOUT "FAT32" string at 0x52!
        let mut data_vbr = AlignedBuffer::new(4096);
        let dv = data_vbr.as_mut_slice();
        dv[0x0B..0x0D].copy_from_slice(&512u16.to_le_bytes());
        dv[0x0D] = 1; // 1 sector per cluster so clusters >= 65525 triggers BPB FAT32 rule
        dv[0x0E..0x10].copy_from_slice(&32u16.to_le_bytes());
        dv[0x10] = 2;
        dv[0x20..0x24].copy_from_slice(&70000u32.to_le_bytes());
        dv[0x24..0x28].copy_from_slice(&512u32.to_le_bytes());
        // Intentionally omit b"FAT32" at 0x52..0x57!
        dv[510] = 0x55;
        dv[511] = 0xAA;
        dev.write_at(4096 * SECTOR_SIZE, &data_vbr).unwrap();
        dev.flush_to_media().unwrap();

        let layout = parse_fat_volume_layout(&mut dev).expect("GPT FAT32 must be detected");
        assert_eq!(layout.kind, FatKind::Fat32);
        // Must pick the user data partition (2 MiB), NOT the EFI partition (1 MiB)!
        assert_eq!(layout.partition_offset, 4096 * SECTOR_SIZE);

        drop(dev);
        let _ = std::fs::remove_file(&tmp);
    }
}
