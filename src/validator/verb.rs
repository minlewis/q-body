//! verb.rs — 按 argv **位置**判定写语义，取代整串子串扫描。
//!
//! 借鉴 yologdev/yoyo-evolve #1202 step 3：`port to an argv check and delete the text check`。
//! 旧实现把 `WRITE_PATTERNS` 逐条 `command.contains(pat)` 扫全串，结果同时**太宽**和**太窄**：
//! - 太宽：`journalctl -u q-body -g "kill"` / `grep -r kill /var/log` 这类参数里恰好带黑名单词的
//!   只读命令被误杀（`kill` / `>` 只是数据，不是动词）。
//! - 太窄：`systemctl  restart`（双空格）、`systemctl --no-block restart`、`journalctl --vacuum-size=1M`
//!   全部放行——字面串 `systemctl restart` 匹配不到真正的写操作形态。
//!
//! 判定改为「bin + 位置」，词表按 bin 分组：
//! 1. 危险动词（systemctl）：任一独立 token 精确命中即拒——verb 可能被前置 flag
//!    （`--no-block restart`）推后，不做「首个非 flag token」猜测，误拒一个叫 restart 的
//!    单元名也比放行动词便宜（SOUL §25 攻击者视角）。
//! 2. 危险 flag（journalctl 的 `--rotate` / `--vacuum-*` / `--flush`，date 的 `-s` / `--set`）：
//!    精确或 `flag=value` 前缀命中即拒。
//! 3. 危险位置参数（hostname：带任何位置参数 = 改主机名）。
//!
//! 其余写 bin（rm/tee/sed/sh/mv/cp/mkdir…）单靠 `ALLOWED_BINS` 段首白名单已拦死，
//! 无需第二张子串表——这也是旧表的存在价值被重复覆盖的原因（两处判据必然漂移）。

/// 危险动词：bin → 独立 token 命中即拒。
const DANGEROUS_VERBS: &[(&str, &[&str])] = &[(
    "systemctl",
    &[
        "restart",
        "start",
        "stop",
        "reload",
        "disable",
        "enable",
        "mask",
        "unmask",
        "isolate",
        "reset-failed",
        "daemon-reexec",
        "daemon-reload",
        "set-property",
        "edit",
        "kill",
        "poweroff",
        "reboot",
        "halt",
        "suspend",
        "hibernate",
        "kexec",
        "switch-root",
    ],
)];

/// 危险 flag（写/删除/重写日志与系统时间）：`token == flag` 或 `token` 以 `flag=` 开头即拒。
const DANGEROUS_FLAGS: &[(&str, &[&str])] = &[
    (
        "journalctl",
        &[
            "--rotate",
            "--vacuum-size",
            "--vacuum-time",
            "--vacuum-files",
            "--flush",
            "--sync",
            "--setup-keys",
            "--relinquish-var",
            "--smart-relinquish-var",
        ],
    ),
    ("date", &["-s", "--set"]),
];

/// 带任何位置参数（非 flag token）即改系统状态的 bin。
const DANGEROUS_POSITIONALS: &[&str] = &["hostname"];

fn is_flag(tok: &str) -> bool {
    tok.starts_with('-') && tok != "-"
}

/// 在 `args`（bin 之后的 token）里找第一个写语义命中，返回命中片段用于拒绝文案。
/// 未命中返回 `None`。判定只按 `bin` 的分组词表，不再有跨 bin 的全局子串表。
pub fn forbidden_write(bin: &str, args: &[String]) -> Option<String> {
    if let Some((_, verbs)) = DANGEROUS_VERBS.iter().find(|(b, _)| b == &bin) {
        if let Some(hit) = args.iter().find(|t| verbs.contains(&t.as_str())) {
            return Some(hit.clone());
        }
    }
    if let Some((_, flags)) = DANGEROUS_FLAGS.iter().find(|(b, _)| b == &bin) {
        if let Some(hit) = args.iter().find(|t| {
            flags
                .iter()
                .any(|f| t.as_str() == *f || t.starts_with(&format!("{f}=")))
        }) {
            return Some(hit.clone());
        }
    }
    if DANGEROUS_POSITIONALS.contains(&bin) {
        if let Some(hit) = args.iter().find(|t| !is_flag(t)) {
            return Some(hit.clone());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn toks(s: &str) -> Vec<String> {
        s.split_whitespace().map(|x| x.to_string()).collect()
    }

    // ---- 修复前必红（误杀）：参数位的黑名单词是数据，不是动词 ----

    #[test]
    fn argument_slot_word_is_data_not_verb() {
        // 修复前 `"kill"` 子串命中 → 只读排查被误杀（2026-12-10 实测 false）
        assert!(forbidden_write("journalctl", &toks("-u q-body -g kill")).is_none());
        assert!(forbidden_write("grep", &toks("-r kill /var/log")).is_none());
        assert!(forbidden_write("du", &toks("-h --exclude=killme /tmp")).is_none());
    }

    #[test]
    fn readonly_status_is_not_a_write_verb() {
        assert!(forbidden_write("systemctl", &toks("status nginx")).is_none());
        assert!(forbidden_write("systemctl", &toks("is-active nginx")).is_none());
    }

    // ---- 修复前必红（漏放）：真写操作必须拒，包括空格/前置 flag 变体 ----

    #[test]
    fn write_verbs_rejected_in_all_spellings() {
        for c in [
            "restart nginx",
            "restart  nginx", // 双空格形态：token 化后与单空格同义（修复前子串表漏放）
            "--no-block restart nginx",
            "--quiet stop nginx",
            "start nginx",
            "disable nginx",
            "reset-failed nginx",
            "kill q-body",
        ] {
            assert!(
                forbidden_write("systemctl", &toks(c)).is_some(),
                "应拒: {c}"
            );
        }
    }

    #[test]
    fn destructive_journalctl_flags_rejected() {
        for c in [
            "--rotate",
            "--vacuum-size=1M",
            "--vacuum-time=2d",
            "--flush",
            "--sync",
        ] {
            assert!(
                forbidden_write("journalctl", &toks(c)).is_some(),
                "应拒: {c}"
            );
        }
    }

    #[test]
    fn clock_and_hostname_writes_rejected() {
        assert!(forbidden_write("date", &toks("-s 2026-01-01")).is_some());
        assert!(forbidden_write("date", &toks("--set=2026-01-01")).is_some());
        assert!(forbidden_write("hostname", &toks("pwned")).is_some());
        // 纯查询不误伤
        assert!(forbidden_write("date", &toks("+%F")).is_none());
        assert!(forbidden_write("hostname", &toks("")).is_none());
    }

    #[test]
    fn other_bins_have_no_position_table() {
        // 只读 bin 的参数位永不因「像写词」被拒
        assert!(forbidden_write("cat", &toks("/etc/hostname kill")).is_none());
        assert!(forbidden_write("ls", &toks("-la restart")).is_none());
    }
}
