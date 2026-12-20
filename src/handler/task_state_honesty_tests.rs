//! 任务状态诚实性测试（issue #231）：失败不得被记成 completed
//!
//! 从 handler.rs 拆出以控制单文件行数（TAO 真硬线 单文件 ≤500）。
//! `mod task_state_honesty_tests` 在 handler.rs 里以 `#[path]` 声明，
//! 故此处 `use super::*` 指向 handler 模块（可访问私有 DEFAULT_LLM_PROVIDERS / QBodyHandler）。

use super::*;
use crate::a2a::types::{AgentCard, TaskState};

/// 单线程阻塞执行 async handler（测试内无 tokio runtime）
fn block<F: std::future::Future>(fut: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("test runtime")
        .block_on(fut)
}

fn card() -> AgentCard {
    AgentCard {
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

/// 清空 provider key，让 provider 链跳过全部条目（零网络调用），从而必然返回 Err。
/// 恢复时按调用方持有的旧值原样还原。
///
/// edition 2024 起 env 变异为 unsafe；本测试对这两个 key 独占，
/// 与既有 cost / gate_audit 测试同款写法。
struct BlankKeys {
    previous: Vec<(&'static str, Option<String>)>,
}

impl BlankKeys {
    fn set() -> Self {
        let previous = DEFAULT_LLM_PROVIDERS
            .iter()
            .map(|p| {
                let old = std::env::var(p.api_key_env).ok();
                #[allow(unused_unsafe)]
                unsafe {
                    std::env::set_var(p.api_key_env, " ");
                }
                (p.api_key_env, old)
            })
            .collect();
        Self { previous }
    }
}

impl Drop for BlankKeys {
    fn drop(&mut self) {
        for (key, old) in self.previous.drain(..) {
            #[allow(unused_unsafe)]
            unsafe {
                match old {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

#[test]
fn test_provider_chain_failure_marks_task_failed_not_completed() {
    let _keys = BlankKeys::set();
    let h = QBodyHandler::new(TaskStore::new(), card());

    let out = block(h.handle_request(
        "SendMessage",
        Some(serde_json::json!({
            "id": "task-fail-231",
            "message": {
                "role": "user",
                "parts": [{"text": "hello"}]
            }
        })),
        serde_json::json!(1),
    ));

    // 响应层：状态必须是 failed，不是 completed
    let state = out["result"]["status"]["state"].as_str().unwrap_or_default();
    assert_eq!(state, "failed", "provider chain failure reported as: {out}");

    // 存储层：GetTask 回读同样是 failed（状态真落进了 store，不只是响应层修饰）
    let readback = block(h.handle_request(
        "GetTask",
        Some(serde_json::json!({"id": "task-fail-231"})),
        serde_json::json!(2),
    ));
    assert_eq!(
        readback["result"]["status"]["state"].as_str(),
        Some("failed"),
        "stored task state lied: {readback}"
    );

    // 失败不等于空白回复：错误文本仍在 artifacts[0] 里（WebUI 读这个字段）
    let text = readback["result"]["artifacts"][0]["parts"][0]["text"]
        .as_str()
        .unwrap_or_default();
    assert!(
        !text.is_empty(),
        "failed task lost its reply text: {readback}"
    );
}

#[test]
fn test_fail_task_writes_status_history_and_artifact() {
    // store 层：fail_task 不再写孤儿状态——status/history/artifacts 三处同源
    let store = TaskStore::new();
    block(async {
        store
            .create_task(
                "t1".into(),
                "ctx-1".into(),
                Message {
                    role: "user".into(),
                    parts: vec![Part::text("hi")],
                    message_id: None,
                },
            )
            .await;
        store.fail_task("t1", "boom").await;
        let task = store.get_task("t1").await.expect("task exists");
        assert_eq!(task.status.state, TaskState::failed);
        assert!(task
            .artifacts
            .as_ref()
            .and_then(|a| a.first())
            .and_then(|a| a.parts.first())
            .and_then(|p| p.text.as_deref())
            .is_some_and(|t| t == "boom"));
        // history: 用户消息 + 错误消息
        assert_eq!(task.history.as_ref().map(|h| h.len()), Some(2));
    });
}

#[test]
fn test_generated_task_id_is_readback_able_on_failure() {
    // 缺 id 时 task_id 由 uuid 生成——失败路径也必须写进 store（否则 GetTask 查不到）
    let _keys = BlankKeys::set();
    let h = QBodyHandler::new(TaskStore::new(), card());
    let out = block(h.handle_request(
        "SendMessage",
        Some(serde_json::json!({
            "message": {"role": "user", "parts": [{"text": "hi"}]}
        })),
        serde_json::json!(3),
    ));
    let id = out["result"]["id"]
        .as_str()
        .unwrap_or_default()
        .to_string();
    assert!(!id.is_empty(), "no task id in response: {out}");
    let readback = block(h.handle_request(
        "GetTask",
        Some(serde_json::json!({"id": id})),
        serde_json::json!(4),
    ));
    assert_eq!(
        readback["result"]["status"]["state"].as_str(),
        Some("failed"),
        "{readback}"
    );
}
