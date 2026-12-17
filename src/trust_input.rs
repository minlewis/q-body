//! 高影响力输入信任门控 — 借鉴 yoyo-evolve Day193
//!
//! instruction-file disclosure：高影响力输入（SOUL.md / skill 指令）零 gate
//! 是自 concealing 的信任漏洞——被无声篡改的输入直接进 system prompt，
//! 事后无法审计「当时注入了什么」。
//!
//! 设计（P0 = journal 记忆优先，警告先落账再考虑拦截）：
//! - 启动/注入前对内容算指纹（FNV-1a 64，无第三方依赖）+ TAO 行数软预算观测
//! - hash 变化 → 先落一条 `trust_input` journal 事件再注入（可审计可回放）
//! - 超软预算不硬拦，`budget_ok=false` 落账可观测（同 cost_warn 哲学）
//!
//! standalone 模块先例同 learnings/clamp/cost：main 上暂无 SOUL 注入路径，
//! 注入点落地 main 后一行接线。

use std::sync::Arc;
use tokio::sync::RwLock;

/// TAO 行数**观测性软预算**（advisory，非硬上限）
///
/// 源：`soul/TAO.md` 2026-09-17 修订（老板拍板，commit `8bb71b0` / merge `d574544`）——
/// 「Rust 代码总行数」一栏已改为「克制扩展：新功能可解除，需三问 + justification」，
/// 宪法真硬线只剩「单文件 ≤500 行」与「直接依赖数 ≤15 个」。
/// 故本常量只是观测阈值：超线 → `budget_ok=false` 落账可观测，**不拦截注入**。
pub const TAO_LINE_SOFT_BUDGET: usize = 3000;

/// journal 事件类型名
pub const TRUST_INPUT_EVENT: &str = "trust_input";

/// 事件归属：进化事件流必须带来源标注，杜绝子 agent 建议冒充主会话判断。
/// 借鉴 yoyo-evolve Day210 Task 2「子 agent 文本不得读作主会话指令」。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOrigin {
    /// 主会话自身的判断/注入
    MainSession,
    /// 子 agent 产生的建议/注入
    SubAgent,
}

impl InputOrigin {
    /// 落盘/日志用的稳定字符串形式
    pub fn as_str(&self) -> &'static str {
        match self {
            InputOrigin::MainSession => "main_session",
            InputOrigin::SubAgent => "sub_agent",
        }
    }

    /// 从落盘字符串还原（未知值回落 MainSession 并返回 false 供调用方记日志）
    pub fn from_str_lossy(s: &str) -> (Self, bool) {
        match s {
            "main_session" => (InputOrigin::MainSession, true),
            "sub_agent" => (InputOrigin::SubAgent, true),
            _ => (InputOrigin::MainSession, false),
        }
    }
}

/// FNV-1a 64-bit 指纹（确定性、无依赖；仅用于变更检测，非密码学用途）
pub fn fnv1a64(data: &str) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in data.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// 注入内容的指纹（hash + 行数）
pub fn fingerprint(content: &str) -> (String, usize) {
    (fnv1a64(content), content.lines().count())
}

/// TAO 行数软预算校验（advisory：仅用于给 `budget_ok` 打标，不拦截注入）
pub fn within_budget(lines: usize, max_lines: usize) -> bool {
    lines <= max_lines
}

/// journal 事件：高影响力输入变更
#[derive(Debug, Clone, PartialEq)]
pub struct TrustInputEvent {
    /// 事件时刻（RFC3339 UTC）
    pub at: String,
    /// 输入名（如 "SOUL.md" / "skill:xxx"）
    pub name: String,
    /// 上一次注入的指纹（空串 = 首次注入）
    pub prev_hash: String,
    /// 本次注入的指纹
    pub new_hash: String,
    /// 本次内容行数
    pub lines: usize,
    /// 是否在 TAO 行数软预算内（advisory：仅提示，不拦截注入）
    pub budget_ok: bool,
    /// 事件归属（main_session / sub_agent）——进化事件流的信任边界标注
    pub origin: InputOrigin,
}

/// gate 判定：hash 未变化 → None（无需落账）；
/// 首次注入（prev 为空）或 hash 变化 → 构造事件（先落账再注入）。
/// `origin` 随事件落盘，gate_audit 可按归属过滤子 agent 建议。
pub fn audit_injection(
    name: &str,
    prev_hash: &str,
    content: &str,
    now_rfc3339: &str,
    origin: InputOrigin,
) -> Option<TrustInputEvent> {
    let (new_hash, lines) = fingerprint(content);
    if new_hash == prev_hash {
        return None;
    }
    Some(TrustInputEvent {
        at: now_rfc3339.to_string(),
        name: name.to_string(),
        prev_hash: prev_hash.to_string(),
        new_hash,
        lines,
        budget_ok: within_budget(lines, TAO_LINE_SOFT_BUDGET),
        origin,
    })
}

/// 内存 journal：trust_input 事件追加式记录（同 CostJournal 形制）
#[derive(Debug, Default, Clone)]
pub struct TrustInputJournal {
    events: Arc<RwLock<Vec<TrustInputEvent>>>,
}

impl TrustInputJournal {
    pub fn new() -> Self {
        Self::default()
    }

    /// 追加一条 trust_input 事件
    pub async fn record(&self, event: TrustInputEvent) {
        self.events.write().await.push(event);
    }

    /// 读取全部事件（审计/回放用）
    pub async fn events(&self) -> Vec<TrustInputEvent> {
        self.events.read().await.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_fnv1a64_is_stable_and_hex16() {
        let h1 = fnv1a64("hello");
        let h2 = fnv1a64("hello");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 16);
        assert!(h1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn test_fingerprint_empty_content() {
        let (hash, lines) = fingerprint("");
        assert_eq!(hash, fnv1a64(""));
        assert_eq!(lines, 0);
    }

    #[test]
    fn test_fingerprint_distinguishes_content() {
        let (h1, _) = fingerprint("# SOUL v1\nbelief: 知行合一");
        let (h2, _) = fingerprint("# SOUL v2\nbelief: 知行合一");
        assert_ne!(h1, h2);
    }

    #[test]
    fn test_fingerprint_counts_lines() {
        let (_, lines) = fingerprint("a\nb\nc");
        assert_eq!(lines, 3);
    }

    #[test]
    fn test_soft_budget_boundary() {
        // 边界：等于软预算仍算在预算内（沿用 09-06 recency 严格 > 判例）
        assert!(within_budget(TAO_LINE_SOFT_BUDGET, TAO_LINE_SOFT_BUDGET));
        assert!(!within_budget(TAO_LINE_SOFT_BUDGET + 1, TAO_LINE_SOFT_BUDGET));
    }

    #[test]
    fn test_first_injection_records_event_with_empty_prev() {
        let ev = audit_injection(
            "SOUL.md",
            "",
            "# soul\nline2",
            "2026-09-12T14:30:00Z",
            InputOrigin::MainSession,
        )
        .expect("first injection must record");
        assert_eq!(ev.name, "SOUL.md");
        assert_eq!(ev.prev_hash, "");
        assert_eq!(ev.new_hash, fnv1a64("# soul\nline2"));
        assert_eq!(ev.lines, 2);
        assert!(ev.budget_ok);
        assert_eq!(ev.origin, InputOrigin::MainSession);
    }

    #[test]
    fn test_unchanged_content_returns_none() {
        let content = "# soul\nstable";
        let (hash, _) = fingerprint(content);
        assert!(
            audit_injection("SOUL.md", &hash, content, "t", InputOrigin::MainSession).is_none()
        );
    }

    #[test]
    fn test_changed_content_records_event() {
        let old = "# soul v1";
        let (old_hash, _) = fingerprint(old);
        let new = "# soul v2 — silently tampered";
        let ev = audit_injection("SOUL.md", &old_hash, new, "t2", InputOrigin::MainSession)
            .expect("change must record");
        assert_eq!(ev.prev_hash, old_hash);
        assert_eq!(ev.new_hash, fnv1a64(new));
    }

    #[test]
    fn test_over_soft_budget_marks_budget_ok_false_advisory() {
        let big = "x\n".repeat(TAO_LINE_SOFT_BUDGET + 1);
        let ev = audit_injection("SOUL.md", "", &big, "t", InputOrigin::MainSession)
            .expect("first injection must record");
        assert!(!ev.budget_ok);
        assert_eq!(ev.lines, TAO_LINE_SOFT_BUDGET + 1);
    }

    #[test]
    fn test_over_soft_budget_still_records_and_never_blocks_injection() {
        // advisory 语义正反两面：超软预算 → budget_ok=false 但事件**仍落账**（Some），
        // 且 lines 如实（不因超线而吞掉或改写内容）——软预算只提示，不拦截注入。
        let big = "x\n".repeat(TAO_LINE_SOFT_BUDGET + 5);
        let ev = audit_injection("SOUL.md", "", &big, "t", InputOrigin::MainSession)
            .expect("over-soft-budget injection must still be recorded, not dropped");
        assert!(!ev.budget_ok, "over soft budget must be flagged advisory");
        assert_eq!(ev.lines, TAO_LINE_SOFT_BUDGET + 5, "line count must be reported as-is");
        assert_eq!(ev.new_hash, fnv1a64(&big), "content fingerprint must be intact");
        // 反向对照：预算内事件 budget_ok=true，语义两面都有锚点（§25）
        let small = "x\n".repeat(TAO_LINE_SOFT_BUDGET);
        let ev_ok = audit_injection("SOUL.md", "", &small, "t", InputOrigin::MainSession)
            .expect("within-budget injection must record");
        assert!(ev_ok.budget_ok);
    }

    #[test]
    fn test_tao_constitution_hard_lines_are_single_file_and_deps_only() {
        // §29 锚点：写在代码里的宪法数字必须与 soul/TAO.md 现文一致。
        // 2026-09-17 修订后「Rust 代码总行数」是「克制扩展」，不是硬上限——
        // 若哪天 TAO.md 那一行又把数字（如 3000）写成硬上限，本条转红要求同步核对。
        let tao = include_str!("../soul/TAO.md");
        let total_lines_row = tao
            .lines()
            .find(|l| l.contains("Rust 代码总行数"))
            .expect("TAO.md must still have the total-lines table row");
        assert!(
            total_lines_row.contains("克制扩展"),
            "total-lines row must be 克制扩展, not a hard number: {total_lines_row}"
        );
        assert!(
            !total_lines_row.contains("3000"),
            "total-lines row must not carry the retired 3000-line hard limit: {total_lines_row}"
        );
        assert!(tao.contains("≤ 500 行"), "single-file hard limit missing from TAO.md");
        assert!(tao.contains("≤ 15 个"), "dependency hard limit missing from TAO.md");
    }

    #[test]
    fn test_origin_roundtrip_strings() {
        assert_eq!(InputOrigin::MainSession.as_str(), "main_session");
        assert_eq!(InputOrigin::SubAgent.as_str(), "sub_agent");
        let (o, ok) = InputOrigin::from_str_lossy("sub_agent");
        assert_eq!(o, InputOrigin::SubAgent);
        assert!(ok);
        let (o, ok) = InputOrigin::from_str_lossy("main_session");
        assert_eq!(o, InputOrigin::MainSession);
        assert!(ok);
        // 未知值：回落 main_session 并显式报 not-ok（调用方可记日志）
        let (o, ok) = InputOrigin::from_str_lossy("something_new");
        assert_eq!(o, InputOrigin::MainSession);
        assert!(!ok);
    }

    #[test]
    fn test_sub_agent_event_keeps_origin_distinct() {
        // 子 agent 注入与主会话注入同内容，事件 origin 必须可区分——
        // 下游 gate_audit 按 origin 过滤时不会把子 agent 建议读作主会话判断
        let content = "# suggestion from sub agent";
        let main_ev =
            audit_injection("skill:x", "", content, "t1", InputOrigin::MainSession).unwrap();
        let sub_ev = audit_injection("skill:x", "", content, "t2", InputOrigin::SubAgent).unwrap();
        assert_ne!(main_ev.origin, sub_ev.origin);
        assert_eq!(sub_ev.origin.as_str(), "sub_agent");
    }

    #[tokio::test]
    async fn test_journal_roundtrip() {
        let journal = TrustInputJournal::new();
        assert!(journal.events().await.is_empty());
        let ev = audit_injection("SOUL.md", "", "content", "t1", InputOrigin::MainSession).unwrap();
        journal.record(ev.clone()).await;
        let ev2 = audit_injection(
            "SOUL.md",
            &ev.new_hash,
            "changed",
            "t2",
            InputOrigin::SubAgent,
        )
        .unwrap();
        journal.record(ev2.clone()).await;
        let all = journal.events().await;
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], ev);
        assert_eq!(all[1], ev2);
        // 时间线可回放：第二次的 prev_hash == 第一次的 new_hash
        assert_eq!(all[1].prev_hash, all[0].new_hash);
        // 归属随事件保留：主会话在前、子 agent 在后，不混淆
        assert_eq!(all[0].origin, InputOrigin::MainSession);
        assert_eq!(all[1].origin, InputOrigin::SubAgent);
    }
}
