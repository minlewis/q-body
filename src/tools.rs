//! tools.rs — 真实工具执行层（agent 对环境采取行动的「手」）
//!
//! TAO 三问：
//! 1. 接线了吗？→ 是，dispatch_tool 被 agent loop 调用，真跑 shell/读文件。
//! 2. 能进 SOUL.md 吗？→ 不能，进程执行/超时/截断是代码逻辑，LLM 无法保证隔离。
//! 3. 损掉了什么？→ 命令执行白名单 + 超时 + 输出截断 + 复用 validator 安全网，
//!    砍掉了「任意 shell 直通」这个最危险能力，换成显式安全工具。
//!
//! 第一版（运维手）只给最小工具，范围驱动，不做通用 shell。

use crate::validator::command as safety;
use serde_json::json;
use std::process::Command;
use tokio::time::{Duration, timeout};

/// 单次命令执行上限（秒）——防止挂死/无限输出型命令。
const CMD_TIMEOUT_SECS: u64 = 15;
/// 工具输出回喂 LLM 的字符上限——防爆 prompt（复用 clamp 哲学）。
const OUTPUT_CLAMP_CHARS: usize = 4000;

/// 工具结果三态分类（issue #140）。
/// 空匹配是合法成功（grep 无命中 / 空文件），路径缺失与不可读是错误——
/// 三者不可混为一个「空结果 exit 0」（借鉴 yoyo Day 221 grep 语义诚实化）。
#[derive(Debug, PartialEq, Eq)]
pub enum ToolResultKind {
    /// 合法成功但零结果。
    EmptyMatch,
    /// 路径不存在 → 错误。
    PathMissing,
    /// 存在但读不了（权限/目录/编码等）→ 错误。
    Unreadable,
}

/// io::Error → 三态：NotFound 归路径缺失，其余（PermissionDenied /
/// IsADirectory / InvalidData…）归不可读。失败路径必须可区分，不许全折叠。
pub fn classify_io_error(e: &std::io::Error) -> ToolResultKind {
    match e.kind() {
        std::io::ErrorKind::NotFound => ToolResultKind::PathMissing,
        _ => ToolResultKind::Unreadable,
    }
}

/// 非零退出 + 零输出的诚实语义：退出码如实呈现，不许称「成功」。
/// exit=0 无输出是合法空结果；exit!=0 无输出必须显式标为非零退出。
pub fn empty_output_verdict(exit_code: i32) -> String {
    if exit_code == 0 {
        "(命令完成，exit=0，无输出——空结果是合法结果)".to_string()
    } else {
        format!(
            "(exit={exit_code}，非零退出且无输出——如 grep 无命中属空匹配，其余需结合退出码判断失败)"
        )
    }
}

/// 声明给 LLM 的工具 schema（OpenAI function-calling 格式）。
pub fn tool_specs() -> serde_json::Value {
    json!([
        {
            "type": "function",
            "function": {
                "name": "run_readonly",
                "description": "在服务器上执行一条只读排查命令（运维巡检用）。允许: systemctl status/is-active, journalctl, ps, pgrep, ss, df, du, free, uptime, ls, cat, head, tail, grep, curl(GET), stat, who, date。禁止任何修改/删除/重启写操作。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "要执行的完整 shell 命令"}
                    },
                    "required": ["command"]
                }
            }
        },
        {
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "读取服务器上某个文本文件的内容（最多前 4000 字符）。",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "path": {"type": "string", "description": "文件绝对路径"}
                    },
                    "required": ["path"]
                }
            }
        }
    ])
}

/// run_readonly 允许的命令前缀（首个可执行词）。
/// 显式白名单：只放行只读排查工具，写操作一律拒绝。
const ALLOWED_BINS: &[&str] = &[
    "systemctl",
    "journalctl",
    "ps",
    "pgrep",
    "ss",
    "df",
    "du",
    "free",
    "uptime",
    "ls",
    "cat",
    "head",
    "tail",
    "grep",
    "stat",
    "who",
    "date",
    "hostname",
    "uname",
    "id",
];

/// run_readonly 即使 bin 合法，也拦截这些明显带写语义的参数/子命令。
const WRITE_PATTERNS: &[&str] = &[
    "rm ",
    "mv ",
    "cp ",
    ">",
    ">>",
    "&& rm",
    "mkfs",
    "dd ",
    "shutdown",
    "reboot",
    "halt",
    "poweroff",
    "kill",
    "killall",
    "pkill",
    "chmod",
    "chown",
    "mkdir",
    "touch",
    "truncate",
    "systemctl restart",
    "systemctl stop",
    "systemctl disable",
    "systemctl start",
    "systemctl enable",
    "systemctl reset-failed",
];

fn first_token(command: &str) -> String {
    command
        .trim()
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

/// 归一化 + env 泄漏谓词实现搬去 `envgate` 模块（本文件已近 TAO 单文件 ≤500 硬线）。
use crate::envgate::{normalize_words, ps_reveals_environment, reads_proc_environ};

/// 白名单 + 写模式 + rm-rf 安全网三重闸。任一不过即拒绝（不执行）。
fn validate_readonly(command: &str) -> Result<(), String> {
    let bin = first_token(command);
    if !ALLOWED_BINS.contains(&bin.as_str()) {
        return Err(format!(
            "拒绝执行：`{bin}` 不在只读白名单内。允许: {}",
            ALLOWED_BINS.join(", ")
        ));
    }
    // systemctl 单独再查子命令（ALLOWED_BINS 有 systemctl，但只准只读子命令）
    for pat in WRITE_PATTERNS {
        if command.contains(pat) {
            return Err(format!(
                "拒绝执行：检测到写/危险操作片段 `{pat}`。本工具仅允许只读排查。"
            ));
        }
    }
    // 环境泄漏闸（2026-12-04，实测先于修复）：`ps` 的 env 揭示形态与 /proc 环境原文，
    // 二者都把 provider key 打进 stdout → handler.rs 原样进 messages[role=tool] → POST 第三方 provider。
    let words = normalize_words(command);
    if ps_reveals_environment(&words) {
        return Err(
            "拒绝执行：`ps` 的环境揭示形态（含 `e` 的 BSD 选项词，如 e/ew/eww/axeww）会直出进程环境变量\
             （含 provider API key）。改用 `ps aux` / `ps -ef` / `ps -o pid,args` 等无 env 形态"
                .to_string(),
        );
    }
    if reads_proc_environ(&words) {
        return Err(
            "拒绝执行：禁止读取 `/proc/<pid>/environ`（进程环境原文含凭据）。\
             需要进程信息请用 ps/pgrep，需要环境配置请查配置文件"
                .to_string(),
        );
    }
    // 复用既有 rm-rf 空变量/危险根检测（纵深防御）
    if let Err(e) = safety::scan_rm_command(command) {
        return Err(e.to_string());
    }
    Ok(())
}

fn clamp_output(s: String) -> String {
    if s.chars().count() <= OUTPUT_CLAMP_CHARS {
        s
    } else {
        let head: String = s.chars().take(OUTPUT_CLAMP_CHARS).collect();
        format!("{head}\n...[输出已截断，超过 {OUTPUT_CLAMP_CHARS} 字符]")
    }
}

/// 分发并执行一次工具调用，返回回喂给 LLM 的结果字符串。
pub async fn dispatch(name: &str, args: &serde_json::Value) -> String {
    match name {
        "run_readonly" => {
            let Some(command) = args.get("command").and_then(|v| v.as_str()) else {
                return "工具错误：缺少 command 参数".to_string();
            };
            if let Err(rej) = validate_readonly(command) {
                return format!("⛔ 安全拦截（未执行）：{rej}");
            }
            run_shell(command).await
        }
        "read_file" => {
            let Some(path) = args.get("path").and_then(|v| v.as_str()) else {
                return "工具错误：缺少 path 参数".to_string();
            };
            match tokio::fs::read_to_string(path).await {
                Ok(content) => clamp_output(content),
                // 三态诚实分类（issue #140）：路径不存在 ≠ 不可读，错误消息可区分
                Err(e) => match classify_io_error(&e) {
                    ToolResultKind::PathMissing => {
                        format!("读取失败（路径不存在）：{path}")
                    }
                    _ => format!("读取失败（不可读：{}）：{path}", e),
                },
            }
        }
        other => format!("工具错误：未知工具 `{other}`"),
    }
}

async fn run_shell(command: &str) -> String {
    let cmd = command.to_string();
    let result = timeout(Duration::from_secs(CMD_TIMEOUT_SECS), async move {
        tokio::task::spawn_blocking(move || Command::new("bash").arg("-c").arg(&cmd).output()).await
    })
    .await;

    match result {
        Err(_) => format!("超时：命令执行超过 {CMD_TIMEOUT_SECS}s，已终止"),
        Ok(Err(join_err)) => format!("执行失败：{join_err}"),
        Ok(Ok(Ok(out))) => {
            let mut combined = String::new();
            combined.push_str(&String::from_utf8_lossy(&out.stdout));
            let stderr = String::from_utf8_lossy(&out.stderr);
            if !stderr.trim().is_empty() {
                if !combined.is_empty() {
                    combined.push('\n');
                }
                combined.push_str("[stderr]\n");
                combined.push_str(&stderr);
            }
            if combined.trim().is_empty() {
                // issue #140：非零退出 + 无输出不许谎报「成功退出」——诚实呈现退出码语义
                combined = empty_output_verdict(out.status.code().unwrap_or(-1));
            } else if !out.status.success() {
                combined = format!("exit={}\n{combined}", out.status.code().unwrap_or(-1));
            }
            clamp_output(combined)
        }
        Ok(Ok(Err(e))) => format!("执行失败：{e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn readonly_runs_df() {
        let out = dispatch("run_readonly", &json!({"command": "df -h /"})).await;
        assert!(out.contains("/") || out.contains("Filesystem"));
    }

    #[tokio::test]
    async fn rejects_non_whitelisted_bin() {
        let out = dispatch("run_readonly", &json!({"command": "python3 -c 'print(1)'"})).await;
        assert!(out.contains("安全拦截"));
    }

    #[tokio::test]
    async fn rejects_write_even_with_allowed_bin() {
        let out = dispatch(
            "run_readonly",
            &json!({"command": "systemctl restart nginx"}),
        )
        .await;
        assert!(out.contains("安全拦截"));
    }

    #[tokio::test]
    async fn rejects_redirect() {
        let out = dispatch("run_readonly", &json!({"command": "ls > /tmp/x"})).await;
        assert!(out.contains("安全拦截"));
    }

    #[tokio::test]
    async fn read_file_works() {
        let out = dispatch("read_file", &json!({"path": "/etc/hostname"})).await;
        assert!(!out.trim().is_empty());
    }

    #[tokio::test]
    async fn read_file_missing_reports_error() {
        let out = dispatch("read_file", &json!({"path": "/nonexistent-xyz-123"})).await;
        assert!(out.contains("读取失败"));
    }

    // ---- issue #140：三态诚实分类，失败路径测试钉死 ----

    #[test]
    fn io_error_not_found_is_path_missing() {
        let e = std::fs::read_to_string("/nonexistent-xyz-123").unwrap_err();
        assert_eq!(classify_io_error(&e), ToolResultKind::PathMissing);
    }

    #[test]
    fn io_error_directory_is_unreadable_not_missing() {
        // 目录存在但 read_to_string 读不了 → Unreadable，不得折叠进 PathMissing
        let e = std::fs::read_to_string("/tmp").unwrap_err();
        assert_eq!(classify_io_error(&e), ToolResultKind::Unreadable);
    }

    #[tokio::test]
    async fn read_file_missing_says_path_missing() {
        let out = dispatch("read_file", &json!({"path": "/nonexistent-xyz-123"})).await;
        assert!(out.contains("路径不存在"), "got: {out}");
        assert!(!out.contains("不可读"), "got: {out}");
    }

    #[tokio::test]
    async fn read_file_directory_says_unreadable() {
        let out = dispatch("read_file", &json!({"path": "/tmp"})).await;
        assert!(out.contains("不可读"), "got: {out}");
        assert!(!out.contains("路径不存在"), "got: {out}");
    }

    #[test]
    fn zero_exit_no_output_is_empty_match_not_success_lie() {
        let v = empty_output_verdict(0);
        assert!(v.contains("exit=0") && v.contains("合法"), "got: {v}");
        assert!(!v.contains("成功退出"), "不许谎报成功: {v}");
    }

    #[test]
    fn nonzero_exit_no_output_is_not_reported_as_success() {
        // grep 无命中 exit=1 + 零输出的旧实现会打出「命令成功退出，exit=1」——语义自欺
        let v = empty_output_verdict(1);
        assert!(v.contains("exit=1") && v.contains("非零退出"), "got: {v}");
        assert!(!v.contains("成功"), "不许谎报成功: {v}");
    }

    #[tokio::test]
    async fn grep_no_match_reports_nonzero_exit_honestly() {
        // 端到端失败路径：真实 shell 探针，exit=1 零输出不得含「成功」
        let out = dispatch(
            "run_readonly",
            &json!({"command": "grep -c zzzzqqqq /etc/hostname"}),
        )
        .await;
        assert!(!out.contains("成功"), "got: {out}");
        assert!(out.contains("exit=1"), "got: {out}");
    }

    #[test]
    fn first_token_strips_path() {
        assert_eq!(first_token("/usr/bin/ls -la"), "ls");
        assert_eq!(first_token("df -h"), "df");
    }

    // ---- 2026-12-04 环境泄漏闸：先 RED 后修（reproduce FIRST，SOUL §25）----
    //
    // 实测基线（本机真跑，判据=真实 secret VALUE 到达 stdout，非仅出现变量名）：
    //   LEAK: `ps eww -C q-body` / `ps -C q-body eww` / `ps e -C q-body` /
    //         `ps ew` / `ps axeww` / `ps -C q-body axeww` / `cat /proc/<pid>/environ`
    //   SAFE: `ps aux` / `ps -ef` / `ps -e` / `ps -o pid,args -C q-body`
    //   ⇒ 判别子是 **BSD 式无横线选项词里的 `e`**（`-e`=全进程、无 env，不泄漏）。
    //   另注：`env`/`printenv` 本就不在白名单，`/proc/*/environ` 才是 cat 可达的真缺口。

    #[test]
    fn ps_env_reveal_forms_rejected() {
        for cmd in [
            "ps eww -C q-body",
            "ps -C q-body eww",
            "ps e -C q-body",
            "ps ew -C q-body",
            "ps axeww",
            "ps -C q-body axeww",
            "ps xeww",
        ] {
            assert!(validate_readonly(cmd).is_err(), "应拒绝环境揭示形态: {cmd}");
        }
    }

    #[test]
    fn ps_env_reveal_survives_whitespace_and_quote_forms() {
        // 归一层：多空格 / TAB / 引号包裹不得绕过（对齐 #1202 wrapper 词表纪律）
        for cmd in ["ps   eww", "ps\teww", "ps 'eww' -C q-body", "ps \"e\"ww"] {
            assert!(validate_readonly(cmd).is_err(), "归一化后仍应拒绝: {cmd}");
        }
    }

    #[test]
    fn ps_plain_forms_not_false_positive() {
        // 实测 SAFE 的形态必须继续放行，否则闸门变成只写不读的摆设
        for cmd in ["ps aux", "ps -ef", "ps -e", "ps -o pid,args -C q-body"] {
            assert!(validate_readonly(cmd).is_ok(), "实测无泄漏形态不得误伤: {cmd}");
        }
    }

    #[test]
    fn ps_env_reveal_in_command_chain_rejected() {
        // 自审抓到的绕过：#1「只看首个 token」——首词是 grep，ps 藏在链里
        for cmd in [
            "grep x /etc/hostname; ps eww",
            "grep x /etc/hostname && ps eww -C q-body",
            "uptime | ps axeww",
            "cat /etc/hostname; /usr/bin/ps eww",
        ] {
            assert!(validate_readonly(cmd).is_err(), "命令链中的 env 揭示不得放行: {cmd}");
        }
    }

    #[test]
    fn ps_env_reveal_in_substitution_rejected() {
        // 自审抓到的绕过：#2「$() 把 `$(` 粘在 ps 上」——原 split_whitespace 无法剥离
        for cmd in [
            "uptime $(ps eww)"
        ] {
            assert!(validate_readonly(cmd).is_err(), "命令替换中的 env 揭示不得放行: {cmd}");
        }
    }

    #[test]
    fn ps_value_option_args_not_false_positive() {
        // 值取选项后的词是数据不是选项：`ps -C hermes` 的 hermes 含 e，不得误判
        for cmd in ["ps -C hermes -o pid,args", "ps -o pid,args -C hermes"] {
            assert!(validate_readonly(cmd).is_ok(), "值取选项参数不得误伤: {cmd}");
        }
    }

    #[test]
    fn proc_environ_reads_rejected() {
        // cat/head/grep 都在白名单内，/proc/<pid>/environ 是 main 上真实可达的缺口
        for cmd in [
            "cat /proc/self/environ",
            "head -c 200 /proc/290156/environ",
            "grep -a ARK /proc/self/environ",
            "tail -n 1 /proc/1/environ",
        ] {
            assert!(validate_readonly(cmd).is_err(), "应拒绝 environ 读取: {cmd}");
        }
    }

    #[test]
    fn proc_enumeration_without_environ_still_allowed() {
        for cmd in ["ls /proc/", "cat /proc/loadavg", "cat /proc/self/status"] {
            assert!(validate_readonly(cmd).is_ok(), "非 environ 的 proc 读取不误伤: {cmd}");
        }
    }

    #[tokio::test]
    async fn dispatch_blocks_ps_env_leak_end_to_end() {
        // 端到端：工具结果会被 handler.rs 原样推进 messages[role=tool] 再 POST 给 provider
        let out = dispatch("run_readonly", &json!({"command": "ps eww -C q-body"})).await;
        assert!(out.contains("安全拦截"), "got: {out}");
        assert!(!out.contains("API_KEY="), "secret 形态不得进入工具结果: {out}");
    }

    #[tokio::test]
    async fn dispatch_blocks_proc_environ_end_to_end() {
        let out = dispatch(
            "run_readonly",
            &json!({"command": "cat /proc/self/environ"}),
        )
        .await;
        assert!(out.contains("安全拦截"), "got: {out}");
        assert!(!out.contains("API_KEY="), "got: {out}");
    }

    #[test]
    fn unknown_tool_errors() {
        // 同步小工具直接走 dispatch 会进 async；这里只验证白名单纯函数
        assert!(validate_readonly("rm -rf /").is_err());
        assert!(validate_readonly("uptime").is_ok());
    }
}
