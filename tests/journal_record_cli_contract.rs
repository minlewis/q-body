//! Contract test：`q-body journal record --json '<event>'` 子命令（issue #243）。
//!
//! 跑真二进制（CARGO_BIN_EXE_q-body），写临时文件 -> 回读 JSONL -> 断言事件字段，
//! 并钉住：追加而非覆盖、坏 JSON 退出码、缺 QBODY_JOURNAL_PATH 退出码、
//! 损坏 journal 不被覆写（resume-strict gate）。
//!
//! 借鉴：yologdev/yoyo-evolve — 记忆新鲜度必须是真实写入的函数，不是重启时刻的函数。

use std::path::PathBuf;
use std::process::Command;

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_q-body")
}

/// 每条测试独占的临时目录（不引 tempfile 依赖，TAO 依赖硬线）。
struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "qbody-journal-cli-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).expect("create temp dir");
        TempDir { path }
    }

    fn journal(&self) -> String {
        self.path
            .join("journal.jsonl")
            .to_string_lossy()
            .to_string()
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn run_cli(args: &[&str], journal_path: Option<&str>) -> std::process::Output {
    let mut cmd = Command::new(bin());
    cmd.args(args);
    cmd.env_remove("QBODY_JOURNAL_PATH");
    if let Some(p) = journal_path {
        cmd.env("QBODY_JOURNAL_PATH", p);
    }
    cmd.output().expect("run q-body binary")
}

#[test]
fn record_writes_event_and_appends_on_second_call() {
    let dir = TempDir::new("append");
    let path = dir.journal();

    // 第一次调用：journal 文件尚不存在，事件应为唯一一条 events 行
    let out1 = run_cli(
        &[
            "journal",
            "record",
            "--json",
            r#"{"signal":"refactor","source":"unit-test","suggestion":"split module"}"#,
        ],
        Some(&path),
    );
    assert_eq!(
        out1.status.code(),
        Some(0),
        "first call should exit 0; stderr={}",
        String::from_utf8_lossy(&out1.stderr)
    );
    let stdout1 = String::from_utf8_lossy(&out1.stdout);
    let receipt1: serde_json::Value = serde_json::from_str(stdout1.trim()).expect("receipt json");
    assert_eq!(receipt1["recorded"], true);
    assert_eq!(receipt1["persisted"], true);
    assert_eq!(receipt1["signal"], "refactor");
    assert_eq!(receipt1["events_before"], 0);
    assert_eq!(receipt1["events_after"], 1);

    // 真产物回读：第一行是事件 JSON，字段逐个断言
    let content1 = std::fs::read_to_string(&path).expect("journal file must exist");
    let lines1: Vec<&str> = content1.lines().filter(|l| !l.trim().is_empty()).collect();
    let first: serde_json::Value = serde_json::from_str(lines1[0]).expect("event line json");
    assert_eq!(first["signal"], "Refactor");
    assert_eq!(first["source"], "unit-test");
    assert_eq!(first["suggestion"], "split module");
    assert!(first["timestamp"].is_string());
    assert!(!lines1.is_empty());

    // 第二次调用（--json= 形态 + action/verification 走 record_loop）：
    // 必须追加，不是覆盖
    let out2 = run_cli(
        &[
            "journal",
            "record",
            r#"--json={"signal":"test","source":"unit-test","suggestion":"add test","action":"did it","verification":"cargo test ok"}"#,
        ],
        Some(&path),
    );
    assert_eq!(
        out2.status.code(),
        Some(0),
        "second call should exit 0; stderr={}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let receipt2: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out2.stdout).trim()).expect("receipt json");
    assert_eq!(receipt2["events_before"], 1);
    assert_eq!(receipt2["events_after"], 2);

    let content2 = std::fs::read_to_string(&path).expect("journal file must exist");
    let event_lines: Vec<&str> = content2
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter(|l| l.contains("\"signal\""))
        .collect();
    assert_eq!(
        event_lines.len(),
        2,
        "second call must append, not overwrite"
    );
    let second: serde_json::Value = serde_json::from_str(event_lines[1]).expect("event2 json");
    assert_eq!(second["signal"], "Test");
    assert_eq!(second["action"], "did it");
    assert_eq!(second["verification"], "cargo test ok");
}

#[test]
fn bad_json_exits_with_usage_code_and_writes_nothing() {
    let dir = TempDir::new("badjson");
    let path = dir.journal();
    let out = run_cli(&["journal", "record", "--json", "{not-json"], Some(&path));
    assert_eq!(out.status.code(), Some(2));
    let err: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&out.stderr).trim())
        .expect("structured stderr error body");
    assert_eq!(err["exit_code"], 2);
    assert!(
        !std::path::Path::new(&path).exists(),
        "bad payload must not create the journal file"
    );
}

#[test]
fn unknown_signal_exits_with_usage_code() {
    let dir = TempDir::new("badsignal");
    let path = dir.journal();
    let out = run_cli(
        &[
            "journal",
            "record",
            "--json",
            r#"{"signal":"nope","source":"x"}"#,
        ],
        Some(&path),
    );
    assert_eq!(out.status.code(), Some(2));
    let err: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&out.stderr).trim())
        .expect("structured stderr error body");
    assert_eq!(err["exit_code"], 2);
    assert!(err["error"].as_str().unwrap_or("").contains("signal"));
}

#[test]
fn missing_journal_path_exits_with_missing_resource_code() {
    let out = run_cli(
        &[
            "journal",
            "record",
            "--json",
            r#"{"signal":"bump","source":"x"}"#,
        ],
        None,
    );
    assert_eq!(out.status.code(), Some(1));
    let err: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&out.stderr).trim())
        .expect("structured stderr error body");
    assert_eq!(err["exit_code"], 1);
}

#[test]
fn corrupted_journal_is_not_overwritten() {
    let dir = TempDir::new("corrupt");
    let path = dir.journal();
    std::fs::write(&path, "{ this is not valid json\n").expect("seed corrupt journal");
    let before = std::fs::read_to_string(&path).unwrap();

    let out = run_cli(
        &[
            "journal",
            "record",
            "--json",
            r#"{"signal":"perf","source":"x"}"#,
        ],
        Some(&path),
    );
    assert_eq!(
        out.status.code(),
        Some(1),
        "corrupt journal must fail closed"
    );
    let after = std::fs::read_to_string(&path).unwrap();
    assert_eq!(before, after, "corrupt journal must be left untouched");
}
