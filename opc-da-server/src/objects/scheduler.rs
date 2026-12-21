//! 统一推送调度器（规模化方案 §4 P0）。
//!
//! 替代旧 `publisher::spawn` 的 per-group `thread::spawn`：全局一个 [`Scheduler`]，
//! 按 `update_rate` 分桶的时间轮（1 ms tick）+ 固定 N worker 线程池。1 万组 = 1 万个
//! 轻量 [`PublishJob`]（数据），而非 1 万个 OS 线程。
//!
//! ## 线程
//!
//! - **tick 线程**（1）：1 ms 周期检查各桶 `next_tick`，到期则把该桶所有 job 派发到队列。
//! - **worker 线程**（N，默认 = 核数）：MTA 下从队列取 job，调 `publisher::enumerate_sinks`
//!   + `publisher::push_data_change` 推送 `OnDataChange`。
//!
//! 线程 daemon（进程退出强杀）。
//!
//! ## 集成
//!
//! - `bin run_server` 调 [`init`]（启动线程 + 设全局单例）。
//! - `GroupObj::new` 调 [`global`]().register（未 init 时返 `None`，register 跳过——兼容单测）。
//! - `GroupObj::Drop` 调 [`global`]().unregister。
//!
//! ## 竞态（R1）
//!
//! `unregister` 仅从 registry/bucket 移除引用；worker 手里已取出的 `Arc<PublishJob>` 引用
//! 计数保证 job 存活到推送完成（不会访问已释放内存）。

#![allow(
    clippy::significant_drop_tightening    // 锁作用域已用 block/显式 drop 限定；nursery lint 对 MutexGuard 持有期常误报
)]

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use std::cell::RefCell;
use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Variant::VARIANT;

use crate::data_source::DataSource;
use crate::objects::group::GroupInner;
use crate::objects::publisher;

/// 全局调度器（`bin run_server` 经 [`init`] 设置；进程级单例）。
static SCHEDULER: OnceLock<Arc<Scheduler>> = OnceLock::new();

/// 全局调度器句柄（未 init 返 `None`——单测/未启动环境 [`Scheduler::register`] 跳过）。
#[must_use]
pub(crate) fn global() -> Option<&'static Arc<Scheduler>> {
    SCHEDULER.get()
}

/// 启动全局调度器：创建 + 启动 tick/worker 线程 + 设单例。幂等（重复调 no-op）。
///
/// `workers` = worker 线程数（建议 = 核数）；tick 线程固定 1。单例存于 [`SCHEDULER`]，
/// 线程持各自 `Arc<Scheduler>` clone 存活；调用方无需持句柄。
pub fn init(workers: usize) {
    SCHEDULER.get_or_init(|| {
        let s = Arc::new(Scheduler::new());
        let n = workers.max(1);
        // tick 线程（1）。
        let s_tick = Arc::clone(&s);
        thread::spawn(move || tick_loop(&s_tick));
        // worker 线程（N）。
        for _ in 0..n {
            let s_w = Arc::clone(&s);
            thread::spawn(move || worker_loop(&s_w));
        }
        s
    });
}

/// 取锁；mutex poison 时返回 guard（不 panic）。同 group/publisher 模块模式。
fn locked<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// 单个组的推送任务（数据，非线程）。
///
/// `data_cp` 含 COM raw ptr，默认非 `Send`；server free-threaded（MTA），跨线程安全
///（见下 `unsafe impl`）。
pub(crate) struct PublishJob {
    /// GroupKey（`GroupObj` 构造时经全局自增分配器取的唯一 id——不能用 `h_server_group`，
    /// 它跨 ServerObj 重复：各 client 从 1 起分配，多 client 时 unregister 会误删他人 job）。
    pub(crate) key: u32,
    pub(crate) inner: Arc<Mutex<GroupInner>>,
    pub(crate) data_source: Arc<dyn DataSource>,
    /// 订阅表共享句柄（`ConnectionPoint` 的 `sinks_arc`，`cookie → GIT cookie`）。worker
    /// 经 GIT `GetInterfaceFromGlobal` 取 proxy 调 `OnDataChange`——免 STA client sink 跨线程
    /// `RPC_E_WRONG_THREAD`（0x8001010E）。详见 `publisher::typed_sinks`。
    pub(crate) data_sinks: Arc<Mutex<HashMap<u32, u32>>>,
    /// 上次向 client 推送（含 keep-alive）的时间（epoch ms）。`GroupInner::keep_alive_ms()`
    /// 非 0 且某周期无变化帧时，超过该间隔补发一次 `dwcount=0` 的 `OnDataChange`。
    last_keepalive: AtomicU64,
}

// PublishJob 字段全 Send+Sync（`u32` / `Arc<Mutex<GroupInner>>` / `Arc<dyn DataSource + Send +
// Sync>` / `Arc<Mutex<HashMap<u32, u32>>>`）——编译器自动推导 `Send + Sync`，无需 `unsafe impl`。
// 早期 GIT 重构前曾含 `IConnectionPoint` raw ptr 需手动 impl，现已改存 GIT cookie（`u32`），
// 残留的 unsafe impl + `non_send_fields_in_send_ty` allow 已删（避免误导后续审查）。

/// 全局推送调度器。
pub(crate) struct Scheduler {
    /// 按 `update_rate` 分桶（rate 离散值有限：10/50/100/250/500/1000ms…）。
    buckets: Mutex<HashMap<Duration, Bucket>>,
    /// job 派发队列（tick → worker）。MPMC：N worker 竞争消费。
    queue: JobQueue,
    /// `key(h_server_group)` → `(job, rate)`，注销时定位 bucket 用。
    registry: Mutex<HashMap<u32, (Arc<PublishJob>, Duration)>>,
}

struct Bucket {
    /// 该 rate 下所有 job（注册 push，注销 retain）。由 `Scheduler::buckets` 锁保护。
    jobs: Vec<Arc<PublishJob>>,
    /// 下次到期时间。由 `Scheduler::buckets` 锁保护。
    next_tick: Instant,
}

/// MPMC job 队列：`Mutex<VecDeque>` + `Condvar`（纯 std，无外部依赖）。
struct JobQueue {
    inner: Mutex<VecDeque<Arc<PublishJob>>>,
    notify: Condvar,
}

impl JobQueue {
    fn new() -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
            notify: Condvar::new(),
        }
    }

    fn push(&self, job: Arc<PublishJob>) {
        let mut q = locked(&self.inner);
        q.push_back(job);
        self.notify.notify_one();
    }

    fn pop(&self) -> Option<Arc<PublishJob>> {
        let mut q = locked(&self.inner);
        loop {
            if let Some(job) = q.pop_front() {
                return Some(job);
            }
            // 无 job：阻塞等 push 唤醒。进程退出时线程 daemon 强杀，无需 shutdown 信号。
            q = self.notify.wait(q).unwrap_or_else(PoisonError::into_inner);
        }
    }
}

impl Scheduler {
    pub(crate) fn new() -> Self {
        Self {
            buckets: Mutex::new(HashMap::new()),
            queue: JobQueue::new(),
            registry: Mutex::new(HashMap::new()),
        }
    }

    /// 注册一个组的推送任务（`GroupObj::new` 调）。`key` 必须进程内唯一（`GroupObj` 经
    /// 全局自增分配——`h_server_group` 跨 ServerObj 重复，不可作 key）。
    pub(crate) fn register(
        &self,
        key: u32,
        inner: Arc<Mutex<GroupInner>>,
        data_source: Arc<dyn DataSource>,
        data_sinks: Arc<Mutex<HashMap<u32, u32>>>,
        rate_ms: u32,
    ) {
        let rate = Duration::from_millis(u64::from(rate_ms.max(1)));
        let job = Arc::new(PublishJob {
            key,
            inner,
            data_source,
            data_sinks,
            last_keepalive: AtomicU64::new(now_ms()),
        });
        // 锁顺序固定 registry → buckets，且两把锁覆盖整个注册过程：若先放 registry 再取
        // buckets，并发的 unregister/set_rate 会在此间隙看不到新 job 或把它留在旧桶，
        // 成为 registry 不再认识的幽灵 job（永不注销、持续被 tick 派发）。
        let mut registry = locked(&self.registry);
        registry.insert(key, (Arc::clone(&job), rate));
        let mut buckets = locked(&self.buckets);
        let bucket = buckets.entry(rate).or_insert_with(|| Bucket {
            jobs: Vec::new(),
            next_tick: Instant::now() + rate,
        });
        bucket.jobs.push(job);
    }

    /// 注销一个组的推送任务（`GroupObj::Drop` 调）。key 不存在则 no-op（幂等）。
    pub(crate) fn unregister(&self, key: u32) {
        // 持 registry 锁期间完成 buckets 清理（锁序 registry → buckets），与 register/set_rate
        // 互斥，避免清桶与移桶交错留下幽灵 job。
        let mut registry = locked(&self.registry);
        if let Some((_, rate)) = registry.remove(&key) {
            let mut buckets = locked(&self.buckets);
            if let Some(bucket) = buckets.get_mut(&rate) {
                bucket.jobs.retain(|j| j.key != key);
            }
        }
    }

    /// group 的 `update_rate` 变更后（`IOPCGroupStateMgt::SetState`）把 job 移到新桶。
    ///
    /// 只改 `GroupInner::update_rate` 不会移动时间轮——旧实现因此"运行期改周期无效"。
    /// key 不存在（已注销）或周期未变时 no-op。
    pub(crate) fn set_rate(&self, key: u32, rate_ms: u32) {
        let new_rate = Duration::from_millis(u64::from(rate_ms.max(1)));
        // 与 register/unregister 同锁序（registry → buckets），且 registry 锁覆盖移桶全过程：
        // 若中途释放 registry，并发 set_rate/unregister 会按旧 rate 找不到 job，移桶操作随后
        // 又把 job 推进旧桶，留下幽灵副本。
        let mut registry = locked(&self.registry);
        let Some((job, prev_rate)) = registry.get_mut(&key) else {
            return;
        };
        if *prev_rate == new_rate {
            return;
        }
        let job = Arc::clone(job);
        let prev = *prev_rate;
        *prev_rate = new_rate;
        let mut buckets = locked(&self.buckets);
        if let Some(bucket) = buckets.get_mut(&prev) {
            bucket.jobs.retain(|j| j.key != key);
        }
        let bucket = buckets.entry(new_rate).or_insert_with(|| Bucket {
            jobs: Vec::new(),
            next_tick: Instant::now() + new_rate,
        });
        bucket.jobs.push(job);
    }

    /// 注册表当前 job 数（测试/观测用）。
    #[cfg(test)]
    pub(crate) fn registered_count(&self) -> usize {
        locked(&self.registry).len()
    }

    /// 某 key 当前注册的推送周期（测试用；`None` = 未注册）。
    #[cfg(test)]
    pub(crate) fn registered_rate(&self, key: u32) -> Option<Duration> {
        locked(&self.registry).get(&key).map(|(_, rate)| *rate)
    }
}

/// 当前时间（epoch ms）。keep-alive 判期用。
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(0))
}

/// tick 主循环（独立线程）：1 ms 周期派发到期桶的 job 到队列。
fn tick_loop(s: &Scheduler) {
    // tick 线程当前不调 COM（只派发），加入 MTA 保险（未来若 tick 读 COM 状态）。
    // SAFETY: CoIncrementMTAUsage 幂等，让线程加入 MTA；返回 handle 忽略（线程生命周期内常驻）。
    let _ = unsafe { CoIncrementMTAUsage() };
    loop {
        tick_once(s);
        thread::sleep(Duration::from_millis(1));
    }
}

/// 单次 tick：检查所有桶，到期则派发。
fn tick_once(s: &Scheduler) {
    let now = Instant::now();
    // buckets 锁内收集到期 job（推进 next_tick + clone Arc）；锁释放后再 push 队列，
    // 避免 buckets 锁与 queue 锁嵌套（clippy significant_drop_tightening）。
    let due: Vec<Arc<PublishJob>> = {
        let mut buckets = locked(&s.buckets);
        let mut due = Vec::new();
        for (rate, bucket) in buckets.iter_mut() {
            if now < bucket.next_tick {
                continue;
            }
            // 对齐 now+rate（非 +=rate）：系统卡顿积累后 += 会让桶持续到期触发 catch-up 风暴；
            // 对齐丢弃历史滞后，无滞后时与 += 等价。
            bucket.next_tick = now + *rate;
            for job in &bucket.jobs {
                due.push(Arc::clone(job));
            }
        }
        due
    };
    for job in due {
        s.queue.push(job);
    }
}

/// worker 主循环（N 个线程）：MTA 下从队列取 job 推送。
fn worker_loop(s: &Scheduler) {
    // worker 调 COM sink（OnDataChange），必须 MTA。
    // SAFETY: CoIncrementMTAUsage 幂等，让 worker 线程加入 MTA；返回 handle 忽略。
    let _ = unsafe { CoIncrementMTAUsage() };
    while let Some(job) = s.queue.pop() {
        push_one(&job);
    }
}

thread_local! {
    static PUSH_BUF: RefCell<PushBuf> = RefCell::new(PushBuf::default());
}

#[derive(Default)]
struct PushBuf {
    hc: Vec<u32>,
    v: Vec<VARIANT>,
    q: Vec<u16>,
    ts: Vec<FILETIME>,
}

/// 推送单个 job（worker 线程调）：取 sink 快照 → 锁内 read + deadband 过滤 + 更新
/// `last_pushed` + 收集变化帧（复用 [`PUSH_BUF`]）→ 锁外 push `OnDataChange`。
fn push_one(job: &PublishJob) {
    let sinks = publisher::typed_sinks(&job.data_sinks);
    let sink_count = sinks.len();
    if sinks.is_empty() {
        // 无 sink：仍记一条（区分"scheduler tick 没跑"vs"无订阅者"）。
        tracing::debug!(
            method = "push_one",
            group_key = job.key,
            sinks = 0,
            changed = 0
        );
        return;
    }
    PUSH_BUF.with(|cell| {
        let mut buf = cell.borrow_mut();
        buf.hc.clear();
        buf.v.clear();
        buf.q.clear();
        buf.ts.clear();
        // 注：read 在持 job.inner 锁内执行（与 group 模块::Read 的「锁外 read」模式不同）。当前
        // GeneratedDataSource::read 是纯计算无 IO，可接受；若未来接入协议网关 DataSource（Modbus/
        // S7/UA，含网络 IO），需改为锁内取 (item_id, deadband, last_pushed) 快照、锁外 read +
        // should_push、再锁内更新 last_pushed，避免长持锁阻塞同 group 的 sync Read / Refresh2。
        let (h_group, keep_alive_ms) = {
            let mut g = locked(&job.inner);
            // OPC DA 规范：非活动组 / 回调被 SetEnable(FALSE) 关闭时不产生 data-change 回调
            //（`AddGroup(bActive=false)` / `SetState(active=false)` 后必须停推，旧实现漏了这道门）。
            if !g.is_active() || !g.is_enabled() {
                tracing::debug!(
                    method = "push_one",
                    group_key = job.key,
                    active = g.is_active(),
                    enabled = g.is_enabled()
                );
                return;
            }
            let deadband = g.percent_deadband;
            let h_group = g.h_client_group;
            let keep_alive_ms = g.keep_alive_ms();
            for entry in g.items.values_mut() {
                if !entry.active {
                    continue;
                }
                // per-item 采样率（IOPCItemSamplingMgt）：未到期的 tick 跳过该 item。
                if let Some(rate_ms) = entry.sampling_rate_ms {
                    let due = entry.last_eval.is_none_or(|t| {
                        t.elapsed() >= Duration::from_millis(u64::from(rate_ms.max(1)))
                    });
                    if !due {
                        continue;
                    }
                    entry.last_eval = Some(Instant::now());
                }
                let (val, qual, t) = job.data_source.read(&entry.item_id);
                let nv = crate::data_source::normalize_variant(&val);
                let range = job.data_source.item_range(&entry.item_id);
                // per-item deadband（IOPCItemDeadbandMgt）优先于 group 的百分比。
                let item_deadband = entry.deadband.unwrap_or(deadband);
                if crate::data_source::should_push(
                    entry.last_pushed,
                    nv,
                    qual,
                    item_deadband,
                    range,
                ) {
                    entry.last_pushed = Some(crate::data_source::PushState {
                        value: nv.unwrap_or(0.0),
                        quality: qual,
                    });
                    buf.hc.push(entry.h_client);
                    buf.v.push(val);
                    buf.q.push(qual);
                    buf.ts.push(t);
                }
            }
            (h_group, keep_alive_ms)
        };
        if !buf.hc.is_empty() {
            publisher::push_data_change(&sinks, h_group, &buf.hc, &buf.v, &buf.q, &buf.ts, 0);
            job.last_keepalive.store(now_ms(), Ordering::Relaxed);
        } else if keep_alive_ms > 0 {
            // 本周期无变化帧：`SetKeepAlive` 已设间隔且已超时 → 补发 `dwcount=0` 的
            // OnDataChange。client 的 sink 对 dwcount=0 也会 stamp 存活时间戳，据此判定链路存活。
            let now = now_ms();
            if now.saturating_sub(job.last_keepalive.load(Ordering::Relaxed))
                >= u64::from(keep_alive_ms)
            {
                job.last_keepalive.store(now, Ordering::Relaxed);
                publisher::push_data_change(&sinks, h_group, &[], &[], &[], &[], 0);
                tracing::debug!(
                    method = "push_one",
                    group_key = job.key,
                    keep_alive_ms,
                    "keep-alive sent"
                );
            }
        }
        // 诊断：每 tick 每 job 一条——group_key 标识哪个 group、sinks=订阅者数、changed=过滤后
        // 实际推送的 item 数。group_key 跨 client 重复时（设计缺陷）此处会暴露。
        tracing::debug!(
            method = "push_one",
            group_key = job.key,
            sinks = sink_count,
            changed = buf.hc.len(),
        );
    });
}
