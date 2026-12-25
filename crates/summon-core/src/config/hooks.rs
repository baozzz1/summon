//! `agent.yaml` 的 `hooks`:summon 在固定时点替用户运行的本机命令。
//!
//! 解析是严格的(未知字段、空命令、坏正则、越界时限都报错)。写错的 hook 若被静默忽略,用户以为
//! 它在跑而消息已经直接进了模型 —— 所以坏配置按坏清单处理,由 registry 隔离整份 agent.yaml。

use serde::{Deserialize, Deserializer};

/// 时限缺省值与上限(秒)。上限低于空闲提醒的默认阈值(55 分钟),hook 还在跑时会话不会被判空闲。
pub const DEFAULT_TIMEOUT_SECS: u64 = 60;
pub const MAX_TIMEOUT_SECS: u64 = 1800;

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hooks {
    /// 消息交给模型之前运行,按书写顺序逐条执行。
    #[serde(default)]
    before_prompt: Option<Vec<BeforePromptHook>>,
}

impl Hooks {
    pub fn before_prompt(&self) -> &[BeforePromptHook] {
        self.before_prompt.as_deref().unwrap_or_default()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BeforePromptHook {
    /// 交给 `/bin/sh -c` 的命令行。
    #[serde(deserialize_with = "command")]
    pub command: String,
    /// 只对命中的消息运行;省略则每条都跑。
    #[serde(default)]
    pub matcher: Option<Matcher>,
    #[serde(
        default = "default_timeout",
        rename = "timeout",
        deserialize_with = "timeout"
    )]
    pub timeout_secs: u64,
    #[serde(default)]
    pub on_failure: OnFailure,
    /// 运行超过几秒后发到会话里的提示;省略则不发。
    #[serde(default)]
    pub status_message: Option<String>,
}

/// hook 出错、超时或输出不合约定时怎么办。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnFailure {
    /// 这条消息不交给模型,并告诉用户原因。
    #[default]
    Block,
    /// 当这条 hook 没有配置,照常往下走。
    Allow,
}

/// 编译好的正则,在解析配置时就校验。
#[derive(Debug, Clone)]
pub struct Matcher(regex_lite::Regex);

impl Matcher {
    pub fn is_match(&self, text: &str) -> bool {
        self.0.is_match(text)
    }
}

impl<'de> Deserialize<'de> for Matcher {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let source = String::deserialize(deserializer)?;
        regex_lite::Regex::new(&source).map(Self).map_err(|error| {
            serde::de::Error::custom(summon_i18n::format!("hooks.config.matcher", error = error))
        })
    }
}

fn default_timeout() -> u64 {
    DEFAULT_TIMEOUT_SECS
}

fn command<'de, D: Deserializer<'de>>(deserializer: D) -> Result<String, D::Error> {
    let command = String::deserialize(deserializer)?;
    if command.trim().is_empty() {
        return Err(serde::de::Error::custom(summon_i18n::text!(
            "hooks.config.command"
        )));
    }
    Ok(command)
}

fn timeout<'de, D: Deserializer<'de>>(deserializer: D) -> Result<u64, D::Error> {
    let secs = u64::deserialize(deserializer)?;
    if !(1..=MAX_TIMEOUT_SECS).contains(&secs) {
        return Err(serde::de::Error::custom(summon_i18n::format!(
            "hooks.config.timeout",
            max = MAX_TIMEOUT_SECS
        )));
    }
    Ok(secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::Agent;

    fn agent(yaml: &str) -> Result<Agent, serde_yaml::Error> {
        serde_yaml::from_str(&format!("name: x\n{yaml}"))
    }

    #[test]
    fn hooks_are_absent_by_default_and_when_left_empty() {
        for yaml in ["", "hooks:\n", "hooks: {}\n", "hooks:\n  before_prompt:\n"] {
            let agent = agent(yaml).unwrap();
            assert!(agent.before_prompt_hooks().is_empty(), "{yaml:?}");
        }
    }

    #[test]
    fn a_minimal_hook_gets_the_documented_defaults() {
        let agent = agent("hooks:\n  before_prompt:\n    - command: ./gate\n").unwrap();
        let [hook] = agent.before_prompt_hooks() else {
            panic!("应有一条 hook");
        };
        assert_eq!(hook.command, "./gate");
        assert!(hook.matcher.is_none());
        assert_eq!(hook.timeout_secs, DEFAULT_TIMEOUT_SECS);
        assert_eq!(hook.on_failure, OnFailure::Block);
        assert!(hook.status_message.is_none());
    }

    #[test]
    fn every_field_is_read_and_order_is_kept() {
        let agent = agent(
            "hooks:\n  before_prompt:\n    - command: first\n      matcher: '工单 #\\d+'\n      \
             timeout: 5\n      on_failure: allow\n      status_message: 处理中\n    - command: second\n",
        )
        .unwrap();
        let [first, second] = agent.before_prompt_hooks() else {
            panic!("应有两条 hook");
        };
        assert_eq!(
            (first.command.as_str(), second.command.as_str()),
            ("first", "second")
        );
        let matcher = first.matcher.as_ref().unwrap();
        assert!(matcher.is_match("看下 工单 #42"));
        assert!(!matcher.is_match("看下工单"));
        assert_eq!(first.timeout_secs, 5);
        assert_eq!(first.on_failure, OnFailure::Allow);
        assert_eq!(first.status_message.as_deref(), Some("处理中"));
    }

    /// 写错的配置必须报错,不能变成「没有 hook」。
    #[test]
    fn a_misspelled_or_invalid_hook_is_an_error_instead_of_no_hook() {
        for yaml in [
            "hooks:\n  before_promt:\n    - command: x\n",
            "hooks:\n  before_prompt:\n    - comand: x\n",
            "hooks:\n  before_prompt:\n    - command: ' '\n",
            "hooks:\n  before_prompt:\n    - command: x\n      match: y\n",
            "hooks:\n  before_prompt:\n    - command: x\n      matcher: '['\n",
            "hooks:\n  before_prompt:\n    - command: x\n      timeout: 0\n",
            "hooks:\n  before_prompt:\n    - command: x\n      timeout: 1801\n",
            "hooks:\n  before_prompt:\n    - command: x\n      on_failure: ignore\n",
        ] {
            assert!(agent(yaml).is_err(), "{yaml:?}");
        }
    }
}
