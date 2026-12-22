//! LLM 调用事件的量化日志模块
//!
//! 为 open PR #95 的 bounded retry 提供 data-licensed 收窄依据：
//! 在 LLM JSON parse 失败等发射点加结构化计数日志，
//! 先量化再收窄，而不是先拍脑袋定重试上限。
//!
//! 借鉴：yologdev/yoyo-evolve Day190 #855 —
//! measure the three remaining broad retry words at the emission point,
//! then narrow only what the measurement licenses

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

/// pre-stream 瞬时状态码词表（借鉴 yoyo-evolve Day 297 #1365 Task 1 —
/// 请求还没进入流式阶段时，网关抖动重放是安全的）。
///
/// 单一事实源：判定函数只读这张表，不在别处再抄一份数字。
const TRANSIENT_PRE_STREAM_STATUSES: &[u16] = &[502, 504];

/// 判定一个 HTTP 状态码是否属于「pre-stream 瞬时错误」（可重放）。
pub fn is_transient_pre_stream_status(status: u16) -> bool {
    TRANSIENT_PRE_STREAM_STATUSES.contains(&status)
}

/// 判定在某次 attempt 上遇到该状态码时是否应该重试。
///
/// 只允许 attempt 0 重试一次（attempt >= 1 恒为假），
/// 避免把一次网关抖动放大成无限重试。
pub fn should_retry_pre_stream(attempt: u8, status: u16) -> bool {
    attempt == 0 && is_transient_pre_stream_status(status)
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

        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kind_as_str() {
        assert_eq!(LlmFailureKind::HttpRequest.as_str(), "http_request");
        assert_eq!(LlmFailureKind::ApiError.as_str(), "api_error");
        assert_eq!(LlmFailureKind::JsonParse.as_str(), "json_parse");
    }

    #[test]
    fn test_error_summary_is_truncated() {
        let long_err = "x".repeat(200);
        let event = LlmParseEvent::record(LlmFailureKind::JsonParse, None, 0, &long_err);
        assert!(event.error_summary.len() <= 80);
        assert!(event.error_summary.ends_with("..."));
    }

    #[test]
    fn test_short_error_untouched() {
        let short = "expected value at line 1 column 1";
        let event = LlmParseEvent::record(LlmFailureKind::JsonParse, None, 0, short);
        assert_eq!(event.error_summary, short);
    }

    #[test]
    fn test_http_request_event() {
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
        let event = LlmParseEvent::record(
            LlmFailureKind::JsonParse,
            None,
            3281,
            "expected value at line 1 column 1",
        );
        assert_eq!(event.kind, LlmFailureKind::JsonParse);
        assert_eq!(event.response_length, 3281);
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

    // === pre-stream 瞬时状态（借鉴 yoyo-evolve Day 297 #1365）===

    #[test]
    fn test_transient_pre_stream_status_positive() {
        for s in [502u16, 504] {
            assert!(
                is_transient_pre_stream_status(s),
                "status {s} must be transient pre-stream"
            );
            assert!(
                should_retry_pre_stream(0, s),
                "attempt 0 with status {s} must retry once"
            );
        }
    }

    #[test]
    fn test_transient_pre_stream_status_negative() {
        for s in [200u16, 400, 401, 429, 500, 503] {
            assert!(
                !is_transient_pre_stream_status(s),
                "status {s} must not be transient pre-stream"
            );
            assert!(
                !should_retry_pre_stream(0, s),
                "attempt 0 with status {s} must not retry"
            );
        }
    }

    #[test]
    fn test_pre_stream_retry_only_once() {
        // attempt >= 1 恒不重试：只允许一次重放，不把抖动放大成重试风暴
        for attempt in 1u8..=3 {
            for s in [502u16, 504] {
                assert!(
                    !should_retry_pre_stream(attempt, s),
                    "attempt {attempt} with status {s} must not retry"
                );
            }
        }
    }
}
