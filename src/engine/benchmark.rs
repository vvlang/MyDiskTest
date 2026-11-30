use crate::disk::direct_io::{AlignedBuffer, DirectFile};
use crate::disk::{format_bytes, DiskInfo};
use crate::engine::pattern::{fill_buffer, generate_run_id};
use crate::engine::{
    compute_target_bytes, BenchmarkMetrics, BlockSizeBenchRow, EngineContext, SpeedSample,
    TempWorkspace, TestConfig, Verdict,
};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const KIB: usize = 1024;
const MIB: u64 = 1024 * 1024;
const SEQ_BLOCK: usize = 1024 * 1024; // 1 MiB
const RAND_BLOCK: usize = 4096; // 4 KiB
const QD32_WORKERS: usize = 32;

/// Classic MyDiskTest / ATTO Disk Benchmark 11-tier transfer size ladder (4 KB .. 4 MB).
const LADDER_TIERS: &[(usize, &str, u64)] = &[
    (4 * KIB, "4 KB", 4 * MIB),
    (8 * KIB, "8 KB", 8 * MIB),
    (16 * KIB, "16 KB", 16 * MIB),
    (32 * KIB, "32 KB", 32 * MIB),
    (64 * KIB, "64 KB", 32 * MIB),
    (128 * KIB, "128 KB", 32 * MIB),
    (256 * KIB, "256 KB", 48 * MIB),
    (512 * KIB, "512 KB", 48 * MIB),
    (1024 * KIB, "1 MB", 64 * MIB),
    (2048 * KIB, "2 MB", 64 * MIB),
    (4096 * KIB, "4 MB", 64 * MIB),
];

/// Runs a comprehensive Read/Write Speed Benchmark:
/// 1. Sequential 1 MiB Sustained Write & Read (with live speed curve to expose SLC cache drop-off)
/// 2. Classic 4 KB .. 4 MB 11-tier Transfer Block-Size Ladder (ATTO / MyDiskTest style)
/// 3. 4 KiB Random Write & Read (QD1: MB/s, IOPS, latency)
/// 4. 4 KiB Random Write & Read (QD32 concurrent multi-worker: MB/s, IOPS, latency)
pub fn run(ctx: &EngineContext, disk: &DiskInfo, config: &TestConfig) {
    let run_id = generate_run_id();
    // Default benchmark test size: 1 GiB (or user-specified size, clamped to free space)
    let target_bytes = match compute_target_bytes(&disk.mount_point, config, 1024) {
        Ok(b) => b,
        Err(e) => {
            ctx.log(&e);
            ctx.finish(Verdict::Failed { error: e });
            return;
        }
    };

    let workspace = match TempWorkspace::create(&disk.mount_point, run_id, config.auto_cleanup) {
        Ok(w) => w,
        Err(e) => {
            let msg = format!("无法创建临时测试目录: {}", e);
            ctx.log(&msg);
            ctx.finish(Verdict::Failed { error: msg });
            return;
        }
    };

    let mut metrics = BenchmarkMetrics::default();
    metrics.block_ladder = LADDER_TIERS
        .iter()
        .map(|&(bytes, label, _)| BlockSizeBenchRow {
            block_bytes: bytes,
            label: label.to_string(),
            write_mb_s: 0.0,
            read_mb_s: 0.0,
            tested: false,
        })
        .collect();

    ctx.update(|s| {
        s.target_bytes = target_bytes;
        s.benchmark = metrics.clone();
        s.phase_label = "阶段 1/6：顺序 1MB 持续写入测速（检测 SLC 缓外掉速）...".to_string();
    });
    ctx.log(format!(
        "开始全项读写基准测试 — 持续测速区 {} + 4KB~4MB 十一档梯级 + 4K 随机 QD1/QD32",
        format_bytes(target_bytes)
    ));

    let seq_path = workspace.dir.join("bench_seq.bin");

    // ---- 1. Sequential 1 MiB Sustained Write (0% -> 20%) ----
    let mut buf1m = AlignedBuffer::new(SEQ_BLOCK);
    fill_buffer(&mut buf1m, run_id, 0);

    let mut f = match open_direct_with_retry(|| DirectFile::create_rw(&seq_path)) {
        Ok(f) => f,
        Err(e) => {
            ctx.finish(Verdict::Failed {
                error: format!("创建测速文件失败: {}", e),
            });
            return;
        }
    };
    ctx.update(|s| s.direct_io_active = f.unbuffered_active);

    let mut written = 0u64;
    let mut min_w = f64::MAX;
    let mut max_w = 0.0f64;
    let t_start = Instant::now();
    let mut last_sample = Instant::now();

    while written < target_bytes {
        if ctx.is_cancelled() {
            drop(f);
            workspace.cleanup_now();
            ctx.finish(Verdict::Cancelled {
                summary: "速度测试已取消。".to_string(),
            });
            return;
        }
        let t0 = Instant::now();
        if let Err(e) = f.write_all_aligned(&buf1m) {
            ctx.finish(Verdict::Failed {
                error: format!("顺序写入测试失败: {}", e),
            });
            return;
        }
        let dt = t0.elapsed().as_secs_f64().max(1e-6);
        let mb_s = (SEQ_BLOCK as f64 / (1024.0 * 1024.0)) / dt;
        min_w = min_w.min(mb_s);
        max_w = max_w.max(mb_s);
        written += SEQ_BLOCK as u64;

        let emit = last_sample.elapsed().as_millis() >= 80 || written >= target_bytes;
        if emit {
            last_sample = Instant::now();
        }
        let avg = (written as f64 / (1024.0 * 1024.0)) / t_start.elapsed().as_secs_f64().max(1e-6);
        ctx.update(|s| {
            s.bytes_written = written;
            s.current_speed_mb_s = mb_s;
            s.avg_write_mb_s = avg;
            s.progress = 0.20 * (written as f32 / target_bytes as f32);
            if emit {
                s.write_curve.push(SpeedSample {
                    x: written as f64 / (1024.0 * 1024.0 * 1024.0),
                    mb_per_sec: mb_s,
                });
            }
        });
    }
    let _ = f.flush_to_media();
    let seq_w_secs = t_start.elapsed().as_secs_f64().max(1e-6);
    metrics.seq_write_mb_s = (written as f64 / (1024.0 * 1024.0)) / seq_w_secs;
    metrics.seq_write_min_mb_s = if min_w < f64::MAX { min_w } else { 0.0 };
    metrics.seq_write_max_mb_s = max_w;
    drop(f);

    ctx.log(format!(
        "顺序 1MB 持续写入完成：平均 {:.2} MB/s（最低 {:.2} / 最高 {:.2} MB/s）",
        metrics.seq_write_mb_s, metrics.seq_write_min_mb_s, metrics.seq_write_max_mb_s
    ));
    ctx.update(|s| {
        s.benchmark = metrics.clone();
        s.phase_label = "阶段 2/6：顺序 1MB 无缓冲持续读取测速...".to_string();
    });

    // ---- 2. Sequential 1 MiB Sustained Read (20% -> 40%) ----
    let mut rf = match open_direct_with_retry(|| DirectFile::open_read(&seq_path)) {
        Ok(f) => f,
        Err(e) => {
            ctx.finish(Verdict::Failed {
                error: format!("打开测速文件读取失败: {}", e),
            });
            return;
        }
    };
    let mut read_bytes = 0u64;
    let mut min_r = f64::MAX;
    let mut max_r = 0.0f64;
    let t_start = Instant::now();
    let mut last_sample = Instant::now();

    while read_bytes < target_bytes {
        if ctx.is_cancelled() {
            drop(rf);
            workspace.cleanup_now();
            ctx.finish(Verdict::Cancelled {
                summary: "速度测试已取消。".to_string(),
            });
            return;
        }
        let t0 = Instant::now();
        if let Err(e) = rf.read_exact_aligned(&mut buf1m) {
            ctx.finish(Verdict::Failed {
                error: format!("顺序读取测试失败: {}", e),
            });
            return;
        }
        let dt = t0.elapsed().as_secs_f64().max(1e-6);
        let mb_s = (SEQ_BLOCK as f64 / (1024.0 * 1024.0)) / dt;
        min_r = min_r.min(mb_s);
        max_r = max_r.max(mb_s);
        read_bytes += SEQ_BLOCK as u64;

        let emit = last_sample.elapsed().as_millis() >= 80 || read_bytes >= target_bytes;
        if emit {
            last_sample = Instant::now();
        }
        let avg =
            (read_bytes as f64 / (1024.0 * 1024.0)) / t_start.elapsed().as_secs_f64().max(1e-6);
        ctx.update(|s| {
            s.bytes_verified = read_bytes;
            s.current_speed_mb_s = mb_s;
            s.avg_read_mb_s = avg;
            s.progress = 0.20 + 0.20 * (read_bytes as f32 / target_bytes as f32);
            if emit {
                s.read_curve.push(SpeedSample {
                    x: read_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
                    mb_per_sec: mb_s,
                });
            }
        });
    }
    let seq_r_secs = t_start.elapsed().as_secs_f64().max(1e-6);
    metrics.seq_read_mb_s = (read_bytes as f64 / (1024.0 * 1024.0)) / seq_r_secs;
    metrics.seq_read_min_mb_s = if min_r < f64::MAX { min_r } else { 0.0 };
    metrics.seq_read_max_mb_s = max_r;
    drop(rf);

    ctx.log(format!(
        "顺序 1MB 持续读取完成：平均 {:.2} MB/s（最低 {:.2} / 最高 {:.2} MB/s）",
        metrics.seq_read_mb_s, metrics.seq_read_min_mb_s, metrics.seq_read_max_mb_s
    ));
    ctx.update(|s| {
        s.benchmark = metrics.clone();
    });

    // ---- 3. Classic 4 KB .. 4 MB 11-Tier Block-Size Ladder (40% -> 72%) ----
    // Keep ONE unbuffered RW handle open across all 11 tiers so Windows Defender / Search
    // can never lock the file between close & reopen!
    let ladder_path = workspace.dir.join("bench_ladder.bin");
    match open_direct_with_retry(|| DirectFile::create_rw(&ladder_path)) {
        Ok(mut lf) => {
            let tier_count = LADDER_TIERS.len();
            let mut big_buf = AlignedBuffer::new(4 * 1024 * 1024);
            fill_buffer(&mut big_buf, run_id ^ 0xA770, 0);

            for (idx, &(block_bytes, label, default_cap)) in LADDER_TIERS.iter().enumerate() {
                if ctx.is_cancelled() {
                    drop(lf);
                    workspace.cleanup_now();
                    ctx.finish(Verdict::Cancelled {
                        summary: "速度测试已取消。".to_string(),
                    });
                    return;
                }

                let tier_cap = target_bytes
                    .min(default_cap)
                    .max(block_bytes as u64);
                let max_ops = (tier_cap / block_bytes as u64).max(1);
                let base_progress = 0.40 + 0.32 * (idx as f32 / tier_count as f32);
                let slice = &big_buf.as_slice()[..block_bytes];

                ctx.update(|s| {
                    s.phase_label = format!(
                        "阶段 3/6：多档位数据包梯级测速 ({}/{}) — {} 写入...",
                        idx + 1,
                        tier_count,
                        label
                    );
                    s.progress = base_progress;
                });

                // Write pass
                let mut w_ops = 0u64;
                let mut w_err: Option<String> = None;
                let _ = lf.seek_to(0);
                let tw = Instant::now();
                let mut last_ui = Instant::now();
                while w_ops < max_ops && (w_ops < 4 || tw.elapsed().as_secs_f64() < 1.5) {
                    if ctx.is_cancelled() {
                        drop(lf);
                        workspace.cleanup_now();
                        ctx.finish(Verdict::Cancelled {
                            summary: "速度测试已取消。".to_string(),
                        });
                        return;
                    }
                    if let Err(e) = lf.write_all_aligned(slice) {
                        w_err = Some(e.to_string());
                        break;
                    }
                    w_ops += 1;
                    if last_ui.elapsed().as_millis() >= 120 {
                        last_ui = Instant::now();
                        let cur_mb_s = (w_ops as f64 * block_bytes as f64 / (1024.0 * 1024.0))
                            / tw.elapsed().as_secs_f64().max(1e-6);
                        ctx.update(|s| {
                            s.current_speed_mb_s = cur_mb_s;
                        });
                    }
                }
                let _ = lf.flush_to_media();
                let w_secs = tw.elapsed().as_secs_f64().max(1e-6);
                let w_mb_s = if w_ops > 0 {
                    (w_ops as f64 * block_bytes as f64 / (1024.0 * 1024.0)) / w_secs
                } else {
                    0.0
                };
                if let Some(e) = w_err {
                    ctx.log(format!("⚠️ 梯级 {} 写入提前结束: {}", label, e));
                }

                // Read pass (reads back the exact number of written blocks from offset 0 via Direct I/O)
                ctx.update(|s| {
                    s.phase_label = format!(
                        "阶段 3/6：多档位数据包梯级测速 ({}/{}) — {} 读取...",
                        idx + 1,
                        tier_count,
                        label
                    );
                    s.progress = base_progress + (0.16 / tier_count as f32);
                });

                let mut r_ops = 0u64;
                let mut r_err: Option<String> = None;
                let target_r_ops = w_ops.max(1);
                let _ = lf.seek_to(0);
                let mut r_slice_buf = AlignedBuffer::new(block_bytes);
                let tr = Instant::now();
                let mut last_ui = Instant::now();
                while r_ops < target_r_ops && (r_ops < 4 || tr.elapsed().as_secs_f64() < 1.5) {
                    if ctx.is_cancelled() {
                        drop(lf);
                        workspace.cleanup_now();
                        ctx.finish(Verdict::Cancelled {
                            summary: "速度测试已取消。".to_string(),
                        });
                        return;
                    }
                    if let Err(e) = lf.read_exact_aligned(&mut r_slice_buf) {
                        r_err = Some(e.to_string());
                        break;
                    }
                    r_ops += 1;
                    if last_ui.elapsed().as_millis() >= 120 {
                        last_ui = Instant::now();
                        let cur_mb_s = (r_ops as f64 * block_bytes as f64 / (1024.0 * 1024.0))
                            / tr.elapsed().as_secs_f64().max(1e-6);
                        ctx.update(|s| {
                            s.current_speed_mb_s = cur_mb_s;
                        });
                    }
                }
                let r_secs = tr.elapsed().as_secs_f64().max(1e-6);
                let r_mb_s = if r_ops > 0 {
                    (r_ops as f64 * block_bytes as f64 / (1024.0 * 1024.0)) / r_secs
                } else {
                    0.0
                };
                if let Some(e) = r_err {
                    ctx.log(format!("⚠️ 梯级 {} 读取提前结束: {}", label, e));
                }

                metrics.block_ladder[idx].write_mb_s = w_mb_s;
                metrics.block_ladder[idx].read_mb_s = r_mb_s;
                metrics.block_ladder[idx].tested = true;

                if block_bytes == 64 * KIB {
                    metrics.block64k_write_mb_s = w_mb_s;
                    metrics.block64k_read_mb_s = r_mb_s;
                }

                ctx.update(|s| {
                    s.benchmark = metrics.clone();
                    s.current_speed_mb_s = r_mb_s.max(w_mb_s);
                    s.progress = 0.40 + 0.32 * ((idx + 1) as f32 / tier_count as f32);
                });
            }
            drop(lf);
            let _ = std::fs::remove_file(&ladder_path);

            ctx.log(format!(
                "4KB~4MB 十一档梯级测速完成：4KB 写 {}/读 {} | 64KB 写 {}/读 {} | 4MB 写 {}/读 {}",
                format_speed(metrics.block_ladder[0].write_mb_s),
                format_speed(metrics.block_ladder[0].read_mb_s),
                format_speed(metrics.block64k_write_mb_s),
                format_speed(metrics.block64k_read_mb_s),
                format_speed(metrics.block_ladder.last().map(|r| r.write_mb_s).unwrap_or(0.0)),
                format_speed(metrics.block_ladder.last().map(|r| r.read_mb_s).unwrap_or(0.0)),
            ));
        }
        Err(e) => {
            ctx.log(format!("⚠️ 无法创建梯级测速文件，跳过多档位梯级测试: {}", e));
        }
    }

    // ---- 4. 4 KiB Random Write & Read (QD1) (72% -> 86%) ----
    let max_4k_slots = (target_bytes / RAND_BLOCK as u64).max(1);
    let mut buf4k = AlignedBuffer::new(RAND_BLOCK);
    fill_buffer(&mut buf4k, run_id ^ 0x4096, 0);
    let mut rng = run_id | 1;
    let mut next_offset = || -> u64 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        (rng % max_4k_slots) * (RAND_BLOCK as u64)
    };

    ctx.update(|s| {
        s.benchmark = metrics.clone();
        s.phase_label = "阶段 4/6：4K 随机写入测试 (QD1 单队列)...".to_string();
        s.progress = 0.72;
    });
    match open_direct_with_retry(|| DirectFile::open_rw(&seq_path)) {
        Ok(mut f4k) => {
            let mut ops = 0u64;
            let t0 = Instant::now();
            let mut last_ui = Instant::now();
            while ops < 2048 && (ops < 16 || t0.elapsed().as_secs_f64() < 3.5) {
                if ctx.is_cancelled() {
                    drop(f4k);
                    workspace.cleanup_now();
                    ctx.finish(Verdict::Cancelled {
                        summary: "速度测试已取消。".to_string(),
                    });
                    return;
                }
                let off = next_offset();
                if let Err(e) = f4k.write_at(off, &buf4k) {
                    ctx.log(format!("⚠️ 4K 随机写 (QD1) 中断: {}", e));
                    break;
                }
                ops += 1;
                if last_ui.elapsed().as_millis() >= 150 {
                    last_ui = Instant::now();
                    let secs = t0.elapsed().as_secs_f64().max(1e-6);
                    let mb_s = (ops as f64 * 4.0 / 1024.0) / secs;
                    let frac = (secs / 3.5).min(ops as f64 / 2048.0).min(1.0) as f32;
                    ctx.update(|s| {
                        s.current_speed_mb_s = mb_s;
                        s.progress = 0.72 + 0.07 * frac;
                    });
                }
            }
            let _ = f4k.flush_to_media();
            let secs = t0.elapsed().as_secs_f64().max(1e-6);
            metrics.rand4k_write_iops = ops as f64 / secs;
            metrics.rand4k_write_mb_s = (ops as f64 * 4.0 / 1024.0) / secs;
            metrics.rand4k_write_lat_ms = if ops > 0 {
                (secs * 1000.0) / ops as f64
            } else {
                0.0
            };

            // Reuse the same unbuffered handle for 4K Random Read (QD1) so Windows AV never locks it!
            ctx.update(|s| {
                s.benchmark = metrics.clone();
                s.phase_label = "阶段 5/6：4K 随机读取测试 (QD1 单队列)...".to_string();
                s.progress = 0.79;
            });
            let mut r_ops = 0u64;
            let tr = Instant::now();
            let mut last_ui = Instant::now();
            while r_ops < 4096 && (r_ops < 32 || tr.elapsed().as_secs_f64() < 3.5) {
                if ctx.is_cancelled() {
                    drop(f4k);
                    workspace.cleanup_now();
                    ctx.finish(Verdict::Cancelled {
                        summary: "速度测试已取消。".to_string(),
                    });
                    return;
                }
                let off = next_offset();
                if let Err(e) = f4k.read_at(off, &mut buf4k) {
                    ctx.log(format!("⚠️ 4K 随机读 (QD1) 中断: {}", e));
                    break;
                }
                r_ops += 1;
                if last_ui.elapsed().as_millis() >= 150 {
                    last_ui = Instant::now();
                    let secs = tr.elapsed().as_secs_f64().max(1e-6);
                    let mb_s = (r_ops as f64 * 4.0 / 1024.0) / secs;
                    let frac = (secs / 3.5).min(r_ops as f64 / 4096.0).min(1.0) as f32;
                    ctx.update(|s| {
                        s.current_speed_mb_s = mb_s;
                        s.progress = 0.79 + 0.07 * frac;
                    });
                }
            }
            let r_secs = tr.elapsed().as_secs_f64().max(1e-6);
            metrics.rand4k_read_iops = r_ops as f64 / r_secs;
            metrics.rand4k_read_mb_s = (r_ops as f64 * 4.0 / 1024.0) / r_secs;
            metrics.rand4k_read_lat_ms = if r_ops > 0 {
                (r_secs * 1000.0) / r_ops as f64
            } else {
                0.0
            };
        }
        Err(e) => {
            ctx.log(format!("⚠️ 4K 随机读写 (QD1) 打开测试文件失败: {}", e));
        }
    }

    ctx.log(format!(
        "4K 随机 (QD1) 完成：写入 {} ({:.0} IOPS, {:.2} ms) | 读取 {} ({:.0} IOPS, {:.2} ms)",
        format_speed(metrics.rand4k_write_mb_s),
        metrics.rand4k_write_iops,
        metrics.rand4k_write_lat_ms,
        format_speed(metrics.rand4k_read_mb_s),
        metrics.rand4k_read_iops,
        metrics.rand4k_read_lat_ms
    ));

    // ---- 5. 4 KiB Random Write & Read (QD32 Multi-Worker Concurrent) (86% -> 100%) ----
    ctx.update(|s| {
        s.benchmark = metrics.clone();
        s.phase_label = "阶段 6/6：4K 随机高并发测试 (QD32 写/读)...".to_string();
        s.progress = 0.86;
    });

    if let Some((w_mb, w_iops, w_lat)) =
        run_rand4k_qd32_phase(ctx, &seq_path, max_4k_slots, run_id ^ 0x3232, true, 0.86, 0.93)
    {
        metrics.rand4k_qd32_write_mb_s = w_mb;
        metrics.rand4k_qd32_write_iops = w_iops;
        metrics.rand4k_qd32_write_lat_ms = w_lat;
    }
    if ctx.is_cancelled() {
        workspace.cleanup_now();
        ctx.finish(Verdict::Cancelled {
            summary: "速度测试已取消。".to_string(),
        });
        return;
    }

    ctx.update(|s| {
        s.benchmark = metrics.clone();
        s.progress = 0.93;
    });

    if let Some((r_mb, r_iops, r_lat)) =
        run_rand4k_qd32_phase(ctx, &seq_path, max_4k_slots, run_id ^ 0x6432, false, 0.93, 0.99)
    {
        metrics.rand4k_qd32_read_mb_s = r_mb;
        metrics.rand4k_qd32_read_iops = r_iops;
        metrics.rand4k_qd32_read_lat_ms = r_lat;
    }
    if ctx.is_cancelled() {
        workspace.cleanup_now();
        ctx.finish(Verdict::Cancelled {
            summary: "速度测试已取消。".to_string(),
        });
        return;
    }

    ctx.log(format!(
        "4K 随机 (QD32) 完成：写入 {} ({:.0} IOPS, {:.2} ms) | 读取 {} ({:.0} IOPS, {:.2} ms)",
        format_speed(metrics.rand4k_qd32_write_mb_s),
        metrics.rand4k_qd32_write_iops,
        metrics.rand4k_qd32_write_lat_ms,
        format_speed(metrics.rand4k_qd32_read_mb_s),
        metrics.rand4k_qd32_read_iops,
        metrics.rand4k_qd32_read_lat_ms
    ));

    ctx.update(|s| {
        s.benchmark = metrics.clone();
        s.progress = 1.0;
        s.phase_label = "正在清理临时测速文件...".to_string();
    });
    workspace.cleanup_now();

    let summary = format!(
        "全项基准测试完成：顺序 1MB 写 {:.1} / 读 {:.1} MB/s | 64KB 写 {} / 读 {} | 4K QD1 写 {:.0} / 读 {:.0} IOPS | 4K QD32 写 {:.0} / 读 {:.0} IOPS",
        metrics.seq_write_mb_s,
        metrics.seq_read_mb_s,
        format_speed(metrics.block64k_write_mb_s),
        format_speed(metrics.block64k_read_mb_s),
        metrics.rand4k_write_iops,
        metrics.rand4k_read_iops,
        metrics.rand4k_qd32_write_iops,
        metrics.rand4k_qd32_read_iops,
    );
    ctx.finish(Verdict::BenchmarkComplete { summary });
}

/// Runs a concurrent 32-worker 4K random write or read pass over disjoint slices of `seq_path`.
fn run_rand4k_qd32_phase(
    ctx: &EngineContext,
    seq_path: &Path,
    max_4k_slots: u64,
    seed_base: u64,
    is_write: bool,
    prog_start: f32,
    prog_end: f32,
) -> Option<(f64, f64, f64)> {
    let workers = QD32_WORKERS.min((max_4k_slots / 4).max(1) as usize);
    let slots_per_worker = (max_4k_slots / workers as u64).max(1);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let total_ops = Arc::new(AtomicU64::new(0));
    let total_lat_us = Arc::new(AtomicU64::new(0));
    let active_workers = Arc::new(AtomicU64::new(0));

    let duration_secs = 2.5f64;
    let start = Instant::now();
    let mut handles = Vec::with_capacity(workers);

    for w_idx in 0..workers {
        let path = seq_path.to_path_buf();
        let stop = Arc::clone(&stop_flag);
        let ops_acc = Arc::clone(&total_ops);
        let lat_acc = Arc::clone(&total_lat_us);
        let active = Arc::clone(&active_workers);
        let cancel = Arc::clone(&ctx.cancel);
        let slot_base = (w_idx as u64) * slots_per_worker;
        let mut rng = (seed_base ^ ((w_idx as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15))) | 1;

        handles.push(std::thread::spawn(move || {
            let file_res = if is_write {
                open_direct_with_retry(|| DirectFile::open_rw(&path))
            } else {
                open_direct_with_retry(|| DirectFile::open_read(&path))
            };
            let Ok(mut f) = file_res else {
                return;
            };
            active.fetch_add(1, Ordering::Relaxed);
            let mut buf = AlignedBuffer::new(RAND_BLOCK);
            if is_write {
                fill_buffer(&mut buf, seed_base, slot_base * RAND_BLOCK as u64);
            }
            let mut local_ops = 0u64;
            while !stop.load(Ordering::Relaxed) && !cancel.load(Ordering::Relaxed) {
                rng ^= rng << 13;
                rng ^= rng >> 7;
                rng ^= rng << 17;
                let off = (slot_base + (rng % slots_per_worker)) * (RAND_BLOCK as u64);
                let t0 = Instant::now();
                let res = if is_write {
                    f.write_at(off, &buf)
                } else {
                    f.read_at(off, &mut buf)
                };
                if res.is_err() {
                    break;
                }
                let us = t0.elapsed().as_micros().max(1) as u64;
                ops_acc.fetch_add(1, Ordering::Relaxed);
                lat_acc.fetch_add(us, Ordering::Relaxed);
                local_ops += 1;
                if local_ops >= 256 && start.elapsed().as_secs_f64() >= duration_secs {
                    break;
                }
            }
            if is_write {
                let _ = f.flush_to_media();
            }
        }));
    }

    while start.elapsed().as_secs_f64() < duration_secs && !ctx.is_cancelled() {
        std::thread::sleep(Duration::from_millis(120));
        let elapsed = start.elapsed().as_secs_f64().max(1e-6);
        let ops = total_ops.load(Ordering::Relaxed);
        let mb_s = (ops as f64 * 4.0 / 1024.0) / elapsed;
        let frac = (elapsed / duration_secs).min(1.0) as f32;
        ctx.update(|s| {
            s.current_speed_mb_s = mb_s;
            s.progress = prog_start + (prog_end - prog_start) * frac;
        });
    }
    stop_flag.store(true, Ordering::Relaxed);
    for h in handles {
        let _ = h.join();
    }

    let secs = start.elapsed().as_secs_f64().max(1e-6);
    let ops = total_ops.load(Ordering::Relaxed);
    let lat_us = total_lat_us.load(Ordering::Relaxed);
    if active_workers.load(Ordering::Relaxed) == 0 || ops == 0 {
        ctx.log(format!(
            "⚠️ 4K 随机{} (QD32) 未能完成有效采样（可能设备拒绝多句柄并发）",
            if is_write { "写入" } else { "读取" }
        ));
        return None;
    }

    let iops = ops as f64 / secs;
    let mb_s = (ops as f64 * 4.0 / 1024.0) / secs;
    let avg_lat_ms = (lat_us as f64 / ops as f64) / 1000.0;
    Some((mb_s, iops, avg_lat_ms))
}

/// Retries opening a DirectFile up to 8 times with brief backoff to survive transient
/// Windows Defender / Search Indexer sharing violations right after closing a temp file.
fn open_direct_with_retry<F>(mut f: F) -> std::io::Result<DirectFile>
where
    F: FnMut() -> std::io::Result<DirectFile>,
{
    let mut last_err = None;
    for attempt in 0..8 {
        match f() {
            Ok(file) => return Ok(file),
            Err(e) => {
                last_err = Some(e);
                if attempt < 7 {
                    std::thread::sleep(Duration::from_millis(75));
                }
            }
        }
    }
    Err(last_err.unwrap_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::Other, "打开测速文件重试失败")
    }))
}

pub fn format_speed(mb_s: f64) -> String {
    if mb_s <= 0.0 {
        "0.00 MB/s".to_string()
    } else if mb_s < 0.1 {
        format!("{:.1} KB/s", mb_s * 1024.0)
    } else if mb_s < 1.0 {
        format!("{:.3} MB/s", mb_s)
    } else {
        format!("{:.2} MB/s", mb_s)
    }
}
