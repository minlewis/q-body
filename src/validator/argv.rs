//! 命令分段 — 把一条复合命令拆成 argv 段，逐段校验首词。
//!
//! 借鉴 yologdev/yoyo-evolve #1202（Day 282）：把「文本子串检查」换成「按 argv 判定」。
//! yoyo 原话是「decide ... on argv, delete their text check」——黑名单是字符串匹配，
//! 而危险动作发生在**段**里，字符串看不见段边界。
//!
//! 为什么需要这个：`src/tools.rs::validate_readonly` 只对**整条命令的首词**做白名单，
//! 后续段从未被校验。`ls | tee /etc/cron.d/x` 首词 `ls` 合法、子串里也没有
//! `rm `/`>` 之类黑名单词，于是被放行——一次真实的写操作。分段后每段都要过白名单，
//! `tee`/`sed`/`sh`/`xargs` 自然被拒。
//!
//! 本模块只做**切分**与**元字符拒绝**，不做白名单判定（判定留在调用方，避免循环依赖）。

/// 把命令拆成按 `;` `&&` `||` `|` `&` 换行 分隔的段；同时拒绝命令替换与重定向。
///
/// 拒绝（而非切分）的元字符：反引号、`$(`、未引用的 `<` `>`。这些一旦出现，
/// 段边界就不可靠（`$(rm -rf x)` 的段首词是 `echo` 之类），此时宁可拒绝整条命令
/// 也不做半吊子的猜测——§25「看得见的失败优于猜中的放行」。
///
/// 引号内的分隔符不切（`grep "a|b" file` 是一段）。不做 shell 完整词法分析：
/// 单/双引号与反斜杠转义足以覆盖运维只读命令的真实形态。
pub fn segments(cmd: &str) -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let bytes: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;

    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) => {
                if c == '\\' && q == '"' && i + 1 < bytes.len() {
                    cur.push(c);
                    cur.push(bytes[i + 1]);
                    i += 2;
                    continue;
                }
                if c == q {
                    quote = None;
                }
                cur.push(c);
                i += 1;
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    cur.push(c);
                    i += 1;
                }
                '\\' if i + 1 < bytes.len() => {
                    cur.push(c);
                    cur.push(bytes[i + 1]);
                    i += 2;
                }
                '`' => return Err("检测到反引号命令替换（无法判定段边界）".to_string()),
                '$' if i + 1 < bytes.len() && bytes[i + 1] == '(' => {
                    return Err("检测到 `$(` 命令替换（无法判定段边界）".to_string());
                }
                '<' | '>' => return Err(format!("检测到未引用的重定向符 `{c}`（写语义）")),
                ';' | '\n' | '|' | '&' => {
                    // `&&` / `||` 两字符算一个分隔符；`|` 单字符（`||` 已在上面）
                    let is_double =
                        (c == '&' || c == '|') && i + 1 < bytes.len() && bytes[i + 1] == c;
                    push_segment(&mut out, &mut cur);
                    i += if is_double { 2 } else { 1 };
                }
                _ => {
                    cur.push(c);
                    i += 1;
                }
            },
        }
    }

    if quote.is_some() {
        return Err("引号未闭合".to_string());
    }
    push_segment(&mut out, &mut cur);
    Ok(out)
}

fn push_segment(out: &mut Vec<String>, cur: &mut String) {
    let seg = cur.trim().to_string();
    cur.clear();
    if !seg.is_empty() {
        out.push(seg);
    }
}

/// 段内的首词（跳过 `sudo` 类前缀的包装？不做——只读工具不该 sudo）。
pub fn first_word(segment: &str) -> String {
    segment
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim_start_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or("")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_command_is_one_segment() {
        let s = segments("df -h /").unwrap();
        assert_eq!(s.len(), 1);
        assert_eq!(s[0], "df -h /");
    }

    #[test]
    fn pipe_splits_into_two_segments() {
        let s = segments("journalctl -u q-body | grep ERROR").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(first_word(&s[1]), "grep");
    }

    #[test]
    fn semicolon_splits_into_two_segments() {
        let s = segments("ls; tee /etc/x").unwrap();
        assert_eq!(s.len(), 2);
        assert_eq!(first_word(&s[1]), "tee");
    }

    #[test]
    fn double_amp_and_or_split() {
        assert_eq!(segments("ls && cat /etc/hostname").unwrap().len(), 2);
        assert_eq!(segments("ls || uptime").unwrap().len(), 2);
    }

    #[test]
    fn newline_splits() {
        assert_eq!(segments("ls\nuptime").unwrap().len(), 2);
    }

    #[test]
    fn quoted_separator_does_not_split() {
        let s = segments("grep \"a|b\" /etc/hostname").unwrap();
        assert_eq!(s.len(), 1, "got {s:?}");
    }

    #[test]
    fn redirect_is_rejected() {
        assert!(segments("ls > /tmp/x").is_err());
        assert!(segments("cat /etc/hostname >> /tmp/x").is_err());
        assert!(segments("ls 2>&1").is_err() || segments("ls 2>&1").unwrap().len() > 1);
    }

    #[test]
    fn command_substitution_is_rejected() {
        assert!(segments("echo $(rm -rf /tmp/x)").is_err());
        assert!(segments("echo `rm -rf /tmp/x`").is_err());
    }

    #[test]
    fn quoted_redirect_is_allowed_as_text() {
        // 引号内的 > 只是字符，不是重定向
        assert!(segments("grep 'a>b' /etc/hostname").is_ok());
    }

    #[test]
    fn first_word_strips_path_and_whitespace() {
        assert_eq!(first_word("  /usr/bin/ls -la"), "ls");
        assert_eq!(first_word("df -h"), "df");
    }
}
