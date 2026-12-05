//! envgate.rs — 环境泄漏形态判定（纯函数层）
//!
//! 为什么独立成模块：`tools.rs` 已 366 行，再加 env 闸会越过 TAO「单文件 ≤500」硬线。
//! 本模块只放判定谓词（无 IO、无进程），`tools.rs::validate_readonly` 调它。
//!
//! TAO 三问：
//! 1. 接线了吗？→ 是，`tools::validate_readonly` 在 `dispatch()` 真实路径上调用。
//! 2. 能进 SOUL.md 吗？→ 否，命令形态判定是机器约束，LLM 无法保证不被绕。
//! 3. 损掉了什么？→ 见 PR body；本模块只做判定，不裁剪任何既有能力。
//!
//! 判别依据全部来自 2026-12-04 本机实测（判据 = 真实 secret VALUE 到达 stdout）：
//!   LEAK: `ps e` / `ps ew` / `ps eww` / `ps axeww` / `ps xeww` / `ps -C X eww`
//!   SAFE: `ps aux` / `ps -ef` / `ps -e` / `ps -o pid,args -C X`
//!   LEAK: `cat|head|grep /proc/<pid>/environ`
//! ⇒ 判别子是 **BSD 式无横线选项词里的 `e`**；`-e`（SysV 全集）实测不打印环境。

/// ps 中会「吃下一个词」作参数的选项——其后的词是数据不是选项，
/// 不参与选项扫描（否则 `ps -C hermes` 的 `hermes` 含 `e` 会被误判）。
const PS_VALUE_TAKING_OPTS: &[&str] = &[
    "-C", "-o", "-p", "-u", "-g", "-t", "-U", "-G", "-P", "-n", "-F", "-L", "-y", "-O",
];

/// BSD 式选项词的合法字母集（`ps aux` / `ps -ef` 属此类写法）。
const BSD_PS_OPTION_LETTERS: &str = "acdefghjlmnprstuvwxy";

/// 归一化：按非字母数字/`- / _ .` 切词，剥离引号、反引号、`$()`、`;`、`|`、`&` 等
/// shell 包装字符。
///
/// 必要性（自审抓到的两个真实绕过）：
/// - `uptime $(ps eww)`：原 `split_whitespace` 会让 `$(` 粘在 `ps` 上，首词不再等于 `ps`；
/// - `grep x /etc/hostname; ps eww`：只看首个 token 会整条放行。
pub fn normalize_words(command: &str) -> Vec<String> {
    command
        .split(|c: char| !(c.is_alphanumeric() || matches!(c, '-' | '/' | '_' | '.')))
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect()
}

/// 命令中是否出现「ps + 环境揭示形态」。
/// 全命令扫描而非只看首词 —— 命令链（`;`/`&&`/`|`）里藏 ps 同样可达。
pub fn ps_reveals_environment(words: &[String]) -> bool {
    for (idx, w) in words.iter().enumerate() {
        let is_ps = w.rsplit('/').next().map(|t| t == "ps").unwrap_or(false);
        if !is_ps {
            continue;
        }
        let mut skip_next = false;
        for arg in words.iter().skip(idx + 1) {
            if skip_next {
                skip_next = false;
                continue;
            }
            if PS_VALUE_TAKING_OPTS.contains(&arg.as_str()) {
                skip_next = true;
                continue;
            }
            if arg.starts_with('-') {
                continue; // SysV 式簇（-ef / -e）实测不泄漏
            }
            if arg.chars().all(|c| BSD_PS_OPTION_LETTERS.contains(c)) && arg.contains('e') {
                return true;
            }
        }
    }
    false
}

/// 命令是否在读 `/proc/<pid>/environ`（进程环境原文）。
/// `cat` / `head` / `tail` / `grep` 都在只读白名单里，这是 main 上真实可达的缺口：
/// 实测 `cat /proc/self/environ` 直接把 key 打印到 stdout。
pub fn reads_proc_environ(words: &[String]) -> bool {
    words
        .iter()
        .any(|w| w.contains("/proc") && w.contains("environ"))
        || (words.iter().any(|w| w.contains("/proc"))
            && words.iter().any(|w| w.eq_ignore_ascii_case("environ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaks(cmd: &str) -> bool {
        let w = normalize_words(cmd);
        ps_reveals_environment(&w) || reads_proc_environ(&w)
    }

    #[test]
    fn measured_leak_forms_are_detected() {
        for cmd in [
            "ps eww -C q-body",
            "ps -C q-body eww",
            "ps e -C q-body",
            "ps ew -C q-body",
            "ps axeww",
            "ps -C q-body axeww",
            "ps xeww",
            "cat /proc/self/environ",
            "head -c 200 /proc/290156/environ",
            "grep -a ARK /proc/self/environ",
        ] {
            assert!(leaks(cmd), "实测泄漏形态必须命中: {cmd}");
        }
    }

    #[test]
    fn measured_safe_forms_are_not_flagged() {
        // 实测零泄漏的形态不得误伤，否则闸门等于关掉常用门诊命令
        for cmd in [
            "ps aux",
            "ps -ef",
            "ps -e",
            "ps -o pid,args -C q-body",
            "ls /proc/",
            "cat /proc/loadavg",
        ] {
            assert!(!leaks(cmd), "实测无泄漏形态不得误判: {cmd}");
        }
    }

    #[test]
    fn shell_wrapper_forms_do_not_evade() {
        for cmd in [
            "ps   eww",
            "ps\teww",
            "ps 'eww' -C q-body",
            "ps \"e\"ww",
            "uptime $(ps eww)",
            "grep x /etc/hostname; ps eww",
            "grep x /etc/hostname && ps eww -C q-body",
            "uptime | ps axeww",
            "cat /etc/hostname; /usr/bin/ps eww",
        ] {
            assert!(leaks(cmd), "包装/链式写法不得绕过: {cmd}");
        }
    }

    #[test]
    fn value_option_args_are_data_not_options() {
        for cmd in ["ps -C hermes -o pid,args", "ps -o pid,args -C hermes"] {
            assert!(!leaks(cmd), "值取选项后的词不得当选项判: {cmd}");
        }
    }

    #[test]
    fn normalize_strips_wrappers() {
        let w = normalize_words("uptime $(ps eww)");
        assert!(w.iter().any(|t| t == "ps"), "got: {w:?}");
        assert!(w.iter().any(|t| t == "eww"), "got: {w:?}");
        assert!(!w.iter().any(|t| t.contains("$(")), "got: {w:?}");
    }
}
