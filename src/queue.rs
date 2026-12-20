//! LLM 调用事件的量化日志模块
//!
//! 为 open PR #95 的 bounded retry 提供 data-licensed 收窄依据：
//! 在 LLM JSON parse 失败等发射点加结构化计数日志，
//! 先量化再收窄，而不是先拍脑袋定重试上限。
//!
//! 借鉴：yologdev/yoyo-evolve Day190 #855 —
//! measure the three remaining broad retry words at the emission point,
//! then narrow only what the measurement licenses

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// 用户取消 vs 真实失败的分类词表（借鉴 yoyo-evolve #988 —
/// Ctrl-C 取消的子 agent 不得被误读为失败）
///
/// #855 同款纪律：词表收窄到测试许可的程度——
/// 每条正路径短语配一条「prose 误燃」负路径断言钉住。
const USER_CANCELLATION_PATTERNS: &[&str] = &[
    "operation canceled",
    "operation cancelled",
    "request canceled",
    "request cancelled",
];

/// 判定 LLM HTTP 错误是否为用户主动取消（而非真实网络失败）。
///
/// 取消 → 不记 failure 事件、不触发 failover；真实失败 → 原链路。
pub fn is_user_cancellation(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    USER_CANCELLATION_PATTERNS.iter().any(|p| lower.contains(p))
}

/// LLM 解析失败事件的类型
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LlmFailureKind {
    /// HTTP 请求失败（连接超时/DNS 错误等）
    HttpRequest,
    /// API 返回非 2xx 状态码
    ApiError,
    /// JSON 响应解析失败
    JsonParse,
}

impl LlmFailureKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::HttpRequest => "http_request",
            Self::ApiError => "api_error",
            Self::JsonParse => "json_parse",
        }
    }

    /// 计数槽位（与变体声明顺序一致）
    fn slot(self) -> usize {
        match self {
            Self::HttpRequest => 0,
            Self::ApiError => 1,
            Self::JsonParse => 2,
        }
    }
}

/// 全部失败类型的规范顺序（`failure_counts()` 的返回顺序）
pub const ALL_KINDS: [LlmFailureKind; 3] = [
    LlmFailureKind::HttpRequest,
    LlmFailureKind::ApiError,
    LlmFailureKind::JsonParse,
];

/// 进程内失败计数（每类失败一格）
static COUNTERS: [AtomicU64; 3] = [AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)];

/// 读取进程内累计失败计数，顺序与 `ALL_KINDS` 一致。
///
/// 与 `tracing::info!` 的分工：日志给事后排查，这里的原子计数给
/// 「失败率到底有多少」的当次判据（09-21 承诺的结构化计数此前只有日志）。
pub fn failure_counts() -> [(LlmFailureKind, u64); 3] {
    std::array::from_fn(|i| (ALL_KINDS[i], COUNTERS[i].load(Ordering::Relaxed)))
}

/// 测试用：把进程内计数归零（生产路径不调用）
pub fn reset_counts() {
    for c in COUNTERS.iter() {
        c.store(0, Ordering::Relaxed);
    }
}

/// LLM 调用失败的结构化事件
///
/// 在每次失败发射点即时记录，为后续重试策略优化提供数据依据。
#[derive(Debug)]
pub struct LlmParseEvent {
    /// 失败类型
    pub kind: LlmFailureKind,
    /// HTTP 状态码（仅 ApiError 时有效）
    pub status_code: Option<u16>,
    /// 响应体长度（字节数），0 表示未知
    pub response_length: usize,
    /// 错误消息摘要（前 80 字符，避免日志爆炸）
    pub error_summary: String,
    /// 发生时刻（Unix 时间戳，秒）
    pub timestamp: u64,
}

impl LlmParseEvent {
    /// 创建一个新的 LLM 失败事件并记录结构化日志
    pub fn record(
        kind: LlmFailureKind,
        status_code: Option<u16>,
        response_length: usize,
        error_summary: &str,
    ) -> Self {
        let event = Self {
            kind,
            status_code,
            response_length,
            error_summary: {
                let s = error_summary.trim();
                if s.len() > 80 {
                    format!("{}...", &s[..77])
                } else {
                    s.to_string()
                }
            },
            timestamp: SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        };

        tracing::info!(
            target: "llm_failure",
            kind = event.kind.as_str(),
            status_code = event.status_code,
            response_length = event.response_length,
            error_summary = event.error_summary,
            timestamp = event.timestamp,
            "LLM call failure recorded",
        );

        COUNTERS[event.kind.slot()].fetch_add(1, Ordering::Relaxed);

        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    /// 串行锁：`record()` 会自增进程内静态计数，同模块测试默认并行跑会互相污染
    /// （09-16 env 竞态同型判例）——凡调用 `record()` 的测试统一持锁。
    static COUNTER_LOCK: Mutex<()> = Mutex::new(());

    /// 取锁（忽略 poison：单条测试失败不该连坐其余测试）
    fn lock_counters() -> std::sync::MutexGuard<'static, ()> {
        COUNTER_LOCK.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn counts_as_u64() -> [u64; 3] {
        let c = failure_counts();
        [c[0].1, c[1].1, c[2].1]
    }

    #[test]
    fn test_kind_as_str() {
        assert_eq!(LlmFailureKind::HttpRequest.as_str(), "http_request");
        assert_eq!(LlmFailureKind::ApiError.as_str(), "api_error");
        assert_eq!(LlmFailureKind::JsonParse.as_str(), "json_parse");
    }

    #[test]
    fn test_error_summary_is_truncated() {
        let _g = lock_counters();
        let long_err = "x".repeat(200);
        let event = LlmParseEvent::record(LlmFailureKind::JsonParse, None, 0, &long_err);
        assert!(event.error_summary.len() <= 80);
        assert!(event.error_summary.ends_with("..."));
    }

    #[test]
    fn test_short_error_untouched() {
        let _g = lock_counters();
        let short = "expected value at line 1 column 1";
        let event = LlmParseEvent::record(LlmFailureKind::JsonParse, None, 0, short);
        assert_eq!(event.error_summary, short);
    }

    #[test]
    fn test_http_request_event() {
        let _g = lock_counters();
        let event = LlmParseEvent::record(
            LlmFailureKind::HttpRequest,
            None,
            0,
            "connection refused: tcp connect error",
        );
        assert_eq!(event.kind, LlmFailureKind::HttpRequest);
        assert!(event.timestamp > 0);
    }

    #[test]
    fn test_api_error_with_status() {
        let _g = lock_counters();
        let event = LlmParseEvent::record(
            LlmFailureKind::ApiError,
            Some(429),
            145,
            "rate limit exceeded",
        );
        assert_eq!(event.status_code, Some(429));
        assert_eq!(event.response_length, 145);
    }

    #[test]
    fn test_json_parse_event() {
        let _g = lock_counters();
        let event = LlmParseEvent::record(
            LlmFailureKind::JsonParse,
            None,
            3281,
            "expected value at line 1 column 1",
        );
        assert_eq!(event.kind, LlmFailureKind::JsonParse);
        assert_eq!(event.response_length, 3281);
    }

    // === 进程内失败计数（借鉴 yoyo-evolve Day 293 — 先测量再谈重试上限）===

    #[test]
    fn test_failure_counters_tally_and_reset() {
        let _g = lock_counters();
        reset_counts();
        assert_eq!(counts_as_u64(), [0, 0, 0]);

        LlmParseEvent::record(LlmFailureKind::ApiError, Some(429), 10, "rate limit");
        LlmParseEvent::record(LlmFailureKind::ApiError, Some(500), 0, "server error");
        LlmParseEvent::record(LlmFailureKind::JsonParse, None, 12, "bad json");

        assert_eq!(counts_as_u64(), [0, 2, 1]);
        // 返回顺序与变体表绑定，不靠下标约定
        let counts = failure_counts();
        assert_eq!(counts[0].0, LlmFailureKind::HttpRequest);
        assert_eq!(counts[1].0, LlmFailureKind::ApiError);
        assert_eq!(counts[2].0, LlmFailureKind::JsonParse);

        reset_counts();
        assert_eq!(counts_as_u64(), [0, 0, 0]);
    }

    // === 取消分类词表（借鉴 yoyo-evolve #988）===
    // #855 纪律：正路径短语 + prose 误燃负路径样本成对钉住

    #[test]
    fn test_cancellation_positive_paths() {
        for msg in [
            "operation canceled",
            "Operation Cancelled",
            "HTTP request failed: operation canceled by hyper",
            "the request was cancelled before completion, reported as: operation cancelled",
        ] {
            assert!(is_user_cancellation(msg), "should be cancellation: {msg}");
        }
    }

    #[test]
    fn test_real_failures_do_not_misfire() {
        for msg in [
            "connection refused: tcp connect error",
            "dns error resolving api.example.com",
            "connection timed out after 30s",
            "channel closed",
            "request body failed to send",
            "we canceled the deadline extension discussion in the changelog notes",
        ] {
            assert!(
                !is_user_cancellation(msg),
                "real failure misclassified as cancellation: {msg}"
            );
        }
    }

    #[test]
    fn test_word_boundary_not_required_but_phrase_is_exact() {
        // 词表是完整短语匹配，不是裸词——裸 "cancel" 会误燃 prose
        assert!(!is_user_cancellation("canceled")); // 裸词不够，必须有完整短语
        assert!(is_user_cancellation("error: operation canceled"));
    }

    #[test]
    fn test_cancellation_kind_not_in_failure_vocab() {
        // 取消不是 failure kind：LlmFailureKind 三个变体都不该出现在取消路径上
        let kinds = [
            LlmFailureKind::HttpRequest.as_str(),
            LlmFailureKind::ApiError.as_str(),
            LlmFailureKind::JsonParse.as_str(),
        ];
        assert!(!kinds.contains(&"canceled"));
        assert!(!kinds.contains(&"cancelled"));
    }
}
