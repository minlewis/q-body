//! 全局 env 测试互斥锁（`#[cfg(test)]` only）。
//!
//! **为什么需要它**：`cargo test` 默认并行运行测试，而 Rust 的进程环境变量
//! 是**进程级共享可变状态**——同键 env 的两条测试并行时会 set/clear 互踩。
//! 2026-12-05 实测（本机 `cargo test --offline` 连跑 10 轮）：3 轮红 / 7 轮绿，
//! 红点为 `a2a::cost::tests::test_check_warn_threshold_gate_states` unwrap panic，
//! 根因是它与 `test_env_gate_states` 同改 `QBODY_COST_WARN_USD`。
//!
//! **为什么不是「合并成一条测试」**：09-17 的 `f2e3829` 就是那个修法，但
//! 它只堵住当时已知的那一对，下一次新增 env 测试又会漏（SOUL §22：
//! 一次修好不是完成，下次还自动修好才是完成）。互斥锁是**结构性**防线：
//! 任何 env 测试只要持锁就在进程内串行化，新增测试无需回忆这条教训。
//!
//! **为什么要恢复 poison**：某条测试在持锁期间 panic 时，`Mutex` 会被标记
//! poison，后续 `lock()` 全部返回 `Err` —— 一个失败会级联成整片 env 测试
//! 失败，把「1 条偶发红」放大成「全红」。这里用 `unwrap_or_else(PoisonError::into_inner)`
//! 显式复用内部 `()` guard：锁的语义是「串行化」，不是「数据完整性」，
//! poison 在此无信息价值。
//!
//! 用法（测试内第一行）：
//! ```ignore
//! let _g = crate::test_env_lock::lock();
//! // ... 此处可以安全 set_var/remove_var/读默认值
//! ```
//!
//! 注意：读默认价的测试**也必须持锁**——读与写是同一处共享资源，
//! 只给写方加锁仍然会让读者看到「别人刚设的临时值」。

use std::sync::{Mutex, MutexGuard, OnceLock};

/// 进程级唯一锁。`OnceLock` 免去初始化竞态，`()` 表示不保护任何数据。
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

/// 获取全局 env 测试锁；poison 一律恢复，返回内部 guard。
///
/// 返回的 guard 必须在测试函数作用域内存活（`let _g = ...` 会被立即 drop，
/// 用 `let _guard = ...` 或具名变量）。
pub fn lock() -> MutexGuard<'static, ()> {
    env_lock()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 锁可重入式地串行化：拿两次必须先后完成，不能死锁/不能同时持有。
    #[test]
    fn test_lock_serialises_and_is_reusable() {
        {
            let _guard = lock();
            // 持锁期间做点什么，证明 guard 有效
            assert!(std::env::var("PATH").is_ok());
        }
        // 释放后可再次获取（不是一次性锁）
        let _guard = lock();
    }

    /// 跨线程串行化证明：第二个线程必须等第一个释放才能进临界区。
    #[test]
    fn test_lock_blocks_concurrent_holder() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;
        use std::time::Duration;

        let inside = Arc::new(AtomicBool::new(false));
        let observed_overlap = Arc::new(AtomicBool::new(false));

        let inside_a = Arc::clone(&inside);
        let observed_a = Arc::clone(&observed_overlap);
        let first = std::thread::spawn(move || {
            let _guard = lock();
            inside_a.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(60));
            inside_a.store(false, Ordering::SeqCst);
        });

        // 给第一个线程一点时间先拿到锁
        std::thread::sleep(Duration::from_millis(20));

        let inside_b = Arc::clone(&inside);
        let observed_b = Arc::clone(&observed_overlap);
        let second = std::thread::spawn(move || {
            let _guard = lock();
            // 拿到锁的瞬间，第一个线程必须已经离开临界区
            if inside_b.load(Ordering::SeqCst) {
                observed_b.store(true, Ordering::SeqCst);
            }
        });

        first.join().expect("first thread panicked");
        second.join().expect("second thread panicked");

        assert!(
            !observed_overlap.load(Ordering::SeqCst),
            "两个线程同时处于 env 临界区 —— 互斥锁失效"
        );
    }

    /// poison 恢复：某线程持锁 panic 后，后续 lock() 必须仍可用（不级联失败）。
    #[test]
    fn test_lock_recovers_from_poison() {
        let handle = std::thread::spawn(|| {
            let _guard = lock();
            panic!("deliberate panic while holding env lock");
        });
        assert!(handle.join().is_err(), "预期持锁线程 panic");

        // 关键断言：poison 之后仍能拿到锁，否则一条偶发红会放大成全片红
        let _guard = lock();
    }
}
