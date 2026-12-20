//! A2A Handler — q-body 的 A2A 请求处理核心
//!
//! 实现了 JSON-RPC method 分发：
//! - SendMessage：创建 Task，通过 LLM 处理消息，返回结果
//! - GetTask：查询 Task 状态
//! - ListTasks: 列出所有 Task

use uuid::Uuid;

use crate::a2a::cost::CostJournal;
use crate::a2a::types::*;
use crate::queue::{LlmFailureKind, LlmParseEvent};
use crate::state::TaskStore;

mod llm;

/// q-body A2A 处理器
pub struct QBodyHandler {
    pub task_store: TaskStore,
    pub agent_card: AgentCard,
    /// 成本警告 journal（借鉴 yoyo-evolve --cost-warn 门控，事件先落账）
    pub cost_journal: CostJournal,
    /// 进化 journal（JSONL 持久化，P0=记忆；QBODY_JOURNAL_PATH 落盘）
    pub journal: tokio::sync::RwLock<crate::journal::Journal>,
    /// HTTP 客户端（复用连接，避免每次新建）
    http_client: reqwest::Client,
}

impl QBodyHandler {
    pub fn new(task_store: TaskStore, agent_card: AgentCard) -> Self {
        Self {
            task_store,
            agent_card,
            cost_journal: CostJournal::new(),
            journal: tokio::sync::RwLock::new(crate::journal::Journal::new()),
            http_client: reqwest::Client::new(),
        }
    }

    /// 处理 JSON-RPC 请求分发
    pub async fn handle_request(
        &self,
        method: &str,
        params: Option<serde_json::Value>,
        request_id: serde_json::Value,
    ) -> serde_json::Value {
        // transport scope 门：internal 方法经 A2A 通道调用时分发前拒绝（结构化错误）
        if TransportScope::for_method(method) == Some(TransportScope::Internal) {
            return serde_json::to_value(JsonRpcError::invalid_params(
                request_id,
                &TransportScope::rejection_message(method),
            ))
            .unwrap();
        }

        match method {
            "SendMessage" | "message/send" => self.handle_send_message(params, request_id).await,
            "GetTask" | "tasks/get" => self.handle_get_task(params, request_id).await,
            "ListTasks" | "tasks/list" => self.handle_list_tasks(params, request_id).await,
            "Reflect" | "reflection/score" => self.handle_reflect(params, request_id),
            "JournalRecord" | "journal/record" => {
                self.handle_journal_record(params, request_id).await
            }
            _ => serde_json::to_value(JsonRpcError::method_not_found(request_id, method)).unwrap(),
        }
    }

    /// Journal 落账入口：养料回灌闭环把进化事件写进 JSONL journal（P0=记忆）
    ///
    /// params: { signal: "refactor|dedup|test|perf|bump", source, suggestion,
    ///           action?, verification? }
    /// 每次落账后原子 persist 到 QBODY_JOURNAL_PATH（未配置则只记内存）。
    async fn handle_journal_record(
        &self,
        params: Option<serde_json::Value>,
        request_id: serde_json::Value,
    ) -> serde_json::Value {
        let Some(p) = params else {
            return serde_json::to_value(JsonRpcError::invalid_params(
                request_id,
                "missing params",
            ))
            .unwrap();
        };

        let signal = match p
            .get("signal")
            .and_then(|s| s.as_str())
            .and_then(crate::journal::EvolutionSignal::from_vocab)
        {
            Some(sig) => sig,
            None => {
                return serde_json::to_value(JsonRpcError::invalid_params(
                    request_id,
                    // 词表文案单一事实源：与 EVOLUTION_SIGNALS 词表一起演进
                    &format!(
                        "signal must be one of: {}",
                        crate::journal::EvolutionSignal::vocab_hint()
                    ),
                ))
                .unwrap();
            }
        };
        let source = p
            .get("source")
            .and_then(|s| s.as_str())
            .unwrap_or("unknown")
            .to_string();
        let suggestion = p
            .get("suggestion")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string();
        let action = p.get("action").and_then(|s| s.as_str()).map(String::from);
        let verification = p
            .get("verification")
            .and_then(|s| s.as_str())
            .map(String::from);

        let mut journal = self.journal.write().await;
        match (action, verification) {
            (Some(a), Some(v)) => journal.record_loop(signal.clone(), source, suggestion, a, v),
            _ => journal.record(signal.clone(), source, suggestion),
        }

        // 原子落盘（QBODY_JOURNAL_PATH 未配置则跳过，journal 只在内存）
        // persisted 判定用写后回读自验：写成功 + 回读可解析且内容一致才算 true
        let mut persisted = false;
        let mut artifact_evidence: Option<serde_json::Value> = None;
        if let Ok(path) = std::env::var("QBODY_JOURNAL_PATH") {
            persisted = journal.persist_verified_to_jsonl(&path).unwrap_or(false);
            drop(journal);
            // executed-artifact 回查（借鉴 yoyo-evolve Day 214）：persisted: true
            // 不够——还要回读产物文件本体，确认它真实存在且非空可解析，
            // 堵住「写入路径报成功但记录缺失」类假成功（exit 0 ≠ 记录存在）。
            let check = crate::artifact::check_artifact(&path, 1);
            persisted = persisted && check.verdict == crate::artifact::ArtifactVerdict::Present;
            artifact_evidence = Some(serde_json::json!({
                "path": check.path,
                "verdict": check.verdict.as_str(),
                "line_count": check.line_count,
            }));
        } else {
            drop(journal);
        }

        serde_json::to_value(JsonRpcResponse::success(
            request_id,
            serde_json::json!({
                "recorded": true,
                "signal": format!("{:?}", signal).to_lowercase(),
                "persisted": persisted,
                "artifact": artifact_evidence,
            }),
        ))
        .unwrap()
    }

    /// Phase 1 评估闭环入口：反思文本 → 独立评分 → 固化判定
    ///
    /// 评分是确定性规则（src/reflect.rs），与 LLM 完全解耦——agent 无法刷分。
    /// threshold 可选，缺省 0.7（reflect::DEFAULT_THRESHOLD）。
    fn handle_reflect(
        &self,
        params: Option<serde_json::Value>,
        request_id: serde_json::Value,
    ) -> serde_json::Value {
        let text = params
            .as_ref()
            .and_then(|p| p.get("text"))
            .and_then(|t| t.as_str())
            .map(|s| s.to_string());
        let threshold = params
            .as_ref()
            .and_then(|p| p.get("threshold"))
            .and_then(|t| t.as_f64());

        let Some(text) = text else {
            return serde_json::to_value(JsonRpcError::invalid_params(
                request_id,
                "missing required field: text",
            ))
            .unwrap();
        };

        let report = crate::reflect::score_reflection(&text);
        let th = threshold.unwrap_or(crate::reflect::DEFAULT_THRESHOLD);
        let verdict = crate::reflect::verdict(&report, th);

        serde_json::to_value(JsonRpcResponse::success(
            request_id,
            serde_json::json!({
                "total": report.total,
                "items": report.items.iter().map(|i| serde_json::json!({
                    "name": i.name, "score": i.score, "weight": i.weight,
                })).collect::<Vec<_>>(),
                "threshold": th,
                "verdict": match verdict {
                    crate::reflect::Verdict::Solidify => "solidify",
                    crate::reflect::Verdict::Observe => "observe",
                },
            }),
        ))
        .unwrap()
    }

    /// 处理 SendMessage：接收消息 → 创建 Task → 调 LLM → 返回结果
    async fn handle_send_message(
        &self,
        params: Option<serde_json::Value>,
        request_id: serde_json::Value,
    ) -> serde_json::Value {
        // 解析参数
        let req: SendMessageRequest = match params.and_then(|p| serde_json::from_value(p).ok()) {
            Some(r) => r,
            None => {
                return serde_json::to_value(JsonRpcError::invalid_params(
                    request_id,
                    "missing or invalid SendMessage params",
                ))
                .unwrap();
            }
        };

        let task_id = req.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let context_id = format!("ctx-{}", &task_id[..8]);

        // 提取用户文本
        let user_text = req
            .message
            .parts
            .iter()
            .filter_map(|p| p.text.as_deref())
            .collect::<Vec<_>>()
            .join(" ");

        // 创建 Task
        self.task_store
            .create_task(task_id.clone(), context_id, req.message)
            .await;

        // 标记为 working
        self.task_store
            .update_status(&task_id, TaskState::working)
            .await;

        // === 核心：调 LLM ===
        let reply = self.query_llm(&task_id, &user_text).await;

        // agent 回复
        let agent_msg = Message {
            role: "assistant".into(),
            parts: vec![Part::text(&reply)],
            message_id: Some(Uuid::new_v4().to_string()),
        };

        let artifact = Artifact {
            parts: vec![Part::text(&reply)],
            name: Some("response".into()),
            last_chunk: Some(true),
        };

        self.task_store
            .add_reply(&task_id, agent_msg, vec![artifact])
            .await;

        // 标记为 completed
        self.task_store
            .update_status(&task_id, TaskState::completed)
            .await;

        // 获取完整 Task 并返回
        match self.task_store.get_task(&task_id).await {
            Some(task) => {
                let resp = SendMessageResponse::from_task(&task);
                serde_json::to_value(JsonRpcResponse::success(request_id, resp)).unwrap()
            }
            None => serde_json::to_value(JsonRpcError::internal(
                request_id,
                "task not found after creation",
            ))
            .unwrap(),
        }
    }

    /// 处理 GetTask：查询指定 Task 的状态和结果
    async fn handle_get_task(
        &self,
        params: Option<serde_json::Value>,
        request_id: serde_json::Value,
    ) -> serde_json::Value {
        let req: GetTaskRequest = match params.and_then(|p| serde_json::from_value(p).ok()) {
            Some(r) => r,
            None => {
                return serde_json::to_value(JsonRpcError::invalid_params(
                    request_id,
                    "missing or invalid GetTask params",
                ))
                .unwrap();
            }
        };

        match self.task_store.get_task(&req.id).await {
            Some(task) => {
                let resp = GetTaskResponse::from_task(&task);
                serde_json::to_value(JsonRpcResponse::success(request_id, resp)).unwrap()
            }
            None => serde_json::to_value(JsonRpcError::invalid_params(
                request_id,
                &format!("task not found: {}", req.id),
            ))
            .unwrap(),
        }
    }

    /// 处理 ListTasks（简化版，只返回 ID 列表）
    async fn handle_list_tasks(
        &self,
        _params: Option<serde_json::Value>,
        request_id: serde_json::Value,
    ) -> serde_json::Value {
        let result = serde_json::json!({
            "tasks": [],
            "nextPageToken": null,
        });
        serde_json::to_value(JsonRpcResponse::success(request_id, result)).unwrap()
    }
}

#[cfg(test)]
mod transport_scope_tests {
    use super::*;
    use crate::a2a::types::{TransportScope, TransportScope::*};

    #[test]
    fn test_scope_table_covers_full_dispatch_table() {
        // 单一事实源对齐：handle_request 分发表里每个方法都必须有 scope 归属
        for m in [
            "SendMessage",
            "message/send",
            "GetTask",
            "tasks/get",
            "ListTasks",
            "tasks/list",
            "Reflect",
            "reflection/score",
            "JournalRecord",
            "journal/record",
        ] {
            assert!(TransportScope::for_method(m).is_some(), "{m} unmapped");
        }
    }

    #[test]
    fn test_a2a_verbs_are_a2a_scope() {
        for m in ["SendMessage", "message/send", "GetTask", "tasks/get"] {
            assert_eq!(TransportScope::for_method(m), Some(A2a), "{m}");
        }
    }

    #[test]
    fn test_internal_verbs_are_internal_scope() {
        for m in [
            "Reflect",
            "reflection/score",
            "JournalRecord",
            "journal/record",
        ] {
            assert_eq!(TransportScope::for_method(m), Some(Internal), "{m}");
        }
    }

    #[test]
    fn test_unknown_method_has_no_scope() {
        assert_eq!(TransportScope::for_method("Nope"), None);
        assert_eq!(TransportScope::for_method("  "), None);
    }

    #[test]
    fn test_unknown_method_still_reaches_method_not_found() {
        // 未知方法不走 scope 门，保持 JSON-RPC method_not_found 语义
        let h = QBodyHandler::new(
            TaskStore::new(),
            crate::a2a::types::AgentCard {
                name: "t".into(),
                description: String::new(),
                url: None,
                provider: None,
                version: "0".into(),
                capabilities: None,
                default_input_modes: vec![],
                default_output_modes: vec![],
                skills: vec![],
                supported_interfaces: vec![],
            },
        );
        let out = tokio_test_block(h.handle_request("Nope", None, serde_json::json!(1)));
        assert!(out["error"]["code"].as_i64() == Some(-32601), "{out}");
    }

    #[test]
    fn test_internal_method_rejected_before_dispatch() {
        // golden：internal 方法经 A2A 通道调用，分发前结构化拒绝，handler 本体不触达
        let h = QBodyHandler::new(TaskStore::new(), test_agent_card());
        for m in [
            "JournalRecord",
            "journal/record",
            "Reflect",
            "reflection/score",
        ] {
            let out = tokio_test_block(h.handle_request(
                m,
                Some(serde_json::json!({"signal": "test", "source": "x", "suggestion": "y"})),
                serde_json::json!(7),
            ));
            assert_eq!(out["error"]["code"].as_i64(), Some(-32602), "{m}: {out}");
            let msg = out["error"]["message"].as_str().unwrap();
            assert!(
                msg.contains("internal-only") && msg.contains(m),
                "{m}: {msg}"
            );
        }
    }

    #[test]
    fn test_a2a_send_message_still_dispatches() {
        // 正路径：A2A 方法不被 scope 门拦截（进入正常 params 校验，非 scope 拒绝）
        let h = QBodyHandler::new(TaskStore::new(), test_agent_card());
        let out = tokio_test_block(h.handle_request("SendMessage", None, serde_json::json!(1)));
        let msg = out["error"]["message"].as_str().unwrap_or_default();
        assert!(!msg.contains("internal-only"), "scope gate leaked: {out}");
    }

    /// 单线程阻塞执行 async handler（测试内无 tokio runtime）
    fn tokio_test_block<F: std::future::Future>(fut: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime")
            .block_on(fut)
    }

    fn test_agent_card() -> crate::a2a::types::AgentCard {
        crate::a2a::types::AgentCard {
            name: "t".into(),
            description: String::new(),
            url: None,
            provider: None,
            version: "0".into(),
            capabilities: None,
            default_input_modes: vec![],
            default_output_modes: vec![],
            skills: vec![],
            supported_interfaces: vec![],
        }
    }
}
