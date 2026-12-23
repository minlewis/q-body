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

/// LLM 调用的显式超时上限默认值（秒）。
///
/// 借鉴 yoyo-evolve Day 298 — 静默必须显式设上限、失败时说出是哪个变量。
/// 环境变量 [`LLM_TIMEOUT_ENV`] 可覆盖；缺失 / 非数字 / 0 一律回落本值。
pub const LLM_TIMEOUT_DEFAULT_SECS: u64 = 120;

/// 承载 LLM 超时上限的环境变量名（读取与日志文案共用同一事实源）。
pub const LLM_TIMEOUT_ENV: &str = "QBODY_LLM_TIMEOUT_SECS";

/// 解析 LLM 超时上限：`raw` 为 [`LLM_TIMEOUT_ENV`] 的原始值。
///
/// 缺失、非数字、为 0 → 回落 [`LLM_TIMEOUT_DEFAULT_SECS`]
/// （不静默接受「0 秒上限」把每次调用立刻判超时）。
pub fn llm_timeout_secs_from(raw: Option<&str>) -> u64 {
    match raw.map(str::trim).and_then(|s| s.parse::<u64>().ok()) {
        Some(secs) if secs > 0 => secs,
        _ => LLM_TIMEOUT_DEFAULT_SECS,
    }
}

/// 读取当前进程的 LLM 超时上限（[`LLM_TIMEOUT_ENV`]）。
pub fn llm_timeout_secs() -> u64 {
    let raw = std::env::var(LLM_TIMEOUT_ENV).ok();
    llm_timeout_secs_from(raw.as_deref())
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

    // === LLM 显式超时（借鉴 yoyo-evolve Day 298）===

    #[test]
    fn test_llm_timeout_secs_valid_value() {
        assert_eq!(llm_timeout_secs_from(Some("30")), 30);
        assert_eq!(llm_timeout_secs_from(Some("  45  ")), 45);
    }

    #[test]
    fn test_llm_timeout_secs_invalid_falls_back() {
        // 非数字 / 0 / 负数 / 空串：一律回落默认值，不静默接受 0 秒上限
        for raw in ["abc", "0", "-5", "", "   ", "12.5"] {
            assert_eq!(
                llm_timeout_secs_from(Some(raw)),
                LLM_TIMEOUT_DEFAULT_SECS,
                "raw={raw:?} must fall back to the default"
            );
        }
    }

    #[test]
    fn test_llm_timeout_secs_missing_falls_back() {
        assert_eq!(llm_timeout_secs_from(None), LLM_TIMEOUT_DEFAULT_SECS);
        assert_eq!(LLM_TIMEOUT_DEFAULT_SECS, 120);
        assert_eq!(LLM_TIMEOUT_ENV, "QBODY_LLM_TIMEOUT_SECS");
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
