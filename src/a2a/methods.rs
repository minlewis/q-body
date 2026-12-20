//! A2A 方法表 — JSON-RPC 方法清单的单一事实源。
//!
//! 模块边界：只负责「方法清单与其派生」（规范名 / 别名 / transport scope /
//! agent card skill 归属）。不碰 JSON-RPC 编解码（types.rs）、不碰分发实现（handler.rs）。
//!
//! 三个消费者全部从 `METHODS` 派生，不再各抄一份清单：
//! - `handler.rs` 的分发表（别名 → 规范名归一化）
//! - `TransportScope::for_method`（通道归属判定）
//! - agent card 的 `skills`（main.rs 不再手写 skill 清单）

use super::types::{AgentSkill, TransportScope};

/// 一条 JSON-RPC 方法的规格：规范名 + slash 别名 + agent card skill id + 通道归属
pub struct MethodSpec {
    /// 规范方法名（dispatch 匹配用）
    pub name: &'static str,
    /// slash 别名（同一方法的另一种写法，同 scope）
    pub alias: &'static str,
    /// 该方法归属的 agent card skill id
    pub skill_id: &'static str,
    /// 通道归属
    pub scope: TransportScope,
}

/// 唯一事实源：handle_request 分发表、TransportScope 判定、agent card skills
/// 全部从这里派生——新增/改名/改 scope 只改这张表。
pub const METHODS: &[MethodSpec] = &[
    MethodSpec {
        name: "SendMessage",
        alias: "message/send",
        skill_id: "q-body-core",
        scope: TransportScope::A2a,
    },
    MethodSpec {
        name: "GetTask",
        alias: "tasks/get",
        skill_id: "q-body-core",
        scope: TransportScope::A2a,
    },
    MethodSpec {
        name: "ListTasks",
        alias: "tasks/list",
        skill_id: "q-body-core",
        scope: TransportScope::A2a,
    },
    MethodSpec {
        name: "Reflect",
        alias: "reflection/score",
        skill_id: "q-body-core",
        scope: TransportScope::Internal,
    },
    MethodSpec {
        name: "JournalRecord",
        alias: "journal/record",
        skill_id: "q-body-core",
        scope: TransportScope::Internal,
    },
];

/// 方法名（规范名或别名，trim 后）→ 方法规格；未知方法 None
pub fn method_spec(method: &str) -> Option<&'static MethodSpec> {
    let m = method.trim();
    METHODS.iter().find(|s| s.name == m || s.alias == m)
}

/// 归一化方法名：别名与规范名都映射到规范名；未知方法 None
pub fn canonical_method(method: &str) -> Option<&'static str> {
    method_spec(method).map(|s| s.name)
}

/// agent card 宣告的 skill id 集合（METHODS 的 skill_id 去重保序）
pub fn card_skill_ids() -> Vec<&'static str> {
    let mut ids: Vec<&'static str> = Vec::new();
    for s in METHODS {
        if !ids.contains(&s.skill_id) {
            ids.push(s.skill_id);
        }
    }
    ids
}

/// 单个 skill 的展示元数据（身份来自 METHODS 的 skill_id，本表只负责文案）
struct SkillMeta {
    id: &'static str,
    name: &'static str,
    description: &'static str,
    tags: &'static [&'static str],
    examples: &'static [&'static str],
}

const SKILL_METAS: &[SkillMeta] = &[SkillMeta {
    id: "q-body-core",
    name: "q-body Core",
    description: "核心 A2A 通信能力，用于验证 agent 间协作链路",
    tags: &["a2a", "core", "evolution"],
    examples: &["hello", "what can you do", "你的能力"],
}];

/// agent card skills：从 METHODS 的 skill_id 派生（不再是 main.rs 里的手写清单）。
/// 缺元数据直接 panic —— fail-closed，启动即死而不是悄悄少宣告一个 skill。
pub fn agent_card_skills() -> Vec<AgentSkill> {
    card_skill_ids()
        .into_iter()
        .map(|id| {
            let meta = SKILL_METAS
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("agent card 缺 skill 元数据: {id}"));
            AgentSkill {
                id: meta.id.into(),
                name: meta.name.into(),
                description: meta.description.into(),
                tags: meta.tags.iter().map(|s| s.to_string()).collect(),
                examples: meta.examples.iter().map(|s| s.to_string()).collect(),
                input_modes: vec!["text".into()],
                output_modes: vec!["text".into()],
            }
        })
        .collect()
}

#[cfg(test)]
mod method_table_tests {
    use super::*;

    #[test]
    fn test_every_method_and_alias_is_scoped() {
        // 表里每一行（规范名 + 别名）都能被 method_spec / for_method / canonical_method 认到
        for s in METHODS {
            for m in [s.name, s.alias] {
                assert_eq!(TransportScope::for_method(m), Some(s.scope), "{m}");
                assert_eq!(canonical_method(m), Some(s.name), "{m}");
                // trim 语义不变（旧实现就 trim）
                assert_eq!(
                    TransportScope::for_method(&format!("  {m} ")),
                    Some(s.scope)
                );
            }
        }
    }

    #[test]
    fn test_unknown_method_has_no_spec() {
        assert!(method_spec("Nope").is_none());
        assert!(method_spec("  ").is_none());
        assert_eq!(canonical_method("Nope"), None);
    }

    #[test]
    fn test_no_duplicate_method_or_alias_in_table() {
        // 两行同名/同别名会让 dispatch 与 scope 归属产生歧义（先命中者赢）
        let mut names: Vec<&str> = METHODS.iter().flat_map(|s| [s.name, s.alias]).collect();
        let total = names.len();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), total, "METHODS 表存在重复方法名/别名");
    }

    #[test]
    fn test_card_skill_ids_follow_methods_no_drift() {
        // 对拍：agent card 宣告的 skill 集合 == METHODS 的 skill_id 集合
        //（卡里多一个没人用的 skill / 表里多一个没元数据的 skill_id，都必须红）
        let mut card: Vec<String> = agent_card_skills().into_iter().map(|s| s.id).collect();
        card.sort();
        card.dedup();
        let mut from_methods: Vec<String> =
            METHODS.iter().map(|m| m.skill_id.to_string()).collect();
        from_methods.sort();
        from_methods.dedup();
        assert_eq!(card, from_methods, "agent card skills 与 METHODS 漂移");
        let mut metas: Vec<&str> = SKILL_METAS.iter().map(|m| m.id).collect();
        metas.sort_unstable();
        assert_eq!(
            metas,
            card.iter().map(|s| s.as_str()).collect::<Vec<_>>(),
            "SKILL_METAS 与 agent card skills 不同源"
        );
    }
}
