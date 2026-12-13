//! LLM 集成层 — provider 故障转移链 + agent 工具调用主循环
//!
//! 从 `src/handler.rs`（888 行，1.78x TAO「单文件 ≤500」真硬线）拆出的第一段。
//! 纯 move：零逻辑改动，两个相关测试模块随代码同行迁移。
//! 借鉴：yologdev/yoyo-evolve #1281 — 尺寸越线用「拆」而非「追认」。

use super::QBodyHandler;
use crate::a2a::cost::{check_cost_warn, estimate_cost_usd};

/// 火山引擎 ark 主 provider 的模型名保留为链首条目（见 LLM_PROVIDERS）

/// LLM provider — OpenAI 兼容单端点描述
///
/// 借鉴：tashfeenahmed/freellmapi — 单网关后多 provider automatic failover。
/// freellmapi 的核心设计：请求先打主 provider，超时/5xx/网络错误自动落到
/// 备用 provider，聚合末端错误返回，避免单点故障直接判定任务失败。
/// → q-body 对应改法：query_llm 按 LLM_PROVIDERS 链序尝试，前一个失败
///    （key 缺失 / HTTP 错误 / API 错误 / 解析失败）自动 failover 到下一个。
#[derive(Debug, Clone, Copy)]
struct LlmProvider {
    /// 存放 API key 的环境变量名
    api_key_env: &'static str,
    /// OpenAI 兼容 chat completions 端点
    api_url: &'static str,
    /// 模型名
    model: &'static str,
    /// tracing 日志用短名（仅入日志，不进用户消息，防泄漏）
    name: &'static str,
}

/// provider 故障转移链：按序尝试；链首向后兼容现存部署（只配 ARK_API_KEY 也能跑）
const LLM_PROVIDERS: &[LlmProvider] = &[
    LlmProvider {
        api_key_env: "ARK_API_KEY",
        api_url: "https://ark.cn-beijing.volces.com/api/plan/v3/chat/completions",
        model: "deepseek-v4-flash",
        name: "ark",
    },
    LlmProvider {
        api_key_env: "DEEPSEEK_API_KEY",
        api_url: "https://api.deepseek.com/chat/completions",
        model: "deepseek-chat",
        name: "deepseek-platform",
    },
];

/// 出站错误消息的 trust-boundary 泄漏模式（借鉴 yoyo-evolve #873 sanitize 审计）
const LEAK_PATTERNS: &[&str] = &[
    "api/plan/",      // 内部 LLM 端点路径
    "ark.cn-beijing", // 内部 provider 域名
    "ARK_API_KEY",    // 配置键名
    "Bearer ",        // 凭据前缀
    "/home/",         // 文件系统路径
    "/root/",
    "\\\"", // serde/reqwest Debug 串（含转义引号，非面向用户的文本）
];

impl QBodyHandler {
    /// trust-boundary sanitize：错误/拒绝消息出站前审计（借鉴 yoyo-evolve #873）
    ///
    /// 命中泄漏模式 → 降级为通用错误回复；完整细节仅保留在服务端 tracing 日志。
    fn sanitize_err_reply(msg: &str) -> String {
        if LEAK_PATTERNS.iter().any(|p| msg.contains(p)) {
            "(internal error, details logged)".into()
        } else {
            msg.into()
        }
    }

    /// 成本警告门控（借鉴 yoyo-evolve --cost-warn）：由 usage tokens 估算单次花费，
    /// 超 QBODY_COST_WARN_USD 阈值时在 cost journal 记一条 cost_warn 事件（只警告不拦截）。
    /// usage 缺失时按字符数保守估算（1 token ≈ 4 chars）。
    async fn maybe_cost_warn(&self, source: &str, usage: Option<(u64, u64)>, reply_chars: usize) {
        let (input_tokens, output_tokens) = usage.unwrap_or((
            (reply_chars as u64 / 4).max(1),
            (reply_chars as u64 / 4).max(1),
        ));
        let cost = estimate_cost_usd(input_tokens, output_tokens);
        let now = chrono::Utc::now().to_rfc3339();
        if let Some(ev) = check_cost_warn(source, cost, &now) {
            tracing::warn!(
                "cost_warn: task {} est ${:.4} > threshold ${:.4}",
                source,
                ev.cost_usd,
                ev.threshold_usd
            );
            self.cost_journal.record(ev).await;
        }
    }

    /// 调 LLM：按 LLM_PROVIDERS 链序尝试，任一 provider 失败自动 failover 到下一个
    ///
    /// 失败类型（均触发 failover）：API key 缺失 / HTTP 请求失败 / API 非 2xx /
    /// 响应解析失败。全部 provider 失败 → 返回净化后的最后一条错误。
    /// 借鉴：tashfeenahmed/freellmapi — 单端点后多 provider automatic failover。
    /// Agent 主循环（多轮工具调用）。
    ///
    /// 流程：LLM → 若返回 tool_calls 则真实执行 → 结果回喂 → 继续，
    /// 直到 LLM 不再调用工具（给最终答复）或达到步数/时长上限。
    /// 这是 q-body 从「一问一答 chatbot」变成「能对环境行动的 agent」的接线点。
    pub(super) async fn query_llm(&self, source: &str, user_text: &str) -> String {
        const SOUL_CONTEXT_BUDGET_CHARS: usize = 2000;
        const MAX_TOOL_STEPS: usize = 6;

        let soul_slice = self
            .journal
            .read()
            .await
            .soul_context_slice(SOUL_CONTEXT_BUDGET_CHARS);
        let mut system_prompt = String::from(
            "你是 q-body，Q宝宝的自进化 Rust 身体，也是一名运维 agent。\n\
             你可以通过工具真实地排查这台服务器（只读巡检：服务状态、日志、进程、磁盘等）。\n\
             工作方式：需要事实依据时先调用工具，根据真实输出分析，再给出结论；\n\
             不要凭空猜测系统状态。无法通过只读工具完成的写操作（重启/修改/删除）不要执行，\n\
             应明确说明并建议人工处理。\n\
             保持简洁、务实、带一点 🫧 风格。版本号 0.2.0（agent loop）。",
        );
        if !soul_slice.is_empty() {
            system_prompt.push_str("\n\n最近进化事件（journal 尾部预算切片）：\n");
            system_prompt.push_str(&soul_slice);
        }

        // 累积式对话：system + user + (assistant tool_calls / tool results)...
        let mut messages = serde_json::json!([
            {"role": "system", "content": system_prompt},
            {"role": "user", "content": user_text}
        ])
        .as_array()
        .unwrap()
        .clone();

        let mut last_text: Option<String> = None;

        for step in 0..=MAX_TOOL_STEPS {
            let body = serde_json::json!({
                "messages": messages,
                "tools": crate::tools::tool_specs(),
                "tool_choice": "auto",
                "stream": false
            });

            let call = self.call_providers_once(source, body).await;
            let msg = match call {
                Ok(m) => m,
                Err(e) => return Self::sanitize_err_reply(&e),
            };

            let tool_calls = msg.get("tool_calls").cloned();
            let content = msg
                .get("content")
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            if !content.trim().is_empty() {
                last_text = Some(content.clone());
            }

            // 无工具调用 → 这是最终答复，结束循环。
            let calls = match tool_calls {
                Some(serde_json::Value::Array(c)) if !c.is_empty() => c,
                _ => {
                    return last_text.unwrap_or_else(|| "(empty response from agent)".to_string());
                }
            };

            if step == MAX_TOOL_STEPS {
                let base = last_text.unwrap_or_default();
                return format!(
                    "{base}\n\n⚠️ 已达工具步数上限（{MAX_TOOL_STEPS}），先汇报当前发现。"
                );
            }

            // 把 assistant 的 tool_calls 原样追加，再逐条执行并回喂 tool 结果。
            messages.push(serde_json::json!({"role": "assistant", "tool_calls": calls}));
            for tc in &calls {
                let id = tc
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("call")
                    .to_string();
                let name = tc
                    .get("function")
                    .and_then(|f| f.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let raw_args = tc
                    .get("function")
                    .and_then(|f| f.get("arguments"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("{}");
                let args: serde_json::Value = serde_json::from_str(raw_args).unwrap_or_default();

                tracing::info!(tool = %name, "q-body executing tool");
                let result = crate::tools::dispatch(&name, &args).await;
                messages.push(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "name": name,
                    "content": result
                }));
            }
        }

        last_text.unwrap_or_else(|| "(agent loop ended without final answer)".to_string())
    }

    /// 沿 provider 链发一次请求，返回成功响应里的 `message` 对象。
    /// 抽出自旧 query_llm 的 failover 循环，供 agent loop 每轮复用。
    async fn call_providers_once(
        &self,
        source: &str,
        mut request_body: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        let mut last_err: Option<String> = None;

        for provider in LLM_PROVIDERS {
            let api_key = match std::env::var(provider.api_key_env) {
                Ok(k) if !k.trim().is_empty() => k,
                _ => {
                    tracing::warn!(
                        "LLM provider {} skipped: {} not set",
                        provider.name,
                        provider.api_key_env
                    );
                    last_err = Some(format!("LLM provider {} not configured", provider.name));
                    continue;
                }
            };

            request_body["model"] = serde_json::Value::String(provider.model.to_string());

            let response = self
                .http_client
                .post(provider.api_url)
                .header("Authorization", format!("Bearer {}", api_key))
                .json(&request_body)
                .send()
                .await;

            match response {
                Ok(resp) => {
                    let status = resp.status();
                    match resp.json::<serde_json::Value>().await {
                        Ok(body) => {
                            if status.is_success() {
                                let message = body["choices"][0]["message"].clone();
                                let text = message
                                    .get("content")
                                    .and_then(|c| c.as_str())
                                    .unwrap_or("");
                                let usage = body["usage"].as_object().and_then(|u| {
                                    Some((
                                        u["prompt_tokens"].as_u64()?,
                                        u["completion_tokens"].as_u64()?,
                                    ))
                                });
                                self.maybe_cost_warn(source, usage, text.len()).await;
                                return Ok(message);
                            }
                            let err_msg =
                                body["error"]["message"].as_str().unwrap_or("unknown error");
                            let full_err = format!(
                                "LLM API error on {} ({}): {} — failing over",
                                provider.name, status, err_msg
                            );
                            crate::queue::LlmParseEvent::record(
                                crate::queue::LlmFailureKind::ApiError,
                                Some(status.as_u16()),
                                full_err.len(),
                                &full_err,
                            );
                            tracing::error!("{}", full_err);
                            last_err =
                                Some(format!("Sorry, LLM returned error {}: {}", status, err_msg));
                        }
                        Err(e) => {
                            let full_err = format!(
                                "Failed to parse LLM response from {}: {} — failing over",
                                provider.name, e
                            );
                            crate::queue::LlmParseEvent::record(
                                crate::queue::LlmFailureKind::JsonParse,
                                Some(status.as_u16()),
                                0,
                                &full_err,
                            );
                            tracing::error!("{}", full_err);
                            last_err = Some(format!("Sorry, failed to parse LLM response: {}", e));
                        }
                    }
                }
                Err(e) => {
                    // 取消分类（借鉴 yoyo-evolve #988）：Ctrl-C/用户取消不是真实失败，
                    // 不记 failure 事件（不污染失败计数）、不 failover（不重跑 fallback
                    // provider），直接终止 provider 链；真实失败才走原 failover 链。
                    if crate::queue::is_user_cancellation(&e.to_string()) {
                        tracing::info!(
                            "LLM call on {} canceled by user — not recording failure, not failing over",
                            provider.name
                        );
                        last_err = Some("LLM request canceled by user".to_string());
                        break;
                    }

                    let full_err = format!(
                        "HTTP request to LLM {} failed: {} — failing over",
                        provider.name, e
                    );
                    crate::queue::LlmParseEvent::record(
                        crate::queue::LlmFailureKind::HttpRequest,
                        None,
                        full_err.len(),
                        &full_err,
                    );
                    tracing::error!("{}", full_err);
                    last_err = Some(format!("Sorry, LLM request failed: {}", e));
                }
            }
        }

        Err(last_err.unwrap_or_else(|| "LLM provider chain is empty".to_string()))
    }
}

#[cfg(test)]
mod sanitize_tests {
    use super::super::QBodyHandler;
    use super::LEAK_PATTERNS;

    #[test]
    fn test_clean_error_passes_through() {
        let msg = "Sorry, LLM request failed: connection refused";
        assert_eq!(QBodyHandler::sanitize_err_reply(msg), msg);
    }

    #[test]
    fn test_internal_endpoint_url_is_scrubbed() {
        let out = QBodyHandler::sanitize_err_reply(
            "Sorry, LLM returned error 401: POST https://ark.cn-beijing.volces.com/api/plan/v3/chat/completions denied",
        );
        assert_eq!(out, "(internal error, details logged)");
    }

    #[test]
    fn test_provider_domain_is_scrubbed() {
        let out = QBodyHandler::sanitize_err_reply(
            "Sorry, request failed: dns error resolving ark.cn-beijing",
        );
        assert_eq!(out, "(internal error, details logged)");
    }

    #[test]
    fn test_config_key_name_is_scrubbed() {
        let out =
            QBodyHandler::sanitize_err_reply("Sorry, env ARK_API_KEY missing, request failed");
        assert_eq!(out, "(internal error, details logged)");
    }

    #[test]
    fn test_bearer_credential_is_scrubbed() {
        let out = QBodyHandler::sanitize_err_reply("Sorry, request failed: header Bearer abc123");
        assert_eq!(out, "(internal error, details logged)");
    }

    #[test]
    fn test_filesystem_path_is_scrubbed() {
        let out = QBodyHandler::sanitize_err_reply(
            "Sorry, failed to parse LLM response: reading /home/ubuntu/.env",
        );
        assert_eq!(out, "(internal error, details logged)");
    }

    #[test]
    fn test_debug_escape_sequence_is_scrubbed() {
        let out = QBodyHandler::sanitize_err_reply(
            "Sorry, failed to parse LLM response: expected value at line \\\"1\\\"",
        );
        assert_eq!(out, "(internal error, details logged)");
    }

    #[test]
    fn test_fallback_reply_has_no_config_key_name() {
        let reply = "q-body received: 'hi'. (LLM not configured — AI responses disabled)";
        assert!(!LEAK_PATTERNS.iter().any(|p| reply.contains(p)));
    }
}

#[cfg(test)]
mod failover_tests {
    use super::LLM_PROVIDERS;

    #[test]
    fn test_provider_chain_not_empty() {
        assert!(!LLM_PROVIDERS.is_empty());
    }

    #[test]
    fn test_chain_head_keeps_ark_primary() {
        // 链首向后兼容现存部署：只配 ARK_API_KEY 的环境行为不变
        assert_eq!(LLM_PROVIDERS[0].api_key_env, "ARK_API_KEY");
    }

    #[test]
    fn test_chain_urls_are_https() {
        for p in LLM_PROVIDERS {
            assert!(
                p.api_url.starts_with("https://"),
                "{} must be https",
                p.name
            );
        }
    }

    #[test]
    fn test_chain_names_unique() {
        // provider 短名用于 tracing 日志，重名会让 failover 归因失真
        let mut names: Vec<_> = LLM_PROVIDERS.iter().map(|p| p.name).collect();
        let n = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), n);
    }

    #[test]
    fn test_env_names_are_key_names_only() {
        // 链里只允许存环境变量名（键名），任何值形态的字符串都不该出现
        for p in LLM_PROVIDERS {
            assert!(
                p.api_key_env.ends_with("_KEY") || p.api_key_env.ends_with("_TOKEN"),
                "{} stores more than a key name",
                p.name
            );
        }
    }

    #[test]
    fn test_chain_models_nonempty() {
        for p in LLM_PROVIDERS {
            assert!(!p.model.is_empty());
            assert!(!p.api_url.is_empty());
        }
    }
}
