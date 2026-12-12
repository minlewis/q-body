//! tools.rs — 真实工具执行层（agent 对环境采取行动的「手」）
//!
//! TAO 三问：
//! 1. 接线了吗？→ 是，dispatch_tool 被 agent loop 调用，真跑 shell/读文件。
//! 2. 能进 SOUL.md 吗？→ 不能，进程执行/超时/截断是代码逻辑，LLM 无法保证隔离。
//! 3. 损掉了什么？→ 命令执行白名单 + 超时 + 输出截断 + 复用 validator 安全网，
//!    砍掉了「任意 shell 直通」这个最危险能力，换成显式安全工具。
//!
//! 第一版（运维手）只给最小工具，范围驱动，不做通用 shell。

use crate::validator::argv;
use crate::validator::command as safety;
use crate::validator::verb;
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

/// run_readonly 白名单 + 写语义 + rm-rf 安全网三重闸。任一不过即拒绝（不执行）。
///
/// 逐**段**判定（借鉴 yolo #1202 的 argv 思路）：复合命令 `ls | tee /etc/x` 的段首词
/// `tee` 不在白名单 → 整条拒绝。修复前只校验整条命令首词，后续段从未被看。
///
/// 写语义按 **argv 位置**判定（`validator::verb`），不再扫全串子串——旧 `WRITE_PATTERNS`
/// 同时太宽（`grep -r kill /var/log` 参数位的 kill 被当动词误杀）和太窄
/// （`systemctl --no-block restart` / `journalctl --vacuum-size=1M` 全放行）。
fn validate_readonly(command: &str) -> Result<(), String> {
    let segs = argv::segments(command).map_err(|e| format!("拒绝执行：{e}"))?;
    if segs.is_empty() {
        return Err("拒绝执行：命令为空".to_string());
    }
    for seg in &segs {
        let tokens: Vec<String> = seg.split_whitespace().map(|t| t.to_string()).collect();
        let bin = argv::first_word(seg);
        if !ALLOWED_BINS.contains(&bin.as_str()) {
            return Err(format!(
                "拒绝执行：段 `{seg}` 的 `{bin}` 不在只读白名单内。允许: {}",
                ALLOWED_BINS.join(", ")
            ));
        }
        // bin 合法后，只按该 bin 的写语义词表判 argv 位置（参数位出现的黑名单词是数据）
        if let Some(hit) = verb::forbidden_write(&bin, &tokens[1..]) {
            return Err(format!(
                "拒绝执行：`{bin}` 的写操作/危险参数 `{hit}`。本工具仅允许只读排查。"
            ));
        }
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

    // ---- 2026-12-10 子串表 → argv 位置判定（yoyo #1202 step 3）----
    // 修复前实测（本探针真跑）：参数位的 `kill`/`>` 误杀只读命令，
    // 而 `systemctl  restart` / `--no-block restart` / `journalctl --rotate` 全放行。

    #[test]
    fn readonly_args_with_blacklist_words_are_not_killed() {
        // 误杀修复：黑名单词出现在参数位 = 数据，不是动词
        assert!(validate_readonly("journalctl -u q-body -g \"kill\"").is_ok());
        assert!(validate_readonly("grep -r kill /var/log").is_ok());
        assert!(validate_readonly("du -h --exclude=killme /tmp").is_ok());
        // 引号内的 `>` 只是字符（argv::segments 已拒未引用重定向）
        assert!(validate_readonly("grep \"a>b\" /etc/hostname").is_ok());
    }

    #[test]
    fn write_verbs_rejected_in_spellings_substring_table_missed() {
        // 漏放修复：子串表只钉住「systemctl restart」这一种写法
        assert!(validate_readonly("systemctl  restart nginx").is_err());
        assert!(validate_readonly("systemctl --no-block restart nginx").is_err());
        assert!(validate_readonly("systemctl --quiet stop nginx").is_err());
        assert!(validate_readonly("journalctl --rotate").is_err());
        assert!(validate_readonly("journalctl --vacuum-size=1M").is_err());
        assert!(validate_readonly("hostname pwned").is_err());
        assert!(validate_readonly("date -s 2026-01-01").is_err());
    }

    #[tokio::test]
    async fn readonly_param_with_kill_word_really_runs_end_to_end() {
        // 误杀修复的端到端回执：闸门放行后真实 shell 真跑出磁盘用量，
        // 不再被参数位的 `kill` 子串拦在门口（修复前 dispatch 返回「⛔ 安全拦截」）
        let out = dispatch(
            "run_readonly",
            &json!({"command": "du -h --exclude=killme /etc/hostname"}),
        )
        .await;
        assert!(!out.contains("安全拦截"), "got: {out}");
        assert!(out.contains("hostname"), "got: {out}");
    }

    #[tokio::test]
    async fn readonly_status_still_passes_end_to_end() {
        let out = dispatch(
            "run_readonly",
            &json!({"command": "systemctl is-active q-body"}),
        )
        .await;
        assert!(!out.contains("安全拦截"), "got: {out}");
    }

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

    /// 端到端：复合命令的**第二段**写操作必须被 dispatch 拦下并回喂拦截消息。
    /// 阴性对照（修复前旧实现）实测：`ls | tee /etc/cron.d/qbody-pwn` 被放行。
    #[tokio::test]
    async fn rejects_write_in_pipe_segment_end_to_end() {
        let out = dispatch(
            "run_readonly",
            &json!({"command": "ls | tee /tmp/qbody-pipe-segment-probe"}),
        )
        .await;
        assert!(out.contains("安全拦截"), "got: {out}");
        assert!(
            !std::path::Path::new("/tmp/qbody-pipe-segment-probe").exists(),
            "文件被真的写了——闸门没生效"
        );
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
        assert_eq!(argv::first_word("/usr/bin/ls -la"), "ls");
        assert_eq!(argv::first_word("df -h"), "df");
    }

    // ---- 逐段判定（yoyo #1202 argv 路线，2026-12-07）----
    // 修复前 `ls | tee /etc/cron.d/x` 首词 ls 合法、无黑名单子串 → 被放行。
    // 这三个测试在修复前必须失败，修复后必须通过（§25 能想象它失败）。

    #[test]
    fn rejects_write_bin_in_second_segment() {
        assert!(validate_readonly("ls | tee /etc/cron.d/x").is_err());
        assert!(validate_readonly("ls; tee /tmp/x").is_err());
        assert!(validate_readonly("cat /etc/hostname && sed -i s/a/b/ /etc/x").is_err());
        assert!(validate_readonly("uptime && rm /tmp/x").is_err());
    }

    #[test]
    fn allows_readonly_chain() {
        assert!(validate_readonly("journalctl -u q-body | grep ERROR").is_ok());
        assert!(validate_readonly("ls && uptime").is_ok());
        assert!(validate_readonly("df -h | head -5").is_ok());
    }

    #[test]
    fn rejects_substitution_and_redirect_spellings() {
        // 反引号/$( 让段边界不可判 → 拒绝；重定向无论哪个符号
        assert!(validate_readonly("ls `id`").is_err());
        assert!(validate_readonly("ls $(id)").is_err());
        assert!(validate_readonly("ls >> /tmp/x").is_err());
        assert!(validate_readonly("ls 2> /tmp/x").is_err());
    }

    #[test]
    fn unknown_tool_errors() {
        // 同步小工具直接走 dispatch 会进 async；这里只验证白名单纯函数
        assert!(validate_readonly("rm -rf /").is_err());
        assert!(validate_readonly("uptime").is_ok());
    }
}
