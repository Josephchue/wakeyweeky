//! round99（外部协同 v2）：**串行写队列** —— 与单写者 / 撤销栈天然一致（契约 `limits.serialWrites`）。
//!
//! 形态（设计 §2.1）：
//! - 一个常驻 worker 线程 + 有界通道（容量 **8**）；请求线程把闭包投进去、**同步等结果**；
//! - 队列满 → `Busy`（网关回 `429 BUSY` + `Retry-After: 1`）；
//! - 等结果超过 **15s** → `Timeout`（网关回 500 INTERNAL，并留日志）；
//! - 关停 = 放掉发送端 + join（在飞的那个 job 会跑完）。
//!
//! 为什么自己写 30 行而不是引线程池：我们要的语义只有「一次一个 + 有界 + 可关停」，
//! 候选库（rayon / crossbeam）都会多带一层调度语义，收益不如这一个文件清楚。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// 队列容量（契约 `errors.BUSY` 的「队列 > 8 就忙」）
pub const CAPACITY: usize = 8;
/// 单次写请求等结果的上限（契约 `limits.requestTimeoutMs`）
pub const WAIT_TIMEOUT: Duration = Duration::from_secs(15);

/// 投递 / 等待失败的原因（网关层映射成 429 / 500）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueError {
    /// 队列满（8 个在排）→ 429
    Busy,
    /// 等结果超时 → 500（写可能还在跑：日志里要能看出是哪一个）
    Timeout,
    /// 队列已关停（网关关了 / App 在退）→ 500
    Stopped,
    /// worker 崩了（job panic）→ 500
    Panicked,
}

type Job = Box<dyn FnOnce() + Send + 'static>;

/// 串行写队列（随网关起停；`Drop` 会 join worker）。
///
/// `tx` / `join` 放在锁里是为了能放进 `Arc<WriteQueue>` 并在 `&self` 上关停
/// （网关 handler 每个请求要拿 `&WriteQueue` 但不能长期持另一把锁 —— 否则改设置会被 15s 的写在飞时卡住）。
pub struct WriteQueue {
    tx: std::sync::Mutex<Option<SyncSender<Job>>>,
    depth: Arc<AtomicUsize>,
    join: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for WriteQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteQueue").field("depth", &self.depth()).finish()
    }
}

impl Default for WriteQueue {
    fn default() -> Self {
        Self::start()
    }
}

impl WriteQueue {
    /// 起一个 worker（线程名 `ww-api-write`，排障时一眼能认出）。
    pub fn start() -> Self {
        let (tx, rx): (SyncSender<Job>, Receiver<Job>) = sync_channel(CAPACITY);
        let depth = Arc::new(AtomicUsize::new(0));
        let d = Arc::clone(&depth);
        let join = std::thread::Builder::new()
            .name("ww-api-write".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    d.fetch_sub(1, Ordering::SeqCst);
                    job();
                }
            });
        match join {
            Ok(join) => Self {
                tx: std::sync::Mutex::new(Some(tx)),
                depth,
                join: std::sync::Mutex::new(Some(join)),
            },
            Err(e) => {
                // 起不了线程 = 网关照样能读；写请求会得到 Stopped（503 级别的失败，不静默）
                eprintln!("[api] 写队列线程启动失败：{e}");
                Self { tx: std::sync::Mutex::new(None), depth, join: std::sync::Mutex::new(None) }
            }
        }
    }

    /// 当前排队数（含正在跑的那个；只用于日志 / 测试）。
    pub fn depth(&self) -> usize {
        self.depth.load(Ordering::SeqCst)
    }

    /// 投递一个 job 并等结果。
    pub fn submit<T, F>(&self, timeout: Duration, job: F) -> Result<T, QueueError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let tx = match self.tx.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => return Err(QueueError::Stopped),
        };
        let Some(tx) = tx else {
            return Err(QueueError::Stopped);
        };
        let (done_tx, done_rx) = sync_channel::<T>(1);
        let wrapped: Job = Box::new(move || {
            let out = job();
            let _ = done_tx.send(out); // 接收端可能已超时走人
        });
        match tx.try_send(wrapped) {
            Ok(()) => {
                self.depth.fetch_add(1, Ordering::SeqCst);
            }
            Err(TrySendError::Full(_)) => return Err(QueueError::Busy),
            Err(TrySendError::Disconnected(_)) => return Err(QueueError::Stopped),
        }
        match done_rx.recv_timeout(timeout) {
            Ok(v) => Ok(v),
            Err(RecvTimeoutError::Timeout) => Err(QueueError::Timeout),
            Err(RecvTimeoutError::Disconnected) => Err(QueueError::Panicked),
        }
    }

    /// 关停：放掉发送端 → worker 收完手上的收尾 → join（可在 `&self` 上调，便于 `Arc<WriteQueue>`）。
    pub fn stop(&self) {
        if let Ok(mut guard) = self.tx.lock() {
            *guard = None;
        }
        let join = self.join.lock().ok().and_then(|mut g| g.take());
        if let Some(join) = join {
            if join.join().is_err() {
                eprintln!("[api] 写队列线程 panic（已忽略）");
            }
        }
    }
}

impl Drop for WriteQueue {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::channel;
    use std::time::Instant;

    /// 串行：前一个没跑完，后一个不能开始（用一个「进入/离开」计数判定重叠）。
    #[test]
    fn test_jobs_run_one_at_a_time() {
        let q = Arc::new(WriteQueue::start());
        let inside = Arc::new(AtomicUsize::new(0));
        let max_inside = Arc::new(AtomicUsize::new(0));

        let mut handles = Vec::new();
        for _ in 0..6 {
            let q = Arc::clone(&q);
            let inside = Arc::clone(&inside);
            let max_inside = Arc::clone(&max_inside);
            handles.push(std::thread::spawn(move || {
                // 闭包在 worker 线程里执行；用共享计数看有没有并发
                let _ = q.submit(Duration::from_secs(5), move || {
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    max_inside.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(15));
                    inside.fetch_sub(1, Ordering::SeqCst);
                    1
                });
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1, "同一时刻只能有一个 job");
    }

    /// 队列满 → Busy（先拿一个 job 卡住 worker，再灌满 8 个槽）。
    #[test]
    fn test_busy_when_full() {
        let q = Arc::new(WriteQueue::start());
        let (release, wait) = channel::<()>();
        let wait = Arc::new(std::sync::Mutex::new(wait));
        let w = Arc::clone(&wait);
        let (started_tx, started_rx) = channel::<()>();

        // worker 卡住（这个 submit 会超时，但 job 已经在跑）
        let q_blocker = Arc::clone(&q);
        let blocker = std::thread::spawn(move || {
            q_blocker.submit(Duration::from_millis(50), move || {
                let _ = started_tx.send(());
                let _ = w.lock().unwrap().recv();
            })
        });

        // **等它真的进 worker**（否则下面灌槽时 worker 还在空转，槽永远不满）
        started_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("worker 没开始跑阻塞 job");

        let mut filled = 0;
        for _ in 0..CAPACITY {
            // 这些 job 不会被跑（worker 卡着），但能塞进通道
            let out = q.submit(Duration::from_millis(1), || ());
            if out == Err(QueueError::Busy) {
                break; // 已经满（容量比线程调度预期的更快）
            }
            filled += 1;
        }
        assert!(filled <= CAPACITY);
        let overflow = q.submit(Duration::from_millis(1), || ());
        assert_eq!(overflow, Err(QueueError::Busy), "槽满必须 BUSY");

        release.send(()).unwrap();
        let _ = blocker.join();
    }

    /// 超时：job 睡得比等待窗久 → Timeout（job 仍会跑完，不阻塞队列）。
    #[test]
    fn test_timeout_returns_while_job_runs() {
        let q = WriteQueue::start();
        let started = Instant::now();
        let out = q.submit(Duration::from_millis(30), || {
            std::thread::sleep(Duration::from_millis(150));
        });
        assert_eq!(out, Err(QueueError::Timeout));
        assert!(started.elapsed() < Duration::from_millis(140), "超时立刻返回");

        // 队列还能用（前一个 job 跑完后）
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(q.submit(Duration::from_secs(2), || 42), Ok(42));
    }

    /// 关停后 → Stopped；关停会等 worker 收尾。
    #[test]
    fn test_stop_and_join() {
        let q = WriteQueue::start();
        assert_eq!(q.submit(Duration::from_secs(2), || 7), Ok(7));
        q.stop();
        assert_eq!(q.submit(Duration::from_secs(1), || 1), Err(QueueError::Stopped));
    }

    /// job panic → Panicked（不是静默空结果）。
    #[test]
    fn test_panic_is_reported() {
        let q = WriteQueue::start();
        let out = q.submit(Duration::from_secs(2), || -> u8 { panic!("故意") });
        assert_eq!(out, Err(QueueError::Panicked));
    }
}
