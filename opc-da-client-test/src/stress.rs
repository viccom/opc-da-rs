//! 压测：M 并发 client 订阅 GeneratedDataSource server + 指标采集。
//!
//! 详见 `docs/superpowers/specs/2026-08-03-opc-da-client-test-e2e-design.md` §8/§9。
//! v1 矩阵（deadband=0）；v2 deadband 需 client subscribe 暴露 deadband 参数（后续）。
//!
//! 大规模测试要点：
//! - 全量 browse 只做一次（主线程），tag 列表按 client 分片共享——避免 N client × 全量
//!   browse 的 O(N×tags) 开销把压测时间耗在枚举上。
//! - 每 client 独立 [`OpcDaClient`]（独立 COM worker 线程 + 连接），订阅互不重叠的分片。
//! - 周期采样 server/client 的 handles + RSS 形成时间序列；结束时对比首末样本判泄漏。
//! - 消费 `SubscriptionHandle::errors`（订阅级错误不再静默）；结束后打印 server 日志中的
//!   ERROR/WARN/panic 行（`ServerChild` 已把 stderr 落盘）。
#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::duration_suboptimal_units
)]

use std::path::Path;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Context, Result};
use opc_da_client::{ComConnector, OpcDaClient, OpcProvider};

use crate::server_proc::{ServerChild, read_server_metrics, server_exe_path};

static PROG_ID: LazyLock<String> = LazyLock::new(|| {
    std::env::var("OPC_DA_SERVER_PROGID").unwrap_or_else(|_| "opc-da-rs.Server.1".into())
});

/// stress CLI 参数。
pub struct StressOpts {
    pub clients: usize,
    pub items_per_group: usize,
    pub rate: u32,
    pub duration: Duration,
    pub plants: usize,
    pub lines: usize,
    pub sensors: usize,
    /// 指标采样间隔（秒）。
    pub sample_secs: u64,
}

impl Default for StressOpts {
    fn default() -> Self {
        Self {
            clients: 10,
            items_per_group: 100,
            rate: 500,
            duration: Duration::from_secs(60),
            plants: 10,
            lines: 10,
            sensors: 1000,
            sample_secs: 10,
        }
    }
}

/// 手写解析 `--key value` 参数。
pub fn parse_opts(args: &[String]) -> StressOpts {
    let mut o = StressOpts::default();
    let mut i = 0;
    while i < args.len() {
        let (k, v) = (args[i].as_str(), args.get(i + 1).map(String::as_str));
        let consumed = match (k, v) {
            ("--clients", Some(v)) => {
                o.clients = v.parse().unwrap_or(o.clients);
                true
            }
            ("--items-per-group", Some(v)) => {
                o.items_per_group = v.parse().unwrap_or(o.items_per_group);
                true
            }
            ("--rate", Some(v)) => {
                o.rate = v.parse().unwrap_or(o.rate);
                true
            }
            ("--duration", Some(v)) => {
                o.duration = Duration::from_secs(v.parse().unwrap_or(60));
                true
            }
            ("--plants", Some(v)) => {
                o.plants = v.parse().unwrap_or(o.plants);
                true
            }
            ("--lines", Some(v)) => {
                o.lines = v.parse().unwrap_or(o.lines);
                true
            }
            ("--sensors", Some(v)) => {
                o.sensors = v.parse().unwrap_or(o.sensors);
                true
            }
            ("--sample-secs", Some(v)) => {
                o.sample_secs = v.parse().unwrap_or(o.sample_secs).max(1);
                true
            }
            _ => false,
        };
        i += if consumed { 2 } else { 1 };
    }
    o
}

/// 单 client 结果。
struct ClientStat {
    idx: usize,
    items: usize,
    frames: u64,
    errors: u64,
    first_error: Option<String>,
}

/// stress 入口。
pub async fn run_stress(opts: &StressOpts) -> Result<()> {
    println!(
        "=== stress: {} clients × {} items, rate={}ms, {}s | generated {}x{}x{} ===",
        opts.clients,
        opts.items_per_group,
        opts.rate,
        opts.duration.as_secs(),
        opts.plants,
        opts.lines,
        opts.sensors,
    );

    let server = ServerChild::spawn(
        &server_exe_path(),
        "generated",
        opts.plants,
        opts.lines,
        opts.sensors,
    )?;
    tokio::time::sleep(Duration::from_secs(1)).await; // COM 注册缓冲。

    // 全量 browse 一次，所有 client 共享（分片订阅）。
    let all_tags = browse_all(&PROG_ID).await?;
    println!(
        "browsed {} tags (server leaves), log: {}",
        all_tags.len(),
        server.log_path().display()
    );
    let wanted = opts.clients.saturating_mul(opts.items_per_group);
    if wanted > all_tags.len() {
        println!(
            "WARN: clients×items={wanted} > leaves={}，将循环复用 tag（订阅项有重叠）",
            all_tags.len()
        );
    }
    let all_tags = Arc::new(all_tags);

    let stop = Arc::new(AtomicBool::new(false));
    let total_frames = Arc::new(AtomicU64::new(0));
    let total_errors = Arc::new(AtomicU64::new(0));

    let mut handles = Vec::with_capacity(opts.clients);
    for idx in 0..opts.clients {
        let items = slice_for(&all_tags, idx, opts.items_per_group);
        let (stop, total_frames, total_errors) =
            (stop.clone(), total_frames.clone(), total_errors.clone());
        let rate = opts.rate;
        handles.push(tokio::spawn(async move {
            client_worker(idx, items, rate, stop, total_frames, total_errors).await
        }));
    }

    // 周期采样 server + client 进程指标，形成时间序列（判长时泄漏）。
    let server_pid = server.pid();
    let client_pid = std::process::id();
    let mut samples: Vec<Sample> = Vec::new();
    let mut elapsed = Duration::ZERO;
    let sample_secs = opts.sample_secs.max(1);
    while elapsed < opts.duration {
        let chunk = Duration::from_secs(sample_secs).min(opts.duration.saturating_sub(elapsed));
        tokio::time::sleep(chunk).await;
        elapsed += chunk;
        let (s_handles, s_rss) = read_server_metrics(server_pid).unwrap_or((0, 0));
        let (c_handles, c_rss) = read_server_metrics(client_pid).unwrap_or((0, 0));
        let s = Sample {
            secs: elapsed.as_secs(),
            server_handles: s_handles,
            server_rss: s_rss,
            client_handles: c_handles,
            client_rss: c_rss,
        };
        println!(
            "[{:>4}s] frames={} errors={} | server handles={} RSS={:.1} MB | client handles={} RSS={:.1} MB",
            s.secs,
            total_frames.load(Ordering::Relaxed),
            total_errors.load(Ordering::Relaxed),
            s.server_handles,
            s.server_rss as f64 / 1_048_576.0,
            s.client_handles,
            s.client_rss as f64 / 1_048_576.0,
        );
        samples.push(s);
    }
    stop.store(true, Ordering::Relaxed);

    let mut stats = Vec::new();
    let mut failures = 0u32;
    for h in handles {
        match h.await {
            Ok(Ok(stat)) => stats.push(stat),
            Ok(Err(e)) => {
                failures += 1;
                println!("client worker failed: {e:#}");
            }
            Err(e) => {
                failures += 1;
                println!("client task join error: {e}");
            }
        }
    }

    print_summary(opts, &stats, failures, &samples, server_pid, client_pid);
    report_server_log(server.log_path());
    Ok(())
}

/// 一个采样点。
struct Sample {
    secs: u64,
    server_handles: u32,
    server_rss: usize,
    client_handles: u32,
    client_rss: usize,
}

/// 主线程全量 browse（一次），返回 leaf 列表。
async fn browse_all(prog_id: &str) -> Result<Vec<String>> {
    let client = OpcDaClient::new(ComConnector::new("localhost"))?;
    let progress = Arc::new(AtomicUsize::new(0));
    let sink: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let tags = client
        .browse_tags(prog_id, 1_000_000, progress, sink, 0, 0)
        .await
        .context("browse_tags")?;
    Ok(tags)
}

/// 按 client 序号取分片；超出 leaves 时从头循环（重叠并已在调用方告警）。
fn slice_for(all: &[String], idx: usize, count: usize) -> Vec<String> {
    let len = all.len().max(1);
    let start = (idx.saturating_mul(count)) % len;
    if start + count <= all.len() {
        all[start..start + count].to_vec()
    } else {
        all.iter()
            .cycle()
            .skip(start)
            .take(count)
            .cloned()
            .collect()
    }
}

/// 单 client：订阅分片，持续消费 `rx` 与 `errors`，结束后 unsubscribe。
async fn client_worker(
    idx: usize,
    items: Vec<String>,
    rate: u32,
    stop: Arc<AtomicBool>,
    total_frames: Arc<AtomicU64>,
    total_errors: Arc<AtomicU64>,
) -> Result<ClientStat> {
    let item_count = items.len();
    let client = OpcDaClient::new(ComConnector::new("localhost"))?;
    let mut handle = client
        .subscribe(&PROG_ID, items, rate)
        .await
        .with_context(|| format!("client {idx} subscribe {item_count} items"))?;
    let mut frames = 0u64;
    let mut errors = 0u64;
    let mut first_error = None;
    while !stop.load(Ordering::Relaxed) {
        match tokio::time::timeout(Duration::from_millis(100), handle.rx.recv()).await {
            Ok(Some(_)) => {
                frames += 1;
                total_frames.fetch_add(1, Ordering::Relaxed);
            }
            Ok(None) => break, // 数据通道关闭（server 退出/回调断）
            Err(_) => {}
        }
        while let Ok(e) = handle.errors.try_recv() {
            errors += 1;
            total_errors.fetch_add(1, Ordering::Relaxed);
            if first_error.is_none() {
                first_error = Some(format!("{e}"));
            }
        }
    }
    // 显式退订，覆盖 RemoveGroup/Unadvise 清理路径（资源是否回落）。
    if let Err(e) = client.unsubscribe(handle.cookie).await
        && first_error.is_none()
    {
        first_error = Some(format!("unsubscribe: {e}"));
    }
    Ok(ClientStat {
        idx,
        items: item_count,
        frames,
        errors,
        first_error,
    })
}

/// 输出汇总 + 首末样本对比（泄漏判定）。
fn print_summary(
    opts: &StressOpts,
    stats: &[ClientStat],
    failures: u32,
    samples: &[Sample],
    server_pid: u32,
    client_pid: u32,
) {
    let secs = opts.duration.as_secs_f64().max(0.001);
    let frames: u64 = stats.iter().map(|s| s.frames).sum();
    let errors: u64 = stats.iter().map(|s| s.errors).sum();
    let min = stats.iter().map(|s| s.frames).min().unwrap_or(0);
    let max = stats.iter().map(|s| s.frames).max().unwrap_or(0);
    let avg = if stats.is_empty() {
        0.0
    } else {
        frames as f64 / stats.len() as f64
    };
    println!("\n=== stress 汇总 ===");
    println!(
        "clients: {}  items/group: {}  duration: {:.1}s",
        opts.clients, opts.items_per_group, secs,
    );
    println!("total frames: {frames}  subscription errors: {errors}  failed workers: {failures}");
    println!("frames/s: {:.0}", frames as f64 / secs);
    println!("per-client frames: min={min} max={max} avg={avg:.0}");
    if !stats.is_empty() {
        let items: usize = stats.iter().map(|s| s.items).sum();
        println!("subscribed items total: {items}");
    }
    for s in stats
        .iter()
        .filter(|s| s.errors > 0 || s.first_error.is_some())
    {
        println!(
            "  client {} items={} frames={} errors={} first_error={:?}",
            s.idx, s.items, s.frames, s.errors, s.first_error
        );
    }

    if let (Some(first), Some(last)) = (samples.first(), samples.last()) {
        let s_grow = last.server_rss.saturating_sub(first.server_rss);
        let c_grow = last.client_rss.saturating_sub(first.client_rss);
        let s_handle_grow = last.server_handles.saturating_sub(first.server_handles);
        let c_handle_grow = last.client_handles.saturating_sub(first.client_handles);
        println!(
            "server PID {server_pid}: RSS {:.1}→{:.1} MB (+{:.1} MB), handles {}→{} (+{})",
            first.server_rss as f64 / 1_048_576.0,
            last.server_rss as f64 / 1_048_576.0,
            s_grow as f64 / 1_048_576.0,
            first.server_handles,
            last.server_handles,
            s_handle_grow,
        );
        println!(
            "client PID {client_pid}: RSS {:.1}→{:.1} MB (+{:.1} MB), handles {}→{} (+{})",
            first.client_rss as f64 / 1_048_576.0,
            last.client_rss as f64 / 1_048_576.0,
            c_grow as f64 / 1_048_576.0,
            first.client_handles,
            last.client_handles,
            c_handle_grow,
        );
        // 泄漏判定：观测窗口内 RSS 增长 >20% 且 >16MB，或 handles 增长 >50。
        let s_rss_growth = s_grow as f64 / first.server_rss.max(1) as f64;
        let c_rss_growth = c_grow as f64 / first.client_rss.max(1) as f64;
        if (s_rss_growth > 0.20 && s_grow > 16 * 1_048_576) || s_handle_grow > 50 {
            println!("WARN: server 资源持续增长（疑似泄漏，见上方时间序列）");
        }
        if (c_rss_growth > 0.20 && c_grow > 16 * 1_048_576) || c_handle_grow > 50 {
            println!("WARN: client 资源持续增长（疑似泄漏，见上方时间序列）");
        }
    }
}

/// 打印 server 日志里的 ERROR/WARN/panic 行（最多 30 行）。
fn report_server_log(path: &Path) {
    let Ok(content) = std::fs::read_to_string(path) else {
        println!("server log: {} (unreadable)", path.display());
        return;
    };
    let total_lines = content.lines().count();
    let bad: Vec<&str> = content
        .lines()
        .filter(|l| {
            l.contains("ERROR")
                || l.contains(" WARN")
                || l.contains("panic")
                || l.contains("thread '")
        })
        .collect();
    println!(
        "server log: {} ({} lines, {} ERROR/WARN/panic)",
        path.display(),
        total_lines,
        bad.len()
    );
    for l in bad.iter().rev().take(30).rev() {
        println!("  {l}");
    }
}
