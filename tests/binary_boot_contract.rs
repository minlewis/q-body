//! 真二进制启动契约测试。
//!
//! 借鉴：yologdev/yoyo-evolve — Day 294 PTY 边界测试（bug 长在层缝里，单测看不见）
//! → q-body 的 exit-code 接线、axum 路由表、resume-strict gate 的启动顺序，
//! 只有真启 `q-body` 二进制才证伪得了。
//!
//! 零新依赖：HTTP/1.1 用 std TcpStream 手写，不引 reqwest。
//! 生产 CLI 只认 `--port=N`（分离形式 `--port N` 保持默认端口，见 usage::parse_arg）。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_q-body");

/// 拿一个刚释放的空闲端口（bind :0 → 读端口 → 立即释放）。
fn free_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    let port = l.local_addr().expect("local_addr").port();
    drop(l);
    port
}

/// 手写一次 HTTP/1.1 请求（Connection: close），返回完整响应文本。
fn http(port: u16, method: &str, path: &str, body: Option<&str>) -> Option<String> {
    let mut s = TcpStream::connect(("127.0.0.1", port)).ok()?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(3)));
    let payload = body.unwrap_or("");
    let req = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{payload}",
        payload.len()
    );
    s.write_all(req.as_bytes()).ok()?;
    let mut buf = String::new();
    s.read_to_string(&mut buf).ok()?;
    Some(buf)
}

fn split_body(resp: &str) -> &str {
    resp.split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .expect("HTTP 响应应有头体分隔")
}

#[test]
fn boot_contract_health_and_unknown_method() {
    let port = free_port();
    let mut child = Command::new(BIN)
        .arg(format!("--port={port}"))
        .env_remove("QBODY_JOURNAL_PATH")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn q-body");

    // 轮询到 200：宽限 2s，不盲睡（每次 connect/read 自带超时）
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut health = None;
    while Instant::now() < deadline {
        if let Some(resp) = http(port, "GET", "/health", None) {
            if resp.starts_with("HTTP/1.1 200") {
                health = Some(resp);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let health = health.expect("GET /health 应在 2s 内返回 200");

    let json: serde_json::Value =
        serde_json::from_str(split_body(&health)).expect("health body 应为合法 JSON");
    assert!(
        json["uptime_secs"].is_u64(),
        "health 响应应含数字 uptime_secs: {health}"
    );

    // 未知 method → JSON-RPC error -32601
    let rpc = r#"{"jsonrpc":"2.0","id":7,"method":"no/such-method","params":{}}"#;
    let resp = http(port, "POST", "/a2a/jsonrpc", Some(rpc)).expect("POST /a2a/jsonrpc");
    let out: serde_json::Value =
        serde_json::from_str(split_body(&resp)).expect("jsonrpc body 应为合法 JSON");
    assert_eq!(out["error"]["code"].as_i64(), Some(-32601), "{out}");

    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn boot_contract_resume_strict_exits_1() {
    let port = free_port();
    let path = format!("/tmp/q_body_resume_strict_{}.jsonl", std::process::id());
    std::fs::write(&path, "{\"ok\":1}\nNOT JSON GARBAGE\n").expect("write corrupt journal");

    let out = Command::new(BIN)
        .arg(format!("--port={port}"))
        .env("QBODY_JOURNAL_PATH", &path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .expect("run q-body against corrupt journal");

    let _ = std::fs::remove_file(&path);

    assert_eq!(
        out.status.code(),
        Some(1),
        "resume-strict gate 应以 EXIT_MISSING_RESOURCE=1 退出"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("resume-strict gate"),
        "stderr 应含 resume-strict gate: {stderr}"
    );
}
