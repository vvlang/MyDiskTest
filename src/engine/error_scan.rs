use crate::disk::direct_io::{AlignedBuffer, DirectFile};
use crate::disk::{format_bytes, format_bytes_decimal, DiskInfo};
use crate::engine::pattern::{fill_buffer, generate_run_id, verify_buffer, VerifyStatus};
use crate::engine::{
    BadSectorEntry, BlockCell, BlockState, EngineContext, SpeedSample, TestConfig, Verdict,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;
const FULL_IO_SIZE: usize = 2 * 1024 * 1024; // 2 MiB aligned sequential surface read
const QUICK_IO_SIZE: usize = 1024 * 1024; // 1 MiB sample per block in Quick Scan
const DRILL_IO_SIZE: usize = 64 * 1024; // 64 KiB drill-down when a bad sector is hit

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
enum ScanEvent {
    Init {
        scan_bytes: u64,
        start_offset: u64,
        grid_count: usize,
        cell_bytes: u64,
    },
    Phase {
        label: String,
    },
    Log {
        msg: String,
    },
    CellUpdate {
        index: usize,
        state: BlockState,
        #[serde(default)]
        write_mb_s: f32,
        read_mb_s: f32,
        progress: f32,
        #[serde(default)]
        bytes_written: u64,
        bytes_scanned: u64,
        current_mb_s: f64,
        #[serde(default)]
        avg_write_mb_s: f64,
        avg_read_mb_s: f64,
        eta_secs: Option<f64>,
        #[serde(default)]
        write_curve_pt: Option<SpeedSample>,
        curve_pt: Option<SpeedSample>,
        note: Option<String>,
        bad_entry: Option<BadSectorEntry>,
    },
    Done {
        verdict: Verdict,
    },
}

/// Entrypoint for HD Tune Pro / Victoria style Error Scan (Read-Only or Write+Verify Surface Scanner).
pub fn run(ctx: &EngineContext, disk: &DiskInfo, config: &TestConfig) {
    if config.error_scan_write && disk.is_system {
        let msg = "安全拦截：禁止对系统启动盘执行写入模式错误扫描！".to_string();
        ctx.log(&msg);
        ctx.finish(Verdict::Failed { error: msg });
        return;
    }
    if let Some(ref raw_path) = disk.raw_disk_path {
        run_raw_disk_error_scan(ctx, disk, raw_path, config);
    } else if config.error_scan_write {
        let msg = "写入模式错误扫描需要选择具体物理磁盘（不支持自定义目录）。".to_string();
        ctx.log(&msg);
        ctx.finish(Verdict::Failed { error: msg });
    } else {
        run_folder_read_scan(ctx, disk, config);
    }
}

fn compute_scan_bounds(disk_bytes: u64, config: &TestConfig) -> Result<(u64, u64), String> {
    if disk_bytes < 4 * MIB {
        return Err("目标磁盘容量过小，无法执行错误扫描。".to_string());
    }
    let start_raw = (config.error_scan_start_gb.max(0.0) * GIB as f64) as u64;
    let start = (start_raw / 4096) * 4096;
    let end_raw = if config.error_scan_end_gb > 0.0 {
        ((config.error_scan_end_gb * GIB as f64) as u64).min(disk_bytes)
    } else {
        disk_bytes
    };
    let end = (end_raw / 4096) * 4096;
    if end <= start + 4 * MIB {
        return Err("扫描起止区间无效：结束位置必须大于起始位置（至少 4 MiB）。".to_string());
    }
    Ok((start, end))
}

fn run_raw_disk_error_scan(
    ctx: &EngineContext,
    disk: &DiskInfo,
    raw_path: &str,
    config: &TestConfig,
) {
    let disk_bytes = disk.physical_bytes.max(disk.total_bytes);
    let (start_offset, end_offset) = match compute_scan_bounds(disk_bytes, config) {
        Ok(b) => b,
        Err(e) => {
            ctx.log(&e);
            ctx.finish(Verdict::Failed { error: e });
            return;
        }
    };
    let grid_count = config.grid_blocks.clamp(100, 2500);
    let write_mode = config.error_scan_write;

    // For READ-ONLY mode, try opening raw device directly without elevation first (works if already Admin/root).
    // For WRITE mode, ALWAYS go through the elevated worker so OS volume locking/unmounting is strictly enforced!
    if !write_mode {
        if let Ok(mut dev) = DirectFile::open_read(Path::new(raw_path)) {
            ctx.update(|s| s.direct_io_active = dev.unbuffered_active);
            ctx.log(format!(
                "已直接打开底层只读设备 {}，开始 HD Tune Pro 错误扫描（{}）",
                raw_path,
                if config.error_scan_quick {
                    "快速扫描"
                } else {
                    "完整表面扫描"
                }
            ));
            let emit = |ev: &ScanEvent| {
                let _ = apply_scan_event(ctx, ev.clone());
            };
            execute_surface_scan(
                &mut dev,
                raw_path,
                start_offset,
                end_offset,
                grid_count,
                config.error_scan_quick,
                false,
                config.slow_threshold_mb_s,
                config.speed_drop_pct,
                || ctx.is_cancelled(),
                &emit,
            );
            return;
        }
    }

    // Otherwise elevate via `--error-scan-worker`.
    let run_id = generate_run_id();
    let status_file =
        std::env::temp_dir().join(format!("mdt_escan_{:08x}.jsonl", run_id & 0xFFFF_FFFF));
    let cancel_file =
        std::env::temp_dir().join(format!("mdt_escan_{:08x}.cancel", run_id & 0xFFFF_FFFF));
    let _ = std::fs::remove_file(&status_file);
    let _ = std::fs::remove_file(&cancel_file);
    if let Err(e) = File::create(&status_file) {
        ctx.finish(Verdict::Failed {
            error: format!("无法创建错误扫描通信文件: {}", e),
        });
        return;
    }

    let exe_path = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            ctx.finish(Verdict::Failed {
                error: format!("无法定位当前程序路径: {}", e),
            });
            return;
        }
    };

    ctx.update(|s| {
        s.direct_io_active = true;
        s.target_bytes = end_offset - start_offset;
        s.phase_label = if write_mode {
            "正在请求管理员权限以独占锁定并执行写入+回读错误扫描...".to_string()
        } else {
            "正在请求管理员权限以只读访问底层物理扇区（零写入、无需卸载）...".to_string()
        };
    });
    ctx.log(format!(
        "准备启动{}错误扫描：设备 {}，区间 {} ~ {}，模式：{}，网格 {} 块",
        if write_mode { "【写入+回读校验】" } else { "HD Tune Pro 只读" },
        raw_path,
        format_bytes(start_offset),
        format_bytes(end_offset),
        if config.error_scan_quick {
            "快速扫描"
        } else {
            "完整扫描"
        },
        grid_count
    ));

    let mount_hint = disk.mount_point.to_string_lossy().to_string();
    let mut child = match spawn_elevated_scan_worker(
        &exe_path,
        raw_path,
        start_offset,
        end_offset,
        grid_count,
        config.error_scan_quick,
        write_mode,
        config.slow_threshold_mb_s,
        config.speed_drop_pct,
        &status_file,
        &cancel_file,
        &mount_hint,
    ) {
        Ok(c) => c,
        Err(e) => {
            let _ = std::fs::remove_file(&status_file);
            ctx.finish(Verdict::Failed { error: e });
            return;
        }
    };

    let mut lines_read = 0usize;
    let mut got_done = false;
    let mut sent_cancel = false;

    loop {
        if ctx.is_cancelled() && !sent_cancel {
            sent_cancel = true;
            let _ = File::create(&cancel_file);
            ctx.log("正在停止错误扫描...");
        }

        if let Ok(file) = File::open(&status_file) {
            let reader = BufReader::new(file);
            for (idx, line_res) in reader.lines().enumerate() {
                if idx < lines_read {
                    continue;
                }
                if let Ok(line) = line_res {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    lines_read = idx + 1;
                    if let Ok(ev) = serde_json::from_str::<ScanEvent>(trimmed) {
                        if apply_scan_event(ctx, ev) {
                            got_done = true;
                        }
                    }
                }
            }
        }

        match child.try_wait() {
            Ok(Some(status)) => {
                if let Ok(file) = File::open(&status_file) {
                    let reader = BufReader::new(file);
                    for (idx, line_res) in reader.lines().enumerate() {
                        if idx < lines_read {
                            continue;
                        }
                        if let Ok(line) = line_res {
                            if let Ok(ev) = serde_json::from_str::<ScanEvent>(line.trim()) {
                                if apply_scan_event(ctx, ev) {
                                    got_done = true;
                                }
                            }
                        }
                    }
                }
                if !got_done {
                    if ctx.is_cancelled() {
                        ctx.finish(Verdict::Cancelled {
                            summary: "错误扫描已手动停止。".to_string(),
                        });
                    } else if !status.success() {
                        ctx.finish(Verdict::Failed {
                            error: "管理员授权已取消或底层只读扫描未能启动。".to_string(),
                        });
                    } else {
                        ctx.finish(Verdict::Failed {
                            error: "错误扫描进程提前退出。".to_string(),
                        });
                    }
                }
                break;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(80)),
            Err(e) => {
                ctx.finish(Verdict::Failed {
                    error: format!("等待错误扫描进程失败: {}", e),
                });
                break;
            }
        }
    }

    let _ = std::fs::remove_file(&status_file);
    let _ = std::fs::remove_file(&cancel_file);
}

fn apply_scan_event(ctx: &EngineContext, ev: ScanEvent) -> bool {
    match ev {
        ScanEvent::Init {
            scan_bytes,
            start_offset,
            grid_count,
            cell_bytes,
        } => {
            let cells: Vec<BlockCell> = (0..grid_count)
                .map(|i| {
                    let off = start_offset + (i as u64) * cell_bytes;
                    let sz = cell_bytes.min((start_offset + scan_bytes).saturating_sub(off));
                    BlockCell {
                        index: i,
                        state: BlockState::Untested,
                        offset_bytes: off,
                        size_bytes: sz,
                        write_mb_s: 0.0,
                        read_mb_s: 0.0,
                        note: None,
                    }
                })
                .collect();
            ctx.update(|s| {
                s.target_bytes = scan_bytes;
                s.blocks = cells;
            });
            false
        }
        ScanEvent::Phase { label } => {
            ctx.update(|s| s.phase_label = label);
            false
        }
        ScanEvent::Log { msg } => {
            ctx.log(msg);
            false
        }
        ScanEvent::CellUpdate {
            index,
            state,
            write_mb_s,
            read_mb_s,
            progress,
            bytes_written,
            bytes_scanned,
            current_mb_s,
            avg_write_mb_s,
            avg_read_mb_s,
            eta_secs,
            write_curve_pt,
            curve_pt,
            note,
            bad_entry,
        } => {
            ctx.update(|s| {
                s.progress = progress;
                if bytes_written > 0 {
                    s.bytes_written = bytes_written;
                }
                s.bytes_verified = bytes_scanned;
                s.current_speed_mb_s = current_mb_s;
                if avg_write_mb_s > 0.0 {
                    s.avg_write_mb_s = avg_write_mb_s;
                }
                s.avg_read_mb_s = avg_read_mb_s;
                s.eta_secs = eta_secs;
                if let Some(cell) = s.blocks.get_mut(index) {
                    cell.state = state;
                    if write_mb_s > 0.0 {
                        cell.write_mb_s = write_mb_s;
                    }
                    cell.read_mb_s = read_mb_s;
                    if note.is_some() {
                        cell.note = note;
                    }
                }
                if let Some(pt) = write_curve_pt {
                    s.write_curve.push(pt);
                }
                if let Some(pt) = curve_pt {
                    s.read_curve.push(pt);
                }
                if let Some(entry) = bad_entry {
                    if s.bad_sectors.len() < 5000 {
                        s.bad_sectors.push(entry);
                    }
                }
            });
            false
        }
        ScanEvent::Done { verdict } => {
            ctx.finish(verdict);
            true
        }
    }
}

/// Adaptive rolling-median speed baseline tracker for sudden speed-drop detection.
///
/// Tracks the median speed of the most recent 24 *normal* cells so that:
/// - Gradual HDD inner-track speed decline adapts smoothly with zero false positives;
/// - Sudden NAND/LDPC-retry drop zones stay anchored against the pre-drop healthy baseline
///   instead of dragging the baseline down during a multi-cell dip.
struct SpeedBaselineTracker {
    window: VecDeque<f64>,
    max_window: usize,
    min_warmup: usize,
    min_baseline_mb_s: f64,
}

impl SpeedBaselineTracker {
    fn new() -> Self {
        Self {
            window: VecDeque::with_capacity(24),
            max_window: 24,
            min_warmup: 5,
            min_baseline_mb_s: 10.0,
        }
    }

    fn baseline(&self) -> Option<f64> {
        if self.window.len() < self.min_warmup {
            return None;
        }
        let mut sorted: Vec<f64> = self.window.iter().copied().collect();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let mid = sorted.len() / 2;
        let med = if sorted.len() % 2 == 1 {
            sorted[mid]
        } else {
            0.5 * (sorted[mid - 1] + sorted[mid])
        };
        if med >= self.min_baseline_mb_s {
            Some(med)
        } else {
            None
        }
    }

    /// Returns `Some((baseline_mb_s, drop_percent))` if `mb_s` plunged by at least `drop_pct`%
    /// relative to the current healthy rolling median baseline.
    fn check_drop(&self, mb_s: f64, drop_pct: f64) -> Option<(f64, f64)> {
        if drop_pct <= 0.0 || mb_s <= 0.0 {
            return None;
        }
        let base = self.baseline()?;
        let ratio = (drop_pct / 100.0).clamp(0.05, 0.95);
        let cutoff = base * (1.0 - ratio);
        if mb_s < cutoff {
            let actual_drop = ((1.0 - (mb_s / base)) * 100.0).clamp(0.0, 100.0);
            Some((base, actual_drop))
        } else {
            None
        }
    }

    fn record_normal(&mut self, mb_s: f64) {
        if mb_s <= 0.0 || !mb_s.is_finite() {
            return;
        }
        if self.window.len() >= self.max_window {
            self.window.pop_front();
        }
        self.window.push_back(mb_s);
    }
}

/// Core HD Tune Pro / Victoria surface scanner (read-only OR write+verify on raw physical disks or image files).
#[allow(clippy::too_many_arguments)]
fn execute_surface_scan<C, E>(
    dev: &mut DirectFile,
    dev_label: &str,
    start_offset: u64,
    end_offset: u64,
    grid_count: usize,
    quick_scan: bool,
    write_mode: bool,
    slow_threshold_mb_s: f64,
    speed_drop_pct: f64,
    is_cancelled: C,
    emit: &E,
) where
    C: Fn() -> bool,
    E: Fn(&ScanEvent),
{
    if write_mode {
        execute_write_surface_scan(
            dev,
            dev_label,
            start_offset,
            end_offset,
            grid_count,
            quick_scan,
            slow_threshold_mb_s,
            speed_drop_pct,
            is_cancelled,
            emit,
        );
        return;
    }
    let scan_bytes = end_offset.saturating_sub(start_offset);
    let actual_grid = grid_count.clamp(16, 2500);
    let cell_bytes = (scan_bytes / actual_grid as u64).max(4096);

    emit(&ScanEvent::Init {
        scan_bytes,
        start_offset,
        grid_count: actual_grid,
        cell_bytes,
    });
    emit(&ScanEvent::Phase {
        label: format!(
            "HD Tune Pro 错误扫描（{}，只读零写入）— 每格约 {}",
            if quick_scan { "快速扫描" } else { "完整表面扫描" },
            format_bytes(cell_bytes)
        ),
    });
    emit(&ScanEvent::Log {
        msg: format!(
            "开始扫描 {}：范围 {} ~ {}（共 {}），{} 格，每格 {}（慢速阈值 < {:.1} MB/s，突发掉速预警 {}）",
            dev_label,
            format_bytes(start_offset),
            format_bytes(end_offset),
            format_bytes_decimal(scan_bytes),
            actual_grid,
            format_bytes(cell_bytes),
            slow_threshold_mb_s,
            if speed_drop_pct > 0.0 {
                format!("≥ {:.0}%", speed_drop_pct)
            } else {
                "已关闭".to_string()
            }
        ),
    });

    let scan_start = Instant::now();
    let mut total_bytes_read: u64 = 0;
    let mut good_blocks = 0usize;
    let mut slow_blocks = 0usize;
    let mut drop_blocks = 0usize;
    let mut bad_blocks = 0usize;
    let mut last_curve_time = Instant::now();
    let mut baseline_tracker = SpeedBaselineTracker::new();

    if quick_scan {
        // ---- HD Tune Pro Quick Scan: read aligned 1 MiB sample at every grid cell ----
        let sample_len = (QUICK_IO_SIZE as u64).min(cell_bytes);
        let aligned_sample = ((sample_len / 4096).max(1) * 4096) as usize;
        let mut rbuf = AlignedBuffer::new(aligned_sample);

        for cell_idx in 0..actual_grid {
            if is_cancelled() {
                emit(&ScanEvent::Done {
                    verdict: Verdict::Cancelled {
                        summary: format!(
                            "快速错误扫描已停止：已扫 {}/{} 格（正常 {} / 慢速 {} / 突发掉速 {} / 坏道 {}）。",
                            cell_idx, actual_grid, good_blocks, slow_blocks, drop_blocks, bad_blocks
                        ),
                    },
                });
                return;
            }
            let off = ((start_offset + (cell_idx as u64) * cell_bytes) / 4096) * 4096;
            if off + (aligned_sample as u64) > end_offset {
                break;
            }

            let t0 = Instant::now();
            let res = dev.read_at(off, &mut rbuf);
            let dt = t0.elapsed().as_secs_f64().max(1e-6);
            let mb_s = (aligned_sample as f64 / (1024.0 * 1024.0)) / dt;

            let (state, note, bad_entry) = match res {
                Ok(()) => {
                    total_bytes_read += aligned_sample as u64;
                    if mb_s < slow_threshold_mb_s {
                        slow_blocks += 1;
                        let reason = format!(
                            "读取偏慢 ({:.2} MB/s，低于阈值 {:.1} MB/s)",
                            mb_s, slow_threshold_mb_s
                        );
                        let entry = BadSectorEntry {
                            block_index: cell_idx,
                            offset_bytes: off,
                            lba_512: off / 512,
                            speed_mb_s: mb_s,
                            is_hard_error: false,
                            reason: reason.clone(),
                        };
                        (BlockState::Slow, Some(reason), Some(entry))
                    } else if let Some((base, pct)) = baseline_tracker.check_drop(mb_s, speed_drop_pct)
                    {
                        drop_blocks += 1;
                        let reason = format!(
                            "突发掉速：{:.2} MB/s（较正常基准 {:.1} MB/s 骤降 {:.0}%）",
                            mb_s, base, pct
                        );
                        if drop_blocks <= 30 {
                            emit(&ScanEvent::Log {
                                msg: format!(
                                    "🟠 区块 #{} | 偏移 {} — {}",
                                    cell_idx + 1,
                                    format_bytes(off),
                                    reason
                                ),
                            });
                        }
                        let entry = BadSectorEntry {
                            block_index: cell_idx,
                            offset_bytes: off,
                            lba_512: off / 512,
                            speed_mb_s: mb_s,
                            is_hard_error: false,
                            reason: reason.clone(),
                        };
                        (BlockState::SpeedDrop, Some(reason), Some(entry))
                    } else {
                        baseline_tracker.record_normal(mb_s);
                        good_blocks += 1;
                        (BlockState::Good, None, None)
                    }
                }
                Err(e) => {
                    bad_blocks += 1;
                    let reason = format!("扇区读取失败 (I/O 错误): {}", e);
                    emit(&ScanEvent::Log {
                        msg: format!(
                            "❌ 发现坏道！区块 #{} | 偏移 {} (LBA {}) — {}",
                            cell_idx + 1,
                            format_bytes(off),
                            off / 512,
                            e
                        ),
                    });
                    let entry = BadSectorEntry {
                        block_index: cell_idx,
                        offset_bytes: off,
                        lba_512: off / 512,
                        speed_mb_s: 0.0,
                        is_hard_error: true,
                        reason: reason.clone(),
                    };
                    (BlockState::Bad, Some(reason), Some(entry))
                }
            };

            let elapsed = scan_start.elapsed().as_secs_f64().max(1e-6);
            let avg_r = (total_bytes_read as f64 / (1024.0 * 1024.0)) / elapsed;
            let prog = (cell_idx + 1) as f32 / actual_grid as f32;
            let eta = if prog > 0.01 {
                Some(elapsed * ((1.0 - prog as f64) / prog as f64))
            } else {
                None
            };
            let is_anomaly = matches!(
                state,
                BlockState::SpeedDrop | BlockState::Slow | BlockState::Bad
            );
            let emit_curve =
                is_anomaly || last_curve_time.elapsed().as_millis() >= 60 || cell_idx + 1 == actual_grid;
            if emit_curve {
                last_curve_time = Instant::now();
            }

            emit(&ScanEvent::CellUpdate {
                index: cell_idx,
                state,
                write_mb_s: 0.0,
                read_mb_s: mb_s as f32,
                progress: prog,
                bytes_written: 0,
                bytes_scanned: total_bytes_read,
                current_mb_s: mb_s,
                avg_write_mb_s: 0.0,
                avg_read_mb_s: avg_r,
                eta_secs: eta,
                write_curve_pt: None,
                curve_pt: if emit_curve {
                    Some(SpeedSample {
                        x: off as f64 / GIB as f64,
                        mb_per_sec: mb_s,
                    })
                } else {
                    None
                },
                note,
                bad_entry,
            });
        }
    } else {
        // ---- HD Tune Pro Standard Full Surface Scan: read 100% of every byte in range ----
        let mut rbuf = AlignedBuffer::new(FULL_IO_SIZE);
        let mut drill_buf = AlignedBuffer::new(DRILL_IO_SIZE);

        for cell_idx in 0..actual_grid {
            let cell_start = ((start_offset + (cell_idx as u64) * cell_bytes) / 4096) * 4096;
            let cell_end = if cell_idx + 1 == actual_grid {
                end_offset
            } else {
                ((start_offset + ((cell_idx + 1) as u64) * cell_bytes) / 4096) * 4096
            }
            .min(end_offset);

            if cell_start >= cell_end {
                continue;
            }

            let cell_t0 = Instant::now();
            let mut pos = cell_start;
            let mut cell_read: u64 = 0;
            let mut cell_hard_errors: usize = 0;
            let mut first_err_offset: Option<u64> = None;
            let mut first_err_msg = String::new();
            let mut min_chunk_mb_s = f64::MAX;
            let mut min_chunk_dt = 0.0f64;
            let mut min_chunk_off = cell_start;

            while pos < cell_end {
                if is_cancelled() {
                    emit(&ScanEvent::Done {
                        verdict: Verdict::Cancelled {
                            summary: format!(
                                "完整错误扫描已停止：已扫 {}/{} 格（正常 {} / 慢速 {} / 突发掉速 {} / 坏道 {}）。",
                                cell_idx, actual_grid, good_blocks, slow_blocks, drop_blocks, bad_blocks
                            ),
                        },
                    });
                    return;
                }

                let rem = cell_end - pos;
                let step = (FULL_IO_SIZE as u64).min(rem);
                let aligned_step = ((step / 4096) * 4096) as usize;
                if aligned_step == 0 {
                    break;
                }

                let chunk_t0 = Instant::now();
                let res = dev.read_at(pos, &mut rbuf.as_mut_slice()[..aligned_step]);
                let chunk_dt = chunk_t0.elapsed().as_secs_f64().max(1e-6);
                match res {
                    Ok(()) => {
                        cell_read += aligned_step as u64;
                        total_bytes_read += aligned_step as u64;
                        let chunk_mb_s = (aligned_step as f64 / (1024.0 * 1024.0)) / chunk_dt;
                        if chunk_mb_s < min_chunk_mb_s {
                            min_chunk_mb_s = chunk_mb_s;
                            min_chunk_dt = chunk_dt;
                            min_chunk_off = pos;
                        }
                    }
                    Err(_) => {
                        // Drill down at 64 KiB granularity to pinpoint exact bad LBA!
                        let mut dpos = pos;
                        let dend = pos + aligned_step as u64;
                        while dpos < dend {
                            let dstep = (DRILL_IO_SIZE as u64).min(dend - dpos);
                            let daligned = ((dstep / 4096) * 4096) as usize;
                            if daligned == 0 {
                                break;
                            }
                            if let Err(de) = dev.read_at(dpos, &mut drill_buf.as_mut_slice()[..daligned]) {
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(dpos);
                                    first_err_msg = de.to_string();
                                }
                            } else {
                                cell_read += daligned as u64;
                                total_bytes_read += daligned as u64;
                            }
                            dpos += daligned as u64;
                        }
                    }
                }
                pos += aligned_step as u64;
            }

            let cell_dt = cell_t0.elapsed().as_secs_f64().max(1e-6);
            let cell_mb_s = (cell_read as f64 / (1024.0 * 1024.0)) / cell_dt;
            let mut curve_speed = cell_mb_s;
            let (state, note, bad_entry) = if cell_hard_errors > 0 {
                bad_blocks += 1;
                let bad_off = first_err_offset.unwrap_or(cell_start);
                let reason = format!(
                    "读取坏道 ({} 处错误，首个错误 LBA {}: {})",
                    cell_hard_errors,
                    bad_off / 512,
                    first_err_msg
                );
                emit(&ScanEvent::Log {
                    msg: format!(
                        "❌ 发现坏道！区块 #{} | 偏移 {} (LBA {}) — {}",
                        cell_idx + 1,
                        format_bytes(bad_off),
                        bad_off / 512,
                        first_err_msg
                    ),
                });
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: bad_off,
                    lba_512: bad_off / 512,
                    speed_mb_s: cell_mb_s,
                    is_hard_error: true,
                    reason: reason.clone(),
                };
                (BlockState::Bad, Some(reason), Some(entry))
            } else if cell_mb_s < slow_threshold_mb_s {
                slow_blocks += 1;
                let reason = format!(
                    "读取慢速预警 ({:.2} MB/s，低于 {:.1} MB/s)",
                    cell_mb_s, slow_threshold_mb_s
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: cell_start,
                    lba_512: cell_start / 512,
                    speed_mb_s: cell_mb_s,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::Slow, Some(reason), Some(entry))
            } else if let Some((base, pct)) = baseline_tracker.check_drop(cell_mb_s, speed_drop_pct)
            {
                drop_blocks += 1;
                let reason = format!(
                    "突发掉速：均速 {:.2} MB/s（较正常基准 {:.1} MB/s 骤降 {:.0}%）",
                    cell_mb_s, base, pct
                );
                if drop_blocks <= 30 {
                    emit(&ScanEvent::Log {
                        msg: format!(
                            "🟠 区块 #{} | 偏移 {} — {}",
                            cell_idx + 1,
                            format_bytes(cell_start),
                            reason
                        ),
                    });
                }
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: cell_start,
                    lba_512: cell_start / 512,
                    speed_mb_s: cell_mb_s,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::SpeedDrop, Some(reason), Some(entry))
            } else if min_chunk_mb_s < f64::MAX
                && min_chunk_dt >= 0.04
                && baseline_tracker
                    .check_drop(min_chunk_mb_s, speed_drop_pct)
                    .is_some()
            {
                // Catch sharp localized 2 MiB NAND stalls inside a large cell that would otherwise
                // be averaged away by surrounding fast chunks!
                let (base, pct) = baseline_tracker
                    .check_drop(min_chunk_mb_s, speed_drop_pct)
                    .unwrap();
                drop_blocks += 1;
                curve_speed = min_chunk_mb_s;
                let reason = format!(
                    "突发掉速：局部最低 {:.2} MB/s / 均速 {:.1} MB/s（较基准 {:.1} MB/s 骤降 {:.0}%）",
                    min_chunk_mb_s, cell_mb_s, base, pct
                );
                if drop_blocks <= 30 {
                    emit(&ScanEvent::Log {
                        msg: format!(
                            "🟠 区块 #{} | 局部偏移 {} (LBA {}) — {}",
                            cell_idx + 1,
                            format_bytes(min_chunk_off),
                            min_chunk_off / 512,
                            reason
                        ),
                    });
                }
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: min_chunk_off,
                    lba_512: min_chunk_off / 512,
                    speed_mb_s: min_chunk_mb_s,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::SpeedDrop, Some(reason), Some(entry))
            } else {
                baseline_tracker.record_normal(cell_mb_s);
                good_blocks += 1;
                (BlockState::Good, None, None)
            };

            let elapsed = scan_start.elapsed().as_secs_f64().max(1e-6);
            let avg_r = (total_bytes_read as f64 / (1024.0 * 1024.0)) / elapsed;
            let prog = (cell_idx + 1) as f32 / actual_grid as f32;
            let rem_mb = scan_bytes.saturating_sub(total_bytes_read) as f64 / (1024.0 * 1024.0);
            let eta = if avg_r > 0.1 { Some(rem_mb / avg_r) } else { None };
            let is_anomaly = matches!(
                state,
                BlockState::SpeedDrop | BlockState::Slow | BlockState::Bad
            );
            let emit_curve =
                is_anomaly || last_curve_time.elapsed().as_millis() >= 100 || cell_idx + 1 == actual_grid;
            if emit_curve {
                last_curve_time = Instant::now();
            }

            emit(&ScanEvent::CellUpdate {
                index: cell_idx,
                state,
                write_mb_s: 0.0,
                read_mb_s: curve_speed as f32,
                progress: prog,
                bytes_written: 0,
                bytes_scanned: total_bytes_read,
                current_mb_s: curve_speed,
                avg_write_mb_s: 0.0,
                avg_read_mb_s: avg_r,
                eta_secs: eta,
                write_curve_pt: None,
                curve_pt: if emit_curve {
                    Some(SpeedSample {
                        x: cell_start as f64 / GIB as f64,
                        mb_per_sec: curve_speed,
                    })
                } else {
                    None
                },
                note,
                bad_entry,
            });
        }
    }

    let total_checked = (good_blocks + slow_blocks + drop_blocks + bad_blocks).max(1);
    let damaged_pct = (bad_blocks as f64 / total_checked as f64) * 100.0;
    let verdict = if bad_blocks > 0 {
        Verdict::BadBlocks {
            verified_bytes: total_bytes_read,
            bad_count: bad_blocks,
            slow_count: slow_blocks + drop_blocks,
            summary: format!(
                "HD Tune Pro 错误扫描发现坏道！共扫描 {} 格（实读 {}）：损坏 {} 格 ({:.2}%)，突发掉速 {} 格，慢速预警 {} 格，正常 {} 格。请立即备份重要数据！",
                total_checked,
                format_bytes(total_bytes_read),
                bad_blocks,
                damaged_pct,
                drop_blocks,
                slow_blocks,
                good_blocks
            ),
        }
    } else if slow_blocks > 0 || drop_blocks > 0 {
        Verdict::Healthy {
            verified_bytes: total_bytes_read,
            summary: format!(
                "错误扫描完成（无硬坏道，损坏率 0.0%）：共扫描 {} 格（实读 {}），发现突发掉速 {} 格、慢速预警 {} 格，其余 {} 格完全健康（可前往「🛠 坏块维修」刷新或屏蔽掉速区）。",
                total_checked,
                format_bytes(total_bytes_read),
                drop_blocks,
                slow_blocks,
                good_blocks
            ),
        }
    } else {
        Verdict::Healthy {
            verified_bytes: total_bytes_read,
            summary: format!(
                "HD Tune Pro 错误扫描 100% 健康通过！损坏率 0.0%（共扫描 {} 格，覆盖范围 {}，零坏道、零突发掉速、零慢速块）。",
                total_checked,
                format_bytes_decimal(scan_bytes)
            ),
        }
    };

    emit(&ScanEvent::Log {
        msg: format!(
            "错误扫描结束：正常 {} | 突发掉速 {} | 慢速 {} | 坏道 {}（损坏率 {:.2}%）",
            good_blocks, drop_blocks, slow_blocks, bad_blocks, damaged_pct
        ),
    });
    emit(&ScanEvent::Done { verdict });
}

/// Destructive Write+Verify surface error scanner (Quick 1 MiB/cell OR Full 100% byte-by-byte).
/// Writes deterministic self-verifying patterns (`run_id + LBA_offset + checksum`), flushes to
/// physical media, reads back & verifies every sector, and monitors BOTH write & read speed curves
/// and sudden speed drops!
#[allow(clippy::too_many_arguments)]
fn execute_write_surface_scan<C, E>(
    dev: &mut DirectFile,
    dev_label: &str,
    start_offset: u64,
    end_offset: u64,
    grid_count: usize,
    quick_scan: bool,
    slow_threshold_mb_s: f64,
    speed_drop_pct: f64,
    is_cancelled: C,
    emit: &E,
) where
    C: Fn() -> bool,
    E: Fn(&ScanEvent),
{
    let run_id = generate_run_id();
    let scan_bytes = end_offset.saturating_sub(start_offset);
    let actual_grid = grid_count.clamp(16, 2500);
    let cell_bytes = (scan_bytes / actual_grid as u64).max(4096);

    emit(&ScanEvent::Init {
        scan_bytes,
        start_offset,
        grid_count: actual_grid,
        cell_bytes,
    });
    emit(&ScanEvent::Phase {
        label: format!(
            "写入+回读校验错误扫描（{}，覆写物理扇区）— 每格约 {}",
            if quick_scan { "快速写入采样" } else { "完整写入校验" },
            format_bytes(cell_bytes)
        ),
    });
    emit(&ScanEvent::Log {
        msg: format!(
            "⚠️ 开始【写入+回读校验】扫描 {}：范围 {} ~ {}（共 {}），{} 格，每格 {}（慢速 < {:.1} MB/s，突发掉速 {}，批次 0x{:08X}）",
            dev_label,
            format_bytes(start_offset),
            format_bytes(end_offset),
            format_bytes_decimal(scan_bytes),
            actual_grid,
            format_bytes(cell_bytes),
            slow_threshold_mb_s,
            if speed_drop_pct > 0.0 {
                format!("≥ {:.0}%", speed_drop_pct)
            } else {
                "已关闭".to_string()
            },
            run_id & 0xFFFF_FFFF
        ),
    });

    let scan_start = Instant::now();
    let mut total_written: u64 = 0;
    let mut total_verified: u64 = 0;
    let mut total_write_secs: f64 = 0.0;
    let mut total_read_secs: f64 = 0.0;
    let mut good_blocks = 0usize;
    let mut slow_blocks = 0usize;
    let mut drop_blocks = 0usize;
    let mut bad_blocks = 0usize;
    let mut wrapped_blocks = 0usize;
    let mut last_curve_time = Instant::now();
    let mut write_baseline = SpeedBaselineTracker::new();
    let mut read_baseline = SpeedBaselineTracker::new();

    if quick_scan {
        let sample_len = (QUICK_IO_SIZE as u64).min(cell_bytes);
        let aligned_sample = ((sample_len / 4096).max(1) * 4096) as usize;
        let mut wbuf = AlignedBuffer::new(aligned_sample);
        let mut rbuf = AlignedBuffer::new(aligned_sample);

        for cell_idx in 0..actual_grid {
            if is_cancelled() {
                emit(&ScanEvent::Done {
                    verdict: Verdict::Cancelled {
                        summary: format!(
                            "快速写入错误扫描已停止：已测 {}/{} 格（正常 {} / 慢速 {} / 突发掉速 {} / 坏道 {}）。",
                            cell_idx, actual_grid, good_blocks, slow_blocks, drop_blocks, bad_blocks
                        ),
                    },
                });
                return;
            }
            let off = ((start_offset + (cell_idx as u64) * cell_bytes) / 4096) * 4096;
            if off + (aligned_sample as u64) > end_offset {
                break;
            }

            fill_buffer(&mut wbuf, run_id, off);
            let tw = Instant::now();
            let w_res = dev.write_at(off, &wbuf);
            if w_res.is_ok() {
                let _ = dev.flush_to_media();
            }
            let w_dt = tw.elapsed().as_secs_f64().max(1e-6);
            let w_mb_s = (aligned_sample as f64 / (1024.0 * 1024.0)) / w_dt;

            let (state, note, bad_entry, r_mb_s) = match w_res {
                Err(e) => {
                    bad_blocks += 1;
                    let reason = format!("扇区写入失败 (I/O 错误): {}", e);
                    emit(&ScanEvent::Log {
                        msg: format!(
                            "❌ 写入坏道！区块 #{} | 偏移 {} (LBA {}) — {}",
                            cell_idx + 1,
                            format_bytes(off),
                            off / 512,
                            e
                        ),
                    });
                    let entry = BadSectorEntry {
                        block_index: cell_idx,
                        offset_bytes: off,
                        lba_512: off / 512,
                        speed_mb_s: 0.0,
                        is_hard_error: true,
                        reason: reason.clone(),
                    };
                    (BlockState::Bad, Some(reason), Some(entry), 0.0)
                }
                Ok(()) => {
                    total_written += aligned_sample as u64;
                    total_write_secs += w_dt;
                    let tr = Instant::now();
                    let r_res = dev.read_at(off, &mut rbuf);
                    let r_dt = tr.elapsed().as_secs_f64().max(1e-6);
                    let r_mb = (aligned_sample as f64 / (1024.0 * 1024.0)) / r_dt;
                    match r_res {
                        Err(e) => {
                            bad_blocks += 1;
                            let reason = format!("写入后回读失败 (I/O 错误): {}", e);
                            emit(&ScanEvent::Log {
                                msg: format!(
                                    "❌ 回读坏道！区块 #{} | 偏移 {} (LBA {}) — {}",
                                    cell_idx + 1,
                                    format_bytes(off),
                                    off / 512,
                                    e
                                ),
                            });
                            let entry = BadSectorEntry {
                                block_index: cell_idx,
                                offset_bytes: off,
                                lba_512: off / 512,
                                speed_mb_s: 0.0,
                                is_hard_error: true,
                                reason: reason.clone(),
                            };
                            (BlockState::Bad, Some(reason), Some(entry), 0.0)
                        }
                        Ok(()) => {
                            total_verified += aligned_sample as u64;
                            total_read_secs += r_dt;
                            match verify_buffer(&rbuf, run_id, off) {
                                VerifyStatus::Ok => {
                                    let min_rw = w_mb_s.min(r_mb);
                                    if min_rw < slow_threshold_mb_s {
                                        slow_blocks += 1;
                                        let reason = format!(
                                            "写/读偏慢（写 {:.2} / 读 {:.2} MB/s，低于阈值 {:.1} MB/s）",
                                            w_mb_s, r_mb, slow_threshold_mb_s
                                        );
                                        let entry = BadSectorEntry {
                                            block_index: cell_idx,
                                            offset_bytes: off,
                                            lba_512: off / 512,
                                            speed_mb_s: min_rw,
                                            is_hard_error: false,
                                            reason: reason.clone(),
                                        };
                                        (BlockState::Slow, Some(reason), Some(entry), r_mb)
                                    } else if let Some((base, pct)) =
                                        write_baseline.check_drop(w_mb_s, speed_drop_pct)
                                    {
                                        drop_blocks += 1;
                                        let reason = format!(
                                            "突发掉速(写)：{:.2} MB/s（较写基准 {:.1} MB/s 骤降 {:.0}%，读 {:.1} MB/s）",
                                            w_mb_s, base, pct, r_mb
                                        );
                                        if drop_blocks <= 30 {
                                            emit(&ScanEvent::Log {
                                                msg: format!(
                                                    "🟠 区块 #{} | 偏移 {} — {}",
                                                    cell_idx + 1,
                                                    format_bytes(off),
                                                    reason
                                                ),
                                            });
                                        }
                                        let entry = BadSectorEntry {
                                            block_index: cell_idx,
                                            offset_bytes: off,
                                            lba_512: off / 512,
                                            speed_mb_s: w_mb_s,
                                            is_hard_error: false,
                                            reason: reason.clone(),
                                        };
                                        (BlockState::SpeedDrop, Some(reason), Some(entry), r_mb)
                                    } else if let Some((base, pct)) =
                                        read_baseline.check_drop(r_mb, speed_drop_pct)
                                    {
                                        drop_blocks += 1;
                                        let reason = format!(
                                            "突发掉速(读)：{:.2} MB/s（较读基准 {:.1} MB/s 骤降 {:.0}%，写 {:.1} MB/s）",
                                            r_mb, base, pct, w_mb_s
                                        );
                                        if drop_blocks <= 30 {
                                            emit(&ScanEvent::Log {
                                                msg: format!(
                                                    "🟠 区块 #{} | 偏移 {} — {}",
                                                    cell_idx + 1,
                                                    format_bytes(off),
                                                    reason
                                                ),
                                            });
                                        }
                                        let entry = BadSectorEntry {
                                            block_index: cell_idx,
                                            offset_bytes: off,
                                            lba_512: off / 512,
                                            speed_mb_s: r_mb,
                                            is_hard_error: false,
                                            reason: reason.clone(),
                                        };
                                        (BlockState::SpeedDrop, Some(reason), Some(entry), r_mb)
                                    } else {
                                        write_baseline.record_normal(w_mb_s);
                                        read_baseline.record_normal(r_mb);
                                        good_blocks += 1;
                                        (BlockState::Good, None, None, r_mb)
                                    }
                                }
                                VerifyStatus::Wrapped {
                                    expected_offset,
                                    found_offset,
                                } => {
                                    wrapped_blocks += 1;
                                    let reason = format!(
                                        "写入回读发现扩容回绕（期望 {} 实读 {}）",
                                        format_bytes(expected_offset),
                                        format_bytes(found_offset)
                                    );
                                    let entry = BadSectorEntry {
                                        block_index: cell_idx,
                                        offset_bytes: off,
                                        lba_512: off / 512,
                                        speed_mb_s: r_mb,
                                        is_hard_error: true,
                                        reason: reason.clone(),
                                    };
                                    (BlockState::Wrapped, Some(reason), Some(entry), r_mb)
                                }
                                VerifyStatus::ZeroFilled => {
                                    bad_blocks += 1;
                                    let reason = "写入后回读全 0x00（静默丢写/黑洞坏块）".to_string();
                                    let entry = BadSectorEntry {
                                        block_index: cell_idx,
                                        offset_bytes: off,
                                        lba_512: off / 512,
                                        speed_mb_s: r_mb,
                                        is_hard_error: true,
                                        reason: reason.clone(),
                                    };
                                    (BlockState::Bad, Some(reason), Some(entry), r_mb)
                                }
                                VerifyStatus::FFFilled => {
                                    bad_blocks += 1;
                                    let reason = "写入后回读全 0xFF（未写入/闪存损坏）".to_string();
                                    let entry = BadSectorEntry {
                                        block_index: cell_idx,
                                        offset_bytes: off,
                                        lba_512: off / 512,
                                        speed_mb_s: r_mb,
                                        is_hard_error: true,
                                        reason: reason.clone(),
                                    };
                                    (BlockState::Bad, Some(reason), Some(entry), r_mb)
                                }
                                VerifyStatus::Corrupted { reason } => {
                                    bad_blocks += 1;
                                    let full_r = format!("写入校验不一致：{}", reason);
                                    let entry = BadSectorEntry {
                                        block_index: cell_idx,
                                        offset_bytes: off,
                                        lba_512: off / 512,
                                        speed_mb_s: r_mb,
                                        is_hard_error: true,
                                        reason: full_r.clone(),
                                    };
                                    (BlockState::Bad, Some(full_r), Some(entry), r_mb)
                                }
                            }
                        }
                    }
                }
            };

            let elapsed = scan_start.elapsed().as_secs_f64().max(1e-6);
            let avg_w = if total_write_secs > 1e-6 {
                (total_written as f64 / (1024.0 * 1024.0)) / total_write_secs
            } else {
                0.0
            };
            let avg_r = if total_read_secs > 1e-6 {
                (total_verified as f64 / (1024.0 * 1024.0)) / total_read_secs
            } else {
                0.0
            };
            let prog = (cell_idx + 1) as f32 / actual_grid as f32;
            let eta = if prog > 0.01 {
                Some(elapsed * ((1.0 - prog as f64) / prog as f64))
            } else {
                None
            };
            let is_anomaly = matches!(
                state,
                BlockState::SpeedDrop | BlockState::Slow | BlockState::Bad | BlockState::Wrapped
            );
            let emit_curve =
                is_anomaly || last_curve_time.elapsed().as_millis() >= 60 || cell_idx + 1 == actual_grid;
            if emit_curve {
                last_curve_time = Instant::now();
            }

            emit(&ScanEvent::CellUpdate {
                index: cell_idx,
                state,
                write_mb_s: w_mb_s as f32,
                read_mb_s: r_mb_s as f32,
                progress: prog,
                bytes_written: total_written,
                bytes_scanned: total_verified,
                current_mb_s: w_mb_s,
                avg_write_mb_s: avg_w,
                avg_read_mb_s: avg_r,
                eta_secs: eta,
                write_curve_pt: if emit_curve {
                    Some(SpeedSample {
                        x: off as f64 / GIB as f64,
                        mb_per_sec: w_mb_s,
                    })
                } else {
                    None
                },
                curve_pt: if emit_curve && r_mb_s > 0.0 {
                    Some(SpeedSample {
                        x: off as f64 / GIB as f64,
                        mb_per_sec: r_mb_s,
                    })
                } else {
                    None
                },
                note,
                bad_entry,
            });
        }
    } else {
        // ---- Full Write+Verify Surface Scan: write & verify 100% of every byte in range ----
        let mut wbuf = AlignedBuffer::new(FULL_IO_SIZE);
        let mut rbuf = AlignedBuffer::new(FULL_IO_SIZE);
        let mut drill_wbuf = AlignedBuffer::new(DRILL_IO_SIZE);
        let mut drill_rbuf = AlignedBuffer::new(DRILL_IO_SIZE);

        for cell_idx in 0..actual_grid {
            let cell_start = ((start_offset + (cell_idx as u64) * cell_bytes) / 4096) * 4096;
            let cell_end = if cell_idx + 1 == actual_grid {
                end_offset
            } else {
                ((start_offset + ((cell_idx + 1) as u64) * cell_bytes) / 4096) * 4096
            }
            .min(end_offset);
            if cell_start >= cell_end {
                continue;
            }

            let mut cell_written: u64 = 0;
            let mut cell_verified: u64 = 0;
            let mut cell_hard_errors: usize = 0;
            let mut cell_wrapped = false;
            let mut first_err_offset: Option<u64> = None;
            let mut first_err_msg = String::new();
            let mut min_w_chunk_mb = f64::MAX;
            let mut min_w_chunk_dt = 0.0f64;
            let mut min_w_chunk_off = cell_start;
            let mut min_r_chunk_mb = f64::MAX;
            let mut min_r_chunk_dt = 0.0f64;
            let mut min_r_chunk_off = cell_start;

            // Sub-pass A: Write 100% of cell
            let cell_tw = Instant::now();
            let mut pos = cell_start;
            while pos < cell_end {
                if is_cancelled() {
                    emit(&ScanEvent::Done {
                        verdict: Verdict::Cancelled {
                            summary: format!(
                                "完整写入错误扫描已停止：已测 {}/{} 格（正常 {} / 慢速 {} / 突发掉速 {} / 坏道 {}）。",
                                cell_idx, actual_grid, good_blocks, slow_blocks, drop_blocks, bad_blocks
                            ),
                        },
                    });
                    return;
                }
                let step = (FULL_IO_SIZE as u64).min(cell_end - pos);
                let aligned_step = ((step / 4096) * 4096) as usize;
                if aligned_step == 0 {
                    break;
                }
                fill_buffer(&mut wbuf.as_mut_slice()[..aligned_step], run_id, pos);
                let ct0 = Instant::now();
                let res = dev.write_at(pos, &wbuf.as_slice()[..aligned_step]);
                let cdt = ct0.elapsed().as_secs_f64().max(1e-6);
                match res {
                    Ok(()) => {
                        cell_written += aligned_step as u64;
                        total_written += aligned_step as u64;
                        let cmb = (aligned_step as f64 / (1024.0 * 1024.0)) / cdt;
                        if cmb < min_w_chunk_mb {
                            min_w_chunk_mb = cmb;
                            min_w_chunk_dt = cdt;
                            min_w_chunk_off = pos;
                        }
                    }
                    Err(_) => {
                        let mut dpos = pos;
                        let dend = pos + aligned_step as u64;
                        while dpos < dend {
                            let daligned = (((DRILL_IO_SIZE as u64).min(dend - dpos) / 4096) * 4096) as usize;
                            if daligned == 0 {
                                break;
                            }
                            fill_buffer(&mut drill_wbuf.as_mut_slice()[..daligned], run_id, dpos);
                            if let Err(de) = dev.write_at(dpos, &drill_wbuf.as_slice()[..daligned]) {
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(dpos);
                                    first_err_msg = format!("写入错误: {}", de);
                                }
                            } else {
                                cell_written += daligned as u64;
                                total_written += daligned as u64;
                            }
                            dpos += daligned as u64;
                        }
                    }
                }
                pos += aligned_step as u64;
            }
            let _ = dev.flush_to_media();
            let cell_w_dt = cell_tw.elapsed().as_secs_f64().max(1e-6);
            total_write_secs += cell_w_dt;
            let cell_w_mb_s = (cell_written as f64 / (1024.0 * 1024.0)) / cell_w_dt;

            // Sub-pass B: Read-back & verify 100% of cell
            let cell_tr = Instant::now();
            pos = cell_start;
            while pos < cell_end {
                if is_cancelled() {
                    emit(&ScanEvent::Done {
                        verdict: Verdict::Cancelled {
                            summary: format!(
                                "完整写入错误扫描已停止：已测 {}/{} 格（正常 {} / 慢速 {} / 突发掉速 {} / 坏道 {}）。",
                                cell_idx, actual_grid, good_blocks, slow_blocks, drop_blocks, bad_blocks
                            ),
                        },
                    });
                    return;
                }
                let step = (FULL_IO_SIZE as u64).min(cell_end - pos);
                let aligned_step = ((step / 4096) * 4096) as usize;
                if aligned_step == 0 {
                    break;
                }
                let ct0 = Instant::now();
                let res = dev.read_at(pos, &mut rbuf.as_mut_slice()[..aligned_step]);
                let cdt = ct0.elapsed().as_secs_f64().max(1e-6);
                match res {
                    Ok(()) => {
                        cell_verified += aligned_step as u64;
                        total_verified += aligned_step as u64;
                        let cmb = (aligned_step as f64 / (1024.0 * 1024.0)) / cdt;
                        if cmb < min_r_chunk_mb {
                            min_r_chunk_mb = cmb;
                            min_r_chunk_dt = cdt;
                            min_r_chunk_off = pos;
                        }
                        match verify_buffer(&rbuf.as_slice()[..aligned_step], run_id, pos) {
                            VerifyStatus::Ok => {}
                            VerifyStatus::Wrapped {
                                expected_offset,
                                found_offset,
                            } => {
                                cell_wrapped = true;
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(pos);
                                    first_err_msg = format!(
                                        "扩容回绕（期望 {} 实读 {}）",
                                        format_bytes(expected_offset),
                                        format_bytes(found_offset)
                                    );
                                }
                            }
                            VerifyStatus::ZeroFilled => {
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(pos);
                                    first_err_msg = "写入后回读全 0x00（黑洞/丢写）".to_string();
                                }
                            }
                            VerifyStatus::FFFilled => {
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(pos);
                                    first_err_msg = "写入后回读全 0xFF（未写入/坏块）".to_string();
                                }
                            }
                            VerifyStatus::Corrupted { reason } => {
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(pos);
                                    first_err_msg = format!("校验损坏: {}", reason);
                                }
                            }
                        }
                    }
                    Err(_) => {
                        let mut dpos = pos;
                        let dend = pos + aligned_step as u64;
                        while dpos < dend {
                            let daligned = (((DRILL_IO_SIZE as u64).min(dend - dpos) / 4096) * 4096) as usize;
                            if daligned == 0 {
                                break;
                            }
                            if let Err(de) = dev.read_at(dpos, &mut drill_rbuf.as_mut_slice()[..daligned]) {
                                cell_hard_errors += 1;
                                if first_err_offset.is_none() {
                                    first_err_offset = Some(dpos);
                                    first_err_msg = format!("回读错误: {}", de);
                                }
                            } else {
                                cell_verified += daligned as u64;
                                total_verified += daligned as u64;
                            }
                            dpos += daligned as u64;
                        }
                    }
                }
                pos += aligned_step as u64;
            }
            let cell_r_dt = cell_tr.elapsed().as_secs_f64().max(1e-6);
            total_read_secs += cell_r_dt;
            let cell_r_mb_s = (cell_verified as f64 / (1024.0 * 1024.0)) / cell_r_dt;

            let mut curve_w = cell_w_mb_s;
            let mut curve_r = cell_r_mb_s;
            let (state, note, bad_entry) = if cell_wrapped {
                wrapped_blocks += 1;
                let bad_off = first_err_offset.unwrap_or(cell_start);
                let reason = format!(
                    "写入校验发现扩容回绕（LBA {}: {}）",
                    bad_off / 512,
                    first_err_msg
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: bad_off,
                    lba_512: bad_off / 512,
                    speed_mb_s: cell_w_mb_s.min(cell_r_mb_s),
                    is_hard_error: true,
                    reason: reason.clone(),
                };
                (BlockState::Wrapped, Some(reason), Some(entry))
            } else if cell_hard_errors > 0 {
                bad_blocks += 1;
                let bad_off = first_err_offset.unwrap_or(cell_start);
                let reason = format!(
                    "写入/校验坏道 ({} 处错误，首个 LBA {}: {})",
                    cell_hard_errors,
                    bad_off / 512,
                    first_err_msg
                );
                emit(&ScanEvent::Log {
                    msg: format!(
                        "❌ 发现坏道！区块 #{} | 偏移 {} (LBA {}) — {}",
                        cell_idx + 1,
                        format_bytes(bad_off),
                        bad_off / 512,
                        first_err_msg
                    ),
                });
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: bad_off,
                    lba_512: bad_off / 512,
                    speed_mb_s: cell_w_mb_s.min(cell_r_mb_s),
                    is_hard_error: true,
                    reason: reason.clone(),
                };
                (BlockState::Bad, Some(reason), Some(entry))
            } else if cell_w_mb_s.min(cell_r_mb_s) < slow_threshold_mb_s {
                slow_blocks += 1;
                let min_rw = cell_w_mb_s.min(cell_r_mb_s);
                let reason = format!(
                    "写/读慢速预警（写 {:.2} / 读 {:.2} MB/s，低于 {:.1} MB/s）",
                    cell_w_mb_s, cell_r_mb_s, slow_threshold_mb_s
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: cell_start,
                    lba_512: cell_start / 512,
                    speed_mb_s: min_rw,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::Slow, Some(reason), Some(entry))
            } else if let Some((base, pct)) =
                write_baseline.check_drop(cell_w_mb_s, speed_drop_pct)
            {
                drop_blocks += 1;
                let reason = format!(
                    "突发掉速(写)：均速 {:.2} MB/s（较写基准 {:.1} MB/s 骤降 {:.0}%，读 {:.1} MB/s）",
                    cell_w_mb_s, base, pct, cell_r_mb_s
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: cell_start,
                    lba_512: cell_start / 512,
                    speed_mb_s: cell_w_mb_s,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::SpeedDrop, Some(reason), Some(entry))
            } else if let Some((base, pct)) =
                read_baseline.check_drop(cell_r_mb_s, speed_drop_pct)
            {
                drop_blocks += 1;
                let reason = format!(
                    "突发掉速(读)：均速 {:.2} MB/s（较读基准 {:.1} MB/s 骤降 {:.0}%，写 {:.1} MB/s）",
                    cell_r_mb_s, base, pct, cell_w_mb_s
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: cell_start,
                    lba_512: cell_start / 512,
                    speed_mb_s: cell_r_mb_s,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::SpeedDrop, Some(reason), Some(entry))
            } else if min_w_chunk_mb < f64::MAX
                && min_w_chunk_dt >= 0.04
                && write_baseline
                    .check_drop(min_w_chunk_mb, speed_drop_pct)
                    .is_some()
            {
                let (base, pct) = write_baseline
                    .check_drop(min_w_chunk_mb, speed_drop_pct)
                    .unwrap();
                drop_blocks += 1;
                curve_w = min_w_chunk_mb;
                let reason = format!(
                    "突发掉速(写)：局部最低 {:.2} MB/s / 均速 {:.1} MB/s（较写基准 {:.1} MB/s 骤降 {:.0}%）",
                    min_w_chunk_mb, cell_w_mb_s, base, pct
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: min_w_chunk_off,
                    lba_512: min_w_chunk_off / 512,
                    speed_mb_s: min_w_chunk_mb,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::SpeedDrop, Some(reason), Some(entry))
            } else if min_r_chunk_mb < f64::MAX
                && min_r_chunk_dt >= 0.04
                && read_baseline
                    .check_drop(min_r_chunk_mb, speed_drop_pct)
                    .is_some()
            {
                let (base, pct) = read_baseline
                    .check_drop(min_r_chunk_mb, speed_drop_pct)
                    .unwrap();
                drop_blocks += 1;
                curve_r = min_r_chunk_mb;
                let reason = format!(
                    "突发掉速(读)：局部最低 {:.2} MB/s / 均速 {:.1} MB/s（较读基准 {:.1} MB/s 骤降 {:.0}%）",
                    min_r_chunk_mb, cell_r_mb_s, base, pct
                );
                let entry = BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: min_r_chunk_off,
                    lba_512: min_r_chunk_off / 512,
                    speed_mb_s: min_r_chunk_mb,
                    is_hard_error: false,
                    reason: reason.clone(),
                };
                (BlockState::SpeedDrop, Some(reason), Some(entry))
            } else {
                write_baseline.record_normal(cell_w_mb_s);
                read_baseline.record_normal(cell_r_mb_s);
                good_blocks += 1;
                (BlockState::Good, None, None)
            };

            let elapsed = scan_start.elapsed().as_secs_f64().max(1e-6);
            let avg_w = if total_write_secs > 1e-6 {
                (total_written as f64 / (1024.0 * 1024.0)) / total_write_secs
            } else {
                0.0
            };
            let avg_r = if total_read_secs > 1e-6 {
                (total_verified as f64 / (1024.0 * 1024.0)) / total_read_secs
            } else {
                0.0
            };
            let prog = (cell_idx + 1) as f32 / actual_grid as f32;
            let eta = if prog > 0.01 {
                Some(elapsed * ((1.0 - prog as f64) / prog as f64))
            } else {
                None
            };
            let is_anomaly = matches!(
                state,
                BlockState::SpeedDrop | BlockState::Slow | BlockState::Bad | BlockState::Wrapped
            );
            let emit_curve =
                is_anomaly || last_curve_time.elapsed().as_millis() >= 100 || cell_idx + 1 == actual_grid;
            if emit_curve {
                last_curve_time = Instant::now();
            }

            emit(&ScanEvent::CellUpdate {
                index: cell_idx,
                state,
                write_mb_s: curve_w as f32,
                read_mb_s: curve_r as f32,
                progress: prog,
                bytes_written: total_written,
                bytes_scanned: total_verified,
                current_mb_s: curve_w,
                avg_write_mb_s: avg_w,
                avg_read_mb_s: avg_r,
                eta_secs: eta,
                write_curve_pt: if emit_curve {
                    Some(SpeedSample {
                        x: cell_start as f64 / GIB as f64,
                        mb_per_sec: curve_w,
                    })
                } else {
                    None
                },
                curve_pt: if emit_curve {
                    Some(SpeedSample {
                        x: cell_start as f64 / GIB as f64,
                        mb_per_sec: curve_r,
                    })
                } else {
                    None
                },
                note,
                bad_entry,
            });
        }
    }

    let total_checked = (good_blocks + slow_blocks + drop_blocks + bad_blocks + wrapped_blocks).max(1);
    let damaged_pct = ((bad_blocks + wrapped_blocks) as f64 / total_checked as f64) * 100.0;
    let reformat_hint = if start_offset < MIB {
        "（本次从 0 GB 写入已清空分区表，请重新格式化磁盘后再存放文件）"
    } else {
        "（所选区间物理扇区已覆写校验，请重新格式化或检查分区后再使用）"
    };

    let verdict = if wrapped_blocks > 0 {
        Verdict::FakeCapacity {
            reported_bytes: end_offset,
            estimated_real_bytes: start_offset,
            reason: format!(
                "写入+回读错误扫描检出 {} 处扩容回绕异常（坏块 {} 格，损坏率 {:.2}%），判定为假容量/扩容设备！",
                wrapped_blocks, bad_blocks, damaged_pct
            ),
        }
    } else if bad_blocks > 0 {
        Verdict::BadBlocks {
            verified_bytes: total_verified,
            bad_count: bad_blocks,
            slow_count: slow_blocks + drop_blocks,
            summary: format!(
                "写入+回读错误扫描发现坏块！共测 {} 格（写入 {} / 校验 {}）：坏块 {} 格 ({:.2}%)，突发掉速 {} 格，慢速 {} 格，正常 {} 格。{}",
                total_checked,
                format_bytes(total_written),
                format_bytes(total_verified),
                bad_blocks,
                damaged_pct,
                drop_blocks,
                slow_blocks,
                good_blocks,
                reformat_hint
            ),
        }
    } else if slow_blocks > 0 || drop_blocks > 0 {
        Verdict::Healthy {
            verified_bytes: total_verified,
            summary: format!(
                "写入+回读错误扫描完成（零坏块，损坏率 0.0%）：共测 {} 格（写入 {} / 校验 {}），发现突发掉速 {} 格、慢速 {} 格，其余 {} 格全速健康。{}",
                total_checked,
                format_bytes(total_written),
                format_bytes(total_verified),
                drop_blocks,
                slow_blocks,
                good_blocks,
                reformat_hint
            ),
        }
    } else {
        Verdict::Healthy {
            verified_bytes: total_verified,
            summary: format!(
                "写入+回读错误扫描 100% 通过！损坏率 0.0%（共测 {} 格，写入 {} / 校验 {}，零坏块、零突发掉速、零慢速块）。{}",
                total_checked,
                format_bytes(total_written),
                format_bytes(total_verified),
                reformat_hint
            ),
        }
    };

    emit(&ScanEvent::Log {
        msg: format!(
            "写入+回读扫描结束：正常 {} | 突发掉速 {} | 慢速 {} | 坏道 {} | 扩容回绕 {}（损坏率 {:.2}%）",
            good_blocks, drop_blocks, slow_blocks, bad_blocks, wrapped_blocks, damaged_pct
        ),
    });
    emit(&ScanEvent::Done { verdict });
}

/// Fallback read-only scanner when user chooses a custom directory instead of a physical disk:
/// recursively scans all existing files in the folder via unbuffered read to find unreadable files/blocks.
fn run_folder_read_scan(ctx: &EngineContext, disk: &DiskInfo, config: &TestConfig) {
    ctx.update(|s| {
        s.phase_label = "正在枚举目标目录内全部文件进行只读可读性扫描...".to_string();
    });

    let mut files = Vec::new();
    let mut total_size: u64 = 0;
    collect_files_recursive(&disk.mount_point, &mut files, &mut total_size);

    if files.is_empty() || total_size == 0 {
        let msg = "该自定义目录中没有任何可供只读扫描的文件（如需全盘表面错误扫描，请在左侧选择具体物理磁盘）。".to_string();
        ctx.log(&msg);
        ctx.finish(Verdict::Failed { error: msg });
        return;
    }

    let grid_count = files.len().min(config.grid_blocks.clamp(64, 1000));
    let cells: Vec<BlockCell> = (0..grid_count)
        .map(|i| BlockCell {
            index: i,
            state: BlockState::Untested,
            offset_bytes: (total_size / grid_count as u64) * i as u64,
            size_bytes: (total_size / grid_count as u64).max(1),
            write_mb_s: 0.0,
            read_mb_s: 0.0,
            note: None,
        })
        .collect();

    ctx.update(|s| {
        s.target_bytes = total_size;
        s.blocks = cells;
        s.phase_label = format!("只读文件错误扫描（共 {} 个文件，{}）...", files.len(), format_bytes(total_size));
    });

    let mut buf = vec![0u8; 1024 * 1024];
    let start = Instant::now();
    let mut read_total: u64 = 0;
    let mut bad_files = 0usize;

    for (idx, (path, fsize)) in files.iter().enumerate() {
        if ctx.is_cancelled() {
            ctx.finish(Verdict::Cancelled {
                summary: "目录只读错误扫描已停止。".to_string(),
            });
            return;
        }
        let cell_idx = (idx * grid_count / files.len()).min(grid_count - 1);
        let t0 = Instant::now();
        let mut ok = true;
        let mut err_msg = String::new();

        match File::open(path) {
            Ok(mut f) => {
                use std::io::Read;
                loop {
                    match f.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => read_total += n as u64,
                        Err(e) => {
                            ok = false;
                            err_msg = format!("{} 读取失败: {}", path.display(), e);
                            break;
                        }
                    }
                }
            }
            Err(e) => {
                ok = false;
                err_msg = format!("{} 打开失败: {}", path.display(), e);
            }
        }

        let dt = t0.elapsed().as_secs_f64().max(1e-6);
        let mb_s = (*fsize as f64 / (1024.0 * 1024.0)) / dt;
        let avg_r = (read_total as f64 / (1024.0 * 1024.0)) / start.elapsed().as_secs_f64().max(1e-6);

        if !ok {
            bad_files += 1;
            ctx.log(format!("❌ {}", err_msg));
        }
        ctx.update(|s| {
            s.bytes_verified = read_total;
            s.current_speed_mb_s = mb_s;
            s.avg_read_mb_s = avg_r;
            s.progress = (idx + 1) as f32 / files.len() as f32;
            if !ok {
                s.blocks[cell_idx].state = BlockState::Bad;
                s.blocks[cell_idx].note = Some(err_msg.clone());
                s.bad_sectors.push(BadSectorEntry {
                    block_index: cell_idx,
                    offset_bytes: read_total,
                    lba_512: 0,
                    speed_mb_s: 0.0,
                    is_hard_error: true,
                    reason: err_msg.clone(),
                });
            } else if s.blocks[cell_idx].state != BlockState::Bad {
                s.blocks[cell_idx].state = BlockState::Good;
                s.blocks[cell_idx].read_mb_s = mb_s as f32;
            }
        });
    }

    if bad_files > 0 {
        ctx.finish(Verdict::BadBlocks {
            verified_bytes: read_total,
            bad_count: bad_files,
            slow_count: 0,
            summary: format!("目录只读扫描完成：发现 {} 个不可读/损坏文件。", bad_files),
        });
    } else {
        ctx.finish(Verdict::Healthy {
            verified_bytes: read_total,
            summary: format!(
                "目录只读扫描通过：全部 {} 个文件（{}）读取正常，零损坏。",
                files.len(),
                format_bytes(read_total)
            ),
        });
    }
}

fn collect_files_recursive(dir: &Path, out: &mut Vec<(PathBuf, u64)>, total: &mut u64) {
    if out.len() >= 10000 {
        return;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                collect_files_recursive(&p, out, total);
            } else if let Ok(meta) = entry.metadata() {
                if meta.is_file() {
                    let len = meta.len();
                    *total += len;
                    out.push((p, len));
                }
            }
        }
    }
}

#[cfg(target_os = "macos")]
#[allow(clippy::too_many_arguments)]
fn spawn_elevated_scan_worker(
    exe_path: &Path,
    raw_path: &str,
    start_offset: u64,
    end_offset: u64,
    grid_count: usize,
    quick: bool,
    write_mode: bool,
    slow_threshold: f64,
    speed_drop_pct: f64,
    status_file: &Path,
    cancel_file: &Path,
    mount_hint: &str,
) -> Result<std::process::Child, String> {
    let sh_quote = |s: &str| -> String { format!("'{}'", s.replace('\'', "'\\''")) };
    let inner_cmd = format!(
        "{} --error-scan-worker {} {} {} {} {} {:.2} {} {} {:.1} {} {}",
        sh_quote(&exe_path.to_string_lossy()),
        sh_quote(raw_path),
        start_offset,
        end_offset,
        grid_count,
        if quick { "1" } else { "0" },
        slow_threshold,
        sh_quote(&status_file.to_string_lossy()),
        sh_quote(&cancel_file.to_string_lossy()),
        speed_drop_pct,
        if write_mode { "1" } else { "0" },
        sh_quote(mount_hint),
    );
    let escaped = inner_cmd.replace('\\', "\\\\").replace('"', "\\\"");
    let prompt_text = if write_mode {
        "MyDiskTest 需要管理员权限以卸载磁盘并执行【写入+回读校验】表面错误扫描（将清空所选区间数据）："
    } else {
        "MyDiskTest 需要管理员权限以只读方式扫描底层物理扇区（零写入、不会改动磁盘数据）："
    };
    let script = format!(
        "do shell script \"{}\" with administrator privileges with prompt \"{}\"",
        escaped, prompt_text
    );
    Command::new("osascript")
        .args(["-e", &script])
        .spawn()
        .map_err(|e| format!("无法调用 macOS 授权弹窗: {}", e))
}

#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn spawn_elevated_scan_worker(
    exe_path: &Path,
    raw_path: &str,
    start_offset: u64,
    end_offset: u64,
    grid_count: usize,
    quick: bool,
    write_mode: bool,
    slow_threshold: f64,
    speed_drop_pct: f64,
    status_file: &Path,
    cancel_file: &Path,
    mount_hint: &str,
) -> Result<std::process::Child, String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x08000000;

    let clean_mount = mount_hint.trim_end_matches('\\');
    let args_str = format!(
        "--error-scan-worker \"{}\" {} {} {} {} {:.2} \"{}\" \"{}\" {:.1} {} \"{}\"",
        raw_path,
        start_offset,
        end_offset,
        grid_count,
        if quick { "1" } else { "0" },
        slow_threshold,
        status_file.display(),
        cancel_file.display(),
        speed_drop_pct,
        if write_mode { "1" } else { "0" },
        clean_mount
    );
    let ps = format!(
        "Start-Process -FilePath '{}' -ArgumentList '{}' -Verb RunAs -Wait -WindowStyle Hidden",
        exe_path.display().to_string().replace('\'', "''"),
        args_str.replace('\'', "''")
    );
    Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &ps])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("无法触发 Windows UAC 管理员授权: {}", e))
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
#[allow(clippy::too_many_arguments)]
fn spawn_elevated_scan_worker(
    exe_path: &Path,
    raw_path: &str,
    start_offset: u64,
    end_offset: u64,
    grid_count: usize,
    quick: bool,
    write_mode: bool,
    slow_threshold: f64,
    speed_drop_pct: f64,
    status_file: &Path,
    cancel_file: &Path,
    mount_hint: &str,
) -> Result<std::process::Child, String> {
    Command::new(exe_path)
        .args([
            "--error-scan-worker",
            raw_path,
            &start_offset.to_string(),
            &end_offset.to_string(),
            &grid_count.to_string(),
            if quick { "1" } else { "0" },
            &format!("{:.2}", slow_threshold),
            &status_file.to_string_lossy(),
            &cancel_file.to_string_lossy(),
            &format!("{:.1}", speed_drop_pct),
            if write_mode { "1" } else { "0" },
            mount_hint,
        ])
        .spawn()
        .map_err(|e| format!("启动错误扫描进程失败: {}", e))
}

/// Headless elevated worker entrypoint for `--error-scan-worker`.
pub fn run_cli_worker(args: &[String]) -> i32 {
    if args.len() < 8 {
        eprintln!("Invalid --error-scan-worker arguments");
        return 2;
    }
    let raw_path = &args[0];
    let start_offset: u64 = args[1].parse().unwrap_or(0);
    let end_offset: u64 = args[2].parse().unwrap_or(0);
    let grid_count: usize = args[3].parse().unwrap_or(1000).clamp(100, 2500);
    let quick = args[4] == "1";
    let slow_threshold: f64 = args[5].parse().unwrap_or(5.0);
    let status_path = PathBuf::from(&args[6]);
    let cancel_path = PathBuf::from(&args[7]);
    let speed_drop_pct: f64 = args
        .get(8)
        .and_then(|s| s.parse().ok())
        .unwrap_or(50.0);
    let write_mode = args.get(9).map(|s| s == "1").unwrap_or(false);
    let mount_hint: Option<&str> = args.get(10).map(|s| s.as_str()).filter(|s| !s.is_empty());

    let emit = |ev: &ScanEvent| {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&status_path) {
            if let Ok(line) = serde_json::to_string(ev) {
                let _ = writeln!(f, "{}", line);
                let _ = f.flush();
            }
        }
    };

    if write_mode {
        let lower_raw = raw_path.to_ascii_lowercase();
        let upper_mp = mount_hint.unwrap_or("").to_ascii_uppercase();
        if lower_raw == "/dev/rdisk0"
            || lower_raw == "/dev/disk0"
            || lower_raw == r"\\.\physicaldrive0"
            || upper_mp == "/"
            || upper_mp.starts_with("C:\\")
            || upper_mp == "C:"
        {
            emit(&ScanEvent::Done {
                verdict: Verdict::Failed {
                    error: format!("安全拦截：拒绝在系统启动盘 {} 上执行写入模式错误扫描！", raw_path),
                },
            });
            return 0;
        }
    }

    #[cfg(target_os = "macos")]
    let _remount_guard = if write_mode {
        let bsd_whole = raw_path.replace("/dev/rdisk", "/dev/disk");
        emit(&ScanEvent::Phase {
            label: format!("正在卸载 {} 卷以获取独占底层写入权限...", bsd_whole),
        });
        match Command::new("diskutil")
            .args(["unmountDisk", &bsd_whole])
            .output()
        {
            Ok(o) if o.status.success() => {
                emit(&ScanEvent::Log {
                    msg: format!("已安全卸载 {}，开始写入+回读表面扫描", bsd_whole),
                });
                Some(ScanRemountGuard { bsd_whole })
            }
            Ok(o) => {
                let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                emit(&ScanEvent::Done {
                    verdict: Verdict::Failed {
                        error: format!("卸载磁盘失败（可能有程序正占用该盘）: {}", err),
                    },
                });
                return 0;
            }
            Err(e) => {
                emit(&ScanEvent::Done {
                    verdict: Verdict::Failed {
                        error: format!("调用 diskutil 卸载失败: {}", e),
                    },
                });
                return 0;
            }
        }
    } else {
        None
    };

    #[cfg(target_os = "windows")]
    let _win_lock_guard = if write_mode {
        emit(&ScanEvent::Phase {
            label: format!("正在独占锁定并卸载 {} 上的挂载卷以执行写入错误扫描...", raw_path),
        });
        match crate::disk::direct_io::WinDiskVolumeGuard::lock_and_dismount_physical_disk(
            raw_path,
            mount_hint,
            true,
        ) {
            Ok(guard) => {
                emit(&ScanEvent::Log {
                    msg: guard.summary(),
                });
                Some(guard)
            }
            Err(err_msg) => {
                emit(&ScanEvent::Log {
                    msg: format!("🛑 {}", err_msg),
                });
                emit(&ScanEvent::Done {
                    verdict: Verdict::Failed { error: err_msg },
                });
                return 0;
            }
        }
    } else {
        None
    };

    let open_res = if write_mode {
        DirectFile::open_rw(Path::new(raw_path))
    } else {
        DirectFile::open_read(Path::new(raw_path))
    };

    let mut dev = match open_res {
        Ok(f) => f,
        Err(e) => {
            #[cfg(target_os = "macos")]
            let msg = if e.raw_os_error() == Some(1) {
                format!(
                    "macOS 隐私保护拦截了底层设备 {} 访问（Operation not permitted）。\n\
                    请点击下方「打开完全磁盘访问权限设置」按钮，在「系统设置 → 隐私与安全性 → 完全磁盘访问权限」中添加并开启 MyDiskTest.app，重启本软件后即可执行物理表面错误扫描！",
                    raw_path
                )
            } else {
                format!(
                    "无法以{}打开物理设备 {}: {}",
                    if write_mode { "读写模式" } else { "只读模式" },
                    raw_path,
                    e
                )
            };
            #[cfg(not(target_os = "macos"))]
            let msg = format!(
                "无法以{}打开物理设备 {}: {}",
                if write_mode { "读写模式" } else { "只读模式" },
                raw_path,
                e
            );

            emit(&ScanEvent::Done {
                verdict: Verdict::Failed { error: msg },
            });
            return 0;
        }
    };

    execute_surface_scan(
        &mut dev,
        raw_path,
        start_offset,
        end_offset,
        grid_count,
        quick,
        write_mode,
        slow_threshold,
        speed_drop_pct,
        || cancel_path.exists(),
        &emit,
    );
    drop(dev);
    #[cfg(target_os = "macos")]
    drop(_remount_guard);
    #[cfg(target_os = "windows")]
    drop(_win_lock_guard);
    0
}

#[cfg(target_os = "macos")]
struct ScanRemountGuard {
    bsd_whole: String,
}

#[cfg(target_os = "macos")]
impl Drop for ScanRemountGuard {
    fn drop(&mut self) {
        let _ = Command::new("diskutil")
            .args(["mountDisk", &self.bsd_whole])
            .output();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surface_scan_quick_and_full_on_mock_image() {
        let dir = std::env::temp_dir().join(format!("mdt_escan_unit_{:x}", generate_run_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let img = dir.join("disk.img");
        let size = 16 * MIB;
        {
            let f = File::create(&img).unwrap();
            f.set_len(size).unwrap();
        }

        // Test Quick Scan
        let mut dev = DirectFile::open_read(&img).unwrap();
        let done_verdict = std::cell::RefCell::new(None);
        let emit = |ev: &ScanEvent| {
            if let ScanEvent::Done { verdict } = ev {
                *done_verdict.borrow_mut() = Some(verdict.clone());
            }
        };
        execute_surface_scan(&mut dev, "mock_quick", 0, size, 16, true, false, 0.01, 50.0, || false, &emit);
        assert!(matches!(&*done_verdict.borrow(), Some(Verdict::Healthy { .. })));

        // Test Full Scan
        let done_verdict_full = std::cell::RefCell::new(None);
        let emit_full = |ev: &ScanEvent| {
            if let ScanEvent::Done { verdict } = ev {
                *done_verdict_full.borrow_mut() = Some(verdict.clone());
            }
        };
        execute_surface_scan(&mut dev, "mock_full", 0, size, 16, false, false, 0.01, 50.0, || false, &emit_full);
        assert!(matches!(&*done_verdict_full.borrow(), Some(Verdict::Healthy { .. })));

        // Test Write+Verify Quick & Full Scan on RW image
        drop(dev);
        let mut rw_dev = DirectFile::open_rw(&img).unwrap();
        let write_quick_verdict = std::cell::RefCell::new(None);
        let write_quick_bytes = std::cell::Cell::new(0u64);
        let emit_wq = |ev: &ScanEvent| match ev {
            ScanEvent::CellUpdate { bytes_written, .. } => write_quick_bytes.set(*bytes_written),
            ScanEvent::Done { verdict } => *write_quick_verdict.borrow_mut() = Some(verdict.clone()),
            _ => {}
        };
        execute_surface_scan(&mut rw_dev, "mock_write_quick", 0, size, 16, true, true, 0.01, 50.0, || false, &emit_wq);
        assert!(matches!(&*write_quick_verdict.borrow(), Some(Verdict::Healthy { .. })));
        assert_eq!(write_quick_bytes.get(), size);

        let write_full_verdict = std::cell::RefCell::new(None);
        let emit_wf = |ev: &ScanEvent| {
            if let ScanEvent::Done { verdict } = ev {
                *write_full_verdict.borrow_mut() = Some(verdict.clone());
            }
        };
        execute_surface_scan(&mut rw_dev, "mock_write_full", 0, size, 16, false, true, 0.01, 50.0, || false, &emit_wf);
        assert!(matches!(&*write_full_verdict.borrow(), Some(Verdict::Healthy { .. })));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn speed_baseline_tracker_catches_sudden_drops_and_ignores_hdd_taper() {
        // 1. Gradual HDD outer->inner taper (200 MB/s -> 100 MB/s over 100 cells): ZERO false drops!
        let mut hdd = SpeedBaselineTracker::new();
        for i in 0..100 {
            let speed = 200.0 - (i as f64);
            assert!(
                hdd.check_drop(speed, 50.0).is_none(),
                "Gradual HDD taper at cell {} ({:.1} MB/s) must not trigger false drop",
                i,
                speed
            );
            hdd.record_normal(speed);
        }

        // 2. USB 3.0 drive at ~120 MB/s suddenly plunges to 30 MB/s for 15 cells, then recovers
        let mut usb = SpeedBaselineTracker::new();
        for _ in 0..10 {
            usb.record_normal(120.0);
        }
        for i in 0..15 {
            let hit = usb
                .check_drop(30.0, 50.0)
                .expect("sustained 75% sudden drop must stay flagged across entire dip zone");
            assert!((hit.0 - 120.0).abs() < 1.0, "baseline stayed anchored at 120 MB/s (cell {})", i);
            assert!((hit.1 - 75.0).abs() < 1.0);
        }
        // Recovery back to 118 MB/s clears immediately
        assert!(usb.check_drop(118.0, 50.0).is_none());
        // Disabled threshold (0%) never flags
        assert!(usb.check_drop(15.0, 0.0).is_none());
    }
}
