//! QBODY_JOURNAL_PATH 单源解析器 —— 配置只在一处读。
//!
//! 借鉴：yologdev/yoyo-evolve — Day 287「Load the config file once」
//! （配置只解析一次、只信任一处判据，别让每个消费者各自再读一遍）。
//!
//! 问题：`QBODY_JOURNAL_PATH` 原先在 4 个调用点各自 `std::env::var(..)`——
//! main.rs 两处 /health 证据、main.rs 启动加载 gate、handler.rs 落盘点。
//! 四份判据可各自漂移，且「设了但值非法」（空串 / 纯空白）会被当成合法路径：
//! 落盘到 `""` 必然失败，`/health` 也因此从 unconfigured 变成更差的状态。
//!
//! 边界：本模块只回答一个问题——「本进程的 journal 落盘路径是哪个」。
//! 不做文件 IO、不建目录、不校验可读性（那是 artifact / journal 模块的活）。
//!
//! → q-body 改法：env 读取只保留在本模块一处，其余调用点必须走 [`journal_path()`]。
//! 回归断言 `no_direct_env_reads_outside_this_module` 直接读源文件钉死这条——任何
//! 文件重新长出 `std::env::var("QBODY_JOURNAL_PATH")` 即测试转红。
//!
//! 为什么不做进程级 OnceLock 缓存：缓存会把「测试里改了 env 却看不见」变成
//! 顺序依赖的假红/假绿（SOUL §25：检查的真伪由攻击者视角决定）。「读一次」在这里
//! 落成「只在唯一一处读」——单源判据而非单次内存快照，同样消灭漂移，且保持可测。

/// env 键名（唯一一处字面量，回归断言以它为锚）
pub const JOURNAL_PATH_ENV: &str = "QBODY_JOURNAL_PATH";

/// 原始 env 值 → journal 路径。
///
/// 语义（沿用 10-19 `lookup_api_key` 判例：set-but-empty 不是值）：
/// - 未设置 → `None`
/// - 空串 / 纯空白 → `None`（不是合法路径，按未配置处理）
/// - 其余 → `Some(原样字符串)`；`trim` 只用于判空，不修改路径本体
///   （路径里合法的首尾空格不被悄悄吃掉）
pub fn parse_journal_path(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    if raw.trim().is_empty() {
        None
    } else {
        Some(raw.to_string())
    }
}

/// 唯一 env 读取点：所有需要 journal 路径的调用点都走这里。
pub fn journal_path() -> Option<String> {
    parse_journal_path(std::env::var(JOURNAL_PATH_ENV).ok().as_deref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_is_none() {
        assert_eq!(parse_journal_path(None), None);
    }

    #[test]
    fn set_but_empty_is_not_a_path() {
        assert_eq!(parse_journal_path(Some("")), None);
        assert_eq!(parse_journal_path(Some("   ")), None);
        assert_eq!(parse_journal_path(Some("\t\n ")), None);
    }

    #[test]
    fn normal_path_is_returned_verbatim() {
        let p = "/home/ubuntu/.hermes/q-body/journal.jsonl";
        assert_eq!(parse_journal_path(Some(p)), Some(p.to_string()));
    }

    #[test]
    fn padding_is_kept_not_trimmed() {
        // trim 只用于判空：判空通过后路径按原样返回，不改写调用方的配置
        assert_eq!(
            parse_journal_path(Some(" /tmp/j.jsonl ")),
            Some(" /tmp/j.jsonl ".to_string())
        );
    }

    /// 回归断言（§22 修复不是资产，检查才是）：env 读取只许在本模块里。
    ///
    /// 这条测试的失败路径真实可达——把任一调用点改回直接读 env 即转红，
    /// 是本条目「单源」承诺的出勤钩子，不是装饰性断言。
    #[test]
    fn no_direct_env_reads_outside_this_module() {
        let marker = format!("std::env::var(\"{JOURNAL_PATH_ENV}\")");
        for (name, src) in [
            ("main.rs", include_str!("main.rs")),
            ("handler.rs", include_str!("handler.rs")),
        ] {
            assert!(
                !src.contains(&marker),
                "{name} 重新直接读 {JOURNAL_PATH_ENV} —— 请改走 journal_path::journal_path()"
            );
        }
    }
}
