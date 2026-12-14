//! 邮件规则匹配。
//!
//! 匹配逻辑原本混在 `commands::apply_rules_for_new_messages` 里，和数据库、Tauri `State`
//! 绑在一起，只能靠真实账号手工验证。抽成纯函数后既能在单元测试里覆盖全部字段/运算符组合，
//! 也让命令层只负责「查规则 -> 匹配 -> 落库」。

use crate::mail::model::{MailMessage, MailRule, RuleCondition, RuleField, RuleOperator};

/// 单个文本字段是否命中运算符。
///
/// 统一用 Unicode 小写比较：旧实现 `Contains`/`StartsWith` 用小写、`Equals` 却用
/// `eq_ignore_ascii_case`，同一个规则在不同运算符下大小写语义不一致（俄语/德语变音会漏匹配）。
pub fn text_matches(text: &str, operator: RuleOperator, value: &str) -> bool {
    let text = text.to_lowercase();
    let value = value.to_lowercase();
    match operator {
        RuleOperator::Contains => text.contains(&value),
        RuleOperator::Equals => text == value,
        RuleOperator::StartsWith => text.starts_with(&value),
        RuleOperator::EndsWith => text.ends_with(&value),
    }
}

/// 单条条件是否命中这封邮件。
///
/// `From` / `To` 会检查所有地址，旧实现只取第一个地址，抄送多人的邮件会漏判。
pub fn condition_matches(condition: &RuleCondition, message: &MailMessage) -> bool {
    match condition.field {
        RuleField::Subject => text_matches(&message.subject, condition.operator, &condition.value),
        RuleField::From => message
            .from
            .iter()
            .any(|addr| text_matches(&addr.address, condition.operator, &condition.value)),
        RuleField::To => message
            .to
            .iter()
            .any(|addr| text_matches(&addr.address, condition.operator, &condition.value)),
    }
}

/// 规则是否命中这封邮件。
///
/// 多条件是「且」关系：任意一条不命中即整条规则不命中。没有条件的规则不命中任何邮件，
/// 否则一条空规则会把全部新邮件都按规则处理掉（移动/删除）。
pub fn rule_matches(rule: &MailRule, message: &MailMessage) -> bool {
    if !rule.enabled || rule.conditions.is_empty() {
        return false;
    }
    rule.conditions
        .iter()
        .all(|condition| condition_matches(condition, message))
}

/// 返回第一条命中的规则（按规则顺序，命中即停止，与旧行为一致）。
pub fn first_match<'a>(rules: &'a [MailRule], message: &MailMessage) -> Option<&'a MailRule> {
    rules.iter().find(|rule| rule_matches(rule, message))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mail::model::{MailAddress, RuleAction};
    use chrono::Utc;

    fn address(address: &str) -> MailAddress {
        MailAddress {
            name: None,
            address: address.to_string(),
        }
    }

    fn message(subject: &str, from: &str, to: &[&str]) -> MailMessage {
        MailMessage {
            id: "msg-1".to_string(),
            account_id: "acc-1".to_string(),
            folder: "INBOX".to_string(),
            uid: 1,
            subject: subject.to_string(),
            from: vec![address(from)],
            to: to.iter().map(|a| address(a)).collect(),
            cc: Vec::new(),
            bcc: Vec::new(),
            date: Some(Utc::now()),
            flags: Vec::new(),
            is_read: false,
            is_flagged: false,
            has_attachments: false,
            preview: String::new(),
            body_text: None,
            body_html: None,
            attachments: Vec::new(),
            snoozed_until: None,
            labels: Vec::new(),
            list_unsubscribe: None,
            list_unsubscribe_post: None,
            calendar_invite: None,
            calendar_reply: String::new(),
        }
    }

    fn condition(field: RuleField, operator: RuleOperator, value: &str) -> RuleCondition {
        RuleCondition {
            field,
            operator,
            value: value.to_string(),
        }
    }

    fn rule(field: RuleField, operator: RuleOperator, value: &str, action: RuleAction) -> MailRule {
        MailRule {
            id: "rule-1".to_string(),
            account_id: "acc-1".to_string(),
            conditions: vec![condition(field, operator, value)],
            action,
            action_value: String::new(),
            enabled: true,
        }
    }

    #[test]
    fn contains_matches_case_insensitively() {
        let msg = message("Invoice #42 已发送", "billing@example.com", &[]);
        assert!(rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::Contains,
                "invoice",
                RuleAction::MarkRead
            ),
            &msg
        ));
        assert!(rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::Contains,
                "已发送",
                RuleAction::MarkRead
            ),
            &msg
        ));
        assert!(!rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::Contains,
                "报价",
                RuleAction::MarkRead
            ),
            &msg
        ));
    }

    #[test]
    fn equals_is_case_insensitive_with_unicode_lowercase() {
        let msg = message("Ärger im Büro", "a@b.c", &[]);
        assert!(rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::Equals,
                "ärger im büro",
                RuleAction::MarkRead
            ),
            &msg
        ));
        assert!(!rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::Equals,
                "ärger",
                RuleAction::MarkRead
            ),
            &msg
        ));
    }

    #[test]
    fn startswith_and_endswith() {
        let msg = message("[JIRA] SWALLOW-12 更新", "jira@example.com", &[]);
        assert!(rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::StartsWith,
                "[jira]",
                RuleAction::MoveTo
            ),
            &msg
        ));
        assert!(rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::EndsWith,
                "更新",
                RuleAction::MoveTo
            ),
            &msg
        ));
        assert!(!rule_matches(
            &rule(
                RuleField::Subject,
                RuleOperator::StartsWith,
                "更新",
                RuleAction::MoveTo
            ),
            &msg
        ));
    }

    #[test]
    fn from_matches_any_address_not_only_first() {
        let mut msg = message("hi", "first@example.com", &[]);
        msg.from.push(address("second@example.com"));
        assert!(rule_matches(
            &rule(
                RuleField::From,
                RuleOperator::Equals,
                "second@example.com",
                RuleAction::Delete
            ),
            &msg
        ));
    }

    #[test]
    fn to_matches_any_recipient() {
        let msg = message("hi", "a@b.c", &["me@example.com", "team@example.com"]);
        assert!(rule_matches(
            &rule(
                RuleField::To,
                RuleOperator::Contains,
                "team@",
                RuleAction::MarkFlagged
            ),
            &msg
        ));
        assert!(!rule_matches(
            &rule(
                RuleField::To,
                RuleOperator::Contains,
                "other@",
                RuleAction::MarkFlagged
            ),
            &msg
        ));
    }

    #[test]
    fn disabled_rule_never_matches() {
        let mut r = rule(
            RuleField::Subject,
            RuleOperator::Contains,
            "x",
            RuleAction::MarkRead,
        );
        r.enabled = false;
        assert!(!rule_matches(&r, &message("x", "a@b.c", &[])));
    }

    #[test]
    fn first_match_returns_earliest_matching_rule() {
        let msg = message("账单 2024", "billing@example.com", &[]);
        let rules = vec![
            rule(
                RuleField::Subject,
                RuleOperator::Contains,
                "不匹配",
                RuleAction::MarkRead,
            ),
            rule(
                RuleField::Subject,
                RuleOperator::Contains,
                "账单",
                RuleAction::MarkFlagged,
            ),
            rule(
                RuleField::Subject,
                RuleOperator::Contains,
                "2024",
                RuleAction::Delete,
            ),
        ];
        let matched = first_match(&rules, &msg).expect("应命中规则");
        assert_eq!(matched.id, "rule-1");
        assert!(matches!(matched.action, RuleAction::MarkFlagged));
    }

    #[test]
    fn first_match_returns_none_when_nothing_matches() {
        let msg = message("hello", "a@b.c", &[]);
        let rules = vec![rule(
            RuleField::Subject,
            RuleOperator::Contains,
            "world",
            RuleAction::MarkRead,
        )];
        assert!(first_match(&rules, &msg).is_none());
    }

    #[test]
    fn multiple_conditions_are_combined_with_and() {
        let msg = message("账单 2024", "billing@example.com", &[]);
        let mut r = rule(
            RuleField::Subject,
            RuleOperator::Contains,
            "账单",
            RuleAction::MoveTo,
        );
        r.conditions.push(condition(
            RuleField::From,
            RuleOperator::Equals,
            "billing@example.com",
        ));
        assert!(rule_matches(&r, &msg), "两条条件都命中时应命中");

        // 只改其中一条条件让它不命中，整条规则就不应命中（且关系）
        r.conditions[1].value = "other@example.com".to_string();
        assert!(!rule_matches(&r, &msg));
    }

    #[test]
    fn rule_without_conditions_never_matches() {
        let mut r = rule(
            RuleField::Subject,
            RuleOperator::Contains,
            "x",
            RuleAction::Delete,
        );
        r.conditions.clear();
        assert!(!rule_matches(&r, &message("x", "a@b.c", &[])));
    }

    #[test]
    fn add_label_action_matches_like_other_actions() {
        let msg = message("周报", "boss@example.com", &[]);
        let mut r = rule(
            RuleField::Subject,
            RuleOperator::Contains,
            "周报",
            RuleAction::AddLabel,
        );
        r.action_value = "label-1".to_string();
        assert!(rule_matches(&r, &msg));
        assert_eq!(RuleAction::AddLabel.key(), "add-label");
        assert_eq!(RuleAction::from_key("add-label"), Some(RuleAction::AddLabel));
    }
}