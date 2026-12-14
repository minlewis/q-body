//! `journal record --json '<event>'` CLI 子命令（issue #235 方案 A / #243）。
//!
//! 背景：`Journal::persist_to_jsonl` 在全仓唯一的非测试调用点是
//! `handler.rs` 的 `handle_journal_record`，而该方法在 `TransportScope` 中是
//! `Internal`，经 A2A 端点调用会被结构化拒绝（-32602）；`main.rs` 既无 CLI
//! 子命令也无内部 binder。于是生产环境里 journal 的写入者为 0 ——
//! `QBODY_JOURNAL_PATH` 配了比不配报得更差（/health 从 degraded 变
//! unverified/unhealthy）。
//!
//! 本模块给 journal 一个进程内写入者：不经过 A2A 分发、不触发 LLM，
//! 直接 load -> record/record_loop -> persist_verified_to_jsonl -> 产物回查。
//!
//! 事件 JSON 形状与 `JournalRecord` RPC 一致：
//! `{"signal":"refactor|dedup|test|perf|bump","source":"...","suggestion":"...",
//!   "action":"...","verification":"..."}`（action/verification 可选）。
//!
//! 退出码语义沿用 usage.rs 词表：
//!   0  成功（落盘 + 回读一致 + 产物回查 Present）
//!   2  坏 JSON / 非法 signal / 缺 --json 载荷 / 未知参数（EXIT_USAGE）
//!   1  QBODY_JOURNAL_PATH 未配置，或 journal 不可读/损坏（EXIT_MISSING_RESOURCE）
//!   70 落盘或回读自验失败（EXIT_INTERNAL）
//!
//! 借鉴：yologdev/yoyo-evolve — 记忆新鲜度必须是真实写入的函数，不是重启时刻的函数。

use serde::Serialize;

use crate::artifact::{ArtifactVerdict, check_artifact};
use crate::journal::{EvolutionSignal, Journal};
use crate::usage::{CliError, EXIT_INTERNAL, EXIT_MISSING_RESOURCE, EXIT_USAGE};

/// 子命令根词（`main.rs` 的分发判据）
pub const SUBCMD: &str = "journal";
/// 子命令动词
pub const RECORD: &str = "record";
/// 事件载荷旗标
pub const JSON_FLAG: &str = "--json";
/// journal 落盘路径的环境变量（与 main.rs / handler.rs 同一键）
pub const JOURNAL_PATH_ENV: &str = "QBODY_JOURNAL_PATH";

pub const ERROR_BAD_JSON: &str = "journal event is not valid JSON";
pub const ERROR_MISSING_PAYLOAD: &str = "journal record requires --json '<event>' payload";
pub const ERROR_MISSING_SIGNAL: &str = "journal event requires a string 'signal' field";
pub const ERROR_MISSING_PATH: &str = "QBODY_JOURNAL_PATH is not configured";
pub const ERROR_UNREADABLE_JOURNAL: &str =
    "journal is unreadable or corrupted (resume-strict gate)";
pub const ERROR_PERSIST_VERIFY: &str =
    "persist verification failed: readback mismatch or artifact missing";

/// 解析后的单条事件输入（与 JournalRecord RPC 同构）
#[derive(Debug, Clone, PartialEq)]
pub struct JournalEventInput {
    pub signal: EvolutionSignal,
    pub source: String,
    pub suggestion: String,
    pub action: Option<String>,
    pub verification: Option<String>,
}

/// 成功时的 stdout 结构化回执（单一事实源，contract 测试断言对象）
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct JournalRecordOutcome {
    pub recorded: bool,
    pub signal: String,
    pub persisted: bool,
    pub events_before: usize,
    pub events_after: usize,
    pub path: String,
    pub line_count: usize,
}

fn err(error: impl Into<String>, rejected: Vec<String>, exit_code: i32) -> CliError {
    CliError {
        error: error.into(),
        rejected_args: rejected,
        exit_code,
    }
}

/// 解析 argv（含打头的 `journal`）。只认 `journal record --json <payload>`
/// 与 `--json=<payload>` 两种形态；其余一律结构化拒绝（fail-loud，不静默吞参）。
pub fn parse_args(args: &[String]) -> Result<String, CliError> {
    if args.len() < 2 || args[1] != RECORD {
        return Err(err(
            format!("journal subcommand must be: {RECORD}"),
            args.to_vec(),
            EXIT_USAGE,
        ));
    }
    let mut payload: Option<String> = None;
    let mut i = 2;
    while i < args.len() {
        let a = &args[i];
        if a == JSON_FLAG {
            let Some(v) = args.get(i + 1) else {
                return Err(err(ERROR_MISSING_PAYLOAD, vec![a.clone()], EXIT_USAGE));
            };
            payload = Some(v.clone());
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("--json=") {
            payload = Some(v.to_string());
            i += 1;
            continue;
        }
        return Err(err(
            format!("unknown argument for journal {RECORD}"),
            vec![a.clone()],
            EXIT_USAGE,
        ));
    }
    payload.ok_or_else(|| err(ERROR_MISSING_PAYLOAD, args.to_vec(), EXIT_USAGE))
}

/// 解析事件 JSON：signal 必须落在 EVOLUTION_SIGNALS 闭集内；source / suggestion
/// 缺省语义与 handler.rs 的 JournalRecord 路径一致（"unknown" / ""）。
pub fn parse_payload(payload: &str) -> Result<JournalEventInput, CliError> {
    let val: serde_json::Value = serde_json::from_str(payload)
        .map_err(|e| err(format!("{ERROR_BAD_JSON}: {e}"), Vec::new(), EXIT_USAGE))?;
    let obj = val.as_object().ok_or_else(|| {
        err(
            format!("{ERROR_BAD_JSON}: expected an object"),
            Vec::new(),
            EXIT_USAGE,
        )
    })?;
    let raw_signal = obj
        .get("signal")
        .and_then(|v| v.as_str())
        .ok_or_else(|| err(ERROR_MISSING_SIGNAL, Vec::new(), EXIT_USAGE))?;
    let signal = EvolutionSignal::from_vocab(raw_signal).ok_or_else(|| {
        err(
            format!("signal must be one of: {}", EvolutionSignal::vocab_hint()),
            vec![raw_signal.to_string()],
            EXIT_USAGE,
        )
    })?;
    let source = obj
        .get("source")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown")
        .to_string();
    let suggestion = obj
        .get("suggestion")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let action = obj.get("action").and_then(|v| v.as_str()).map(String::from);
    let verification = obj
        .get("verification")
        .and_then(|v| v.as_str())
        .map(String::from);
    Ok(JournalEventInput {
        signal,
        source,
        suggestion,
        action,
        verification,
    })
}

/// 落盘路径：未设置 / 空串 / 纯空白都按「未配置」处理（同 10-19 lookup_api_key 判例），
/// 空串路径不许冒充成合法配置。
pub fn journal_path_from_env() -> Option<String> {
    match std::env::var(JOURNAL_PATH_ENV) {
        Ok(p) if !p.trim().is_empty() => Some(p),
        _ => None,
    }
}

fn emit_err(e: CliError) -> i32 {
    eprintln!(
        "{}",
        serde_json::to_string_pretty(&e).unwrap_or_else(|_| {
            format!(
                "{{\"error\":\"{}\",\"exit_code\":{}}}",
                e.error, e.exit_code
            )
        })
    );
    e.exit_code
}

/// 子命令入口：返回进程退出码（调用方 `std::process::exit`）。
pub fn run(args: &[String]) -> i32 {
    let payload = match parse_args(args) {
        Ok(p) => p,
        Err(e) => return emit_err(e),
    };
    let ev = match parse_payload(&payload) {
        Ok(e) => e,
        Err(e) => return emit_err(e),
    };
    let Some(path) = journal_path_from_env() else {
        return emit_err(err(
            ERROR_MISSING_PATH,
            vec![JOURNAL_PATH_ENV.to_string()],
            EXIT_MISSING_RESOURCE,
        ));
    };

    // Resume-strict gate：先验既有 journal 可读自洽，损坏即停 ——
    // 绝不在损坏文件上「load 静默跳过坏行 + 重写」把原记录冲掉。
    if let Err(reason) = Journal::verify_resume_strict(&path) {
        return emit_err(err(
            format!("{ERROR_UNREADABLE_JOURNAL}: {reason}"),
            vec![path],
            EXIT_MISSING_RESOURCE,
        ));
    }
    let mut journal = match Journal::load_from_jsonl(&path) {
        Ok(j) => j,
        Err(e) => {
            return emit_err(err(
                format!("{ERROR_UNREADABLE_JOURNAL}: {e}"),
                vec![path],
                EXIT_MISSING_RESOURCE,
            ));
        }
    };

    let events_before = journal.total_events();
    match (&ev.action, &ev.verification) {
        (Some(a), Some(v)) => journal.record_loop(
            ev.signal.clone(),
            ev.source.clone(),
            ev.suggestion.clone(),
            a.clone(),
            v.clone(),
        ),
        _ => journal.record(ev.signal.clone(), ev.source.clone(), ev.suggestion.clone()),
    }

    let verified = match journal.persist_verified_to_jsonl(&path) {
        Ok(v) => v,
        Err(e) => {
            return emit_err(err(
                format!("{ERROR_PERSIST_VERIFY}: {e}"),
                vec![path],
                EXIT_INTERNAL,
            ));
        }
    };
    // executed-artifact 回查（yoyo Day 214）：回读一致还不够，产物本体必须真实存在
    let check = check_artifact(&path, 1);
    if !(verified && check.verdict == ArtifactVerdict::Present) {
        return emit_err(err(ERROR_PERSIST_VERIFY, vec![path], EXIT_INTERNAL));
    }

    let outcome = JournalRecordOutcome {
        recorded: true,
        signal: ev.signal.as_str().to_string(),
        persisted: true,
        events_before,
        events_after: journal.total_events(),
        path,
        line_count: check.line_count,
    };
    println!(
        "{}",
        serde_json::to_string(&outcome).unwrap_or_else(|_| "{}".to_string())
    );
    0
}
