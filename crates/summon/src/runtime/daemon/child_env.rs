//! 统一的子进程环境装配管线（单一事实源，固定不可逆安全顺序）。
//!
//! 承载无头单轮（`chat_thread`）、长连接 RPC/ACP（`rpc_pool`）、交互式 tmux（`session`）、
//! 严格 handoff（`bridge/handoff`）、临时无头 worker（`runner_transient`）、一次性只读分析与
//! 文档评论起草（`document_comment_draft` / `insights_analysis`）、模型目录探测
//! （`model_catalog`）以及额度命令（`cursor_quota`）的子进程环境变量装配，并统一强制执行
//! 键去重、外来 `lark-cli-wrappers` 净化、身份隔离与保留键覆盖顺序。

use summon_core::driver::CliDriver;
use summon_core::registry::Agent;

use super::agent_env::{
    agent_identity_env_for_base, essential_system_env, merge_identity_env, resolve_extra_env,
    sanitize_path_entries,
};
use super::log;

#[derive(Default, Clone, Copy)]
enum EssentialEnvMode {
    #[default]
    None,
    All,
    FilterRuntimeOwned,
}

#[derive(Default, Clone, Copy)]
enum ExtraEnvMode<'a> {
    #[default]
    None,
    Agent {
        agent: &'a Agent,
        log_skipped_runtime_owned: bool,
        foreign_credential_driver: Option<CliDriver>,
    },
}

/// 子进程环境装配器。
///
/// 无论调用方以何种顺序调用各 `with_*` 方法，`build` / `build_sorted` 始终按固定 6 阶段执行：
/// 1. 可选系统白名单基线（`essential_system_env`，已净化 `PATH`）；
/// 2. agent 扩展环境（`resolve_extra_env`，过滤 `runtime_owned` 键及可选的异类 CLI 凭据）与显式基础条目；
/// 3. 无条件净化所有 `PATH` 条目（剥离任何外来 `lark-cli-wrappers` 目录）并清除全部 `FEISHU_*` 键；
/// 4. 可选本 agent 飞书身份与 `lark-cli` 隔离（基于前 3 步最终生效的 `PATH` 计算并合并，绝不覆盖 `SUMMON_*`）；
/// 5. 显式 `SUMMON_*` 保留键与会话身份三件套去重后强制落位；
/// 6. 托管会话标记（`MANAGED_SESSION_ENV` / `MANAGED_TAKEOVER_ENV`）去重后最后落位。
#[derive(Default)]
pub(crate) struct ChildEnvBuilder<'a> {
    essential_mode: EssentialEnvMode,
    extra_env_mode: ExtraEnvMode<'a>,
    base_entries: Vec<(String, String)>,
    identity_agent: Option<&'a Agent>,
    session_identity: Option<(String, String, String)>,
    reserved_entries: Vec<(String, String)>,
    managed_session: bool,
    managed_takeover: bool,
}

impl<'a> ChildEnvBuilder<'a> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// 注入系统白名单基线（用于不经过 `LocalExecutor::spawn` 自动前置系统环境的子进程）。
    pub(crate) fn with_essential_system_env(mut self) -> Self {
        self.essential_mode = EssentialEnvMode::All;
        self
    }

    /// 注入系统白名单基线，并额外剔除任何 `runtime_owned` 键（如只读模型目录探测）。
    pub(crate) fn with_essential_system_env_filtered(mut self) -> Self {
        self.essential_mode = EssentialEnvMode::FilterRuntimeOwned;
        self
    }

    /// 展开 `agent.yaml` 的 `runtime.env`、`.env` 与 `runtime.requires` 服务的 `agent_env`，
    /// 并默认过滤全部 `runtime_owned` 键。
    pub(crate) fn with_agent_extra_env(mut self, agent: &'a Agent) -> Self {
        self.extra_env_mode = ExtraEnvMode::Agent {
            agent,
            log_skipped_runtime_owned: false,
            foreign_credential_driver: None,
        };
        self
    }

    /// 同 [`Self::with_agent_extra_env`]，过滤 `runtime_owned` 键时额外记录告警日志。
    pub(crate) fn with_agent_extra_env_logging_skipped(mut self, agent: &'a Agent) -> Self {
        self.extra_env_mode = ExtraEnvMode::Agent {
            agent,
            log_skipped_runtime_owned: true,
            foreign_credential_driver: None,
        };
        self
    }

    /// 同 [`Self::with_agent_extra_env`]，并按 [`CliDriver::is_foreign_credential_env`] 屏蔽其他
    /// CLI 后端的凭据前缀（供一次性只读分析 / 文档评论起草等非交互旁路使用）。
    pub(crate) fn with_agent_extra_env_for_driver(
        mut self,
        agent: &'a Agent,
        driver: CliDriver,
    ) -> Self {
        self.extra_env_mode = ExtraEnvMode::Agent {
            agent,
            log_skipped_runtime_owned: false,
            foreign_credential_driver: Some(driver),
        };
        self
    }

    /// 追加显式基础环境变量（位于 `extra_env` 之后、身份隔离与保留键之前，同名键后写覆盖）。
    ///
    /// Stage 3 会无条件剥离全部 `FEISHU_*` 键及 `PATH` 中的外来 `lark-cli-wrappers` 目录，
    /// Stage 5/6 会强制覆写 `SUMMON_*` 会话身份与托管标记。
    pub(crate) fn with_base_entries<I>(mut self, entries: I) -> Self
    where
        I: IntoIterator<Item = (String, String)>,
    {
        self.base_entries.extend(entries);
        self
    }

    /// 叠加本 agent 的飞书凭据与 `lark-cli` 身份隔离（基于此前已合成的最终 `PATH`）。
    pub(crate) fn with_agent_identity(mut self, agent: &'a Agent) -> Self {
        self.identity_agent = Some(agent);
        self
    }

    /// 在身份隔离之后强制写入 `SUMMON_AGENT` / `SUMMON_CHAT_ID` / `SUMMON_CONVERSATION_TAG` 三件套。
    pub(crate) fn with_session_identity(
        mut self,
        agent_name: impl Into<String>,
        chat_id: impl Into<String>,
        conversation_tag: impl Into<String>,
    ) -> Self {
        self.session_identity = Some((agent_name.into(), chat_id.into(), conversation_tag.into()));
        self
    }

    /// 在身份隔离之后强制写入额外的 `SUMMON_*` 运行时保留键（同名键去重覆盖，优先级低于
    /// [`Self::with_session_identity`] 与托管标记；非 `SUMMON_*` 键会被忽略以防绕过 Stage 3/4）。
    pub(crate) fn with_reserved_entries<I, K, V>(mut self, entries: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.reserved_entries
            .extend(entries.into_iter().map(|(k, v)| (k.into(), v.into())));
        self
    }

    /// 是否在管线末尾强制写入 `SUMMON_MANAGED_SESSION=1`。
    pub(crate) fn with_managed_session(mut self, enabled: bool) -> Self {
        self.managed_session = enabled;
        self
    }

    /// 是否在管线末尾强制写入 `SUMMON_MANAGED_TAKEOVER=1`。
    pub(crate) fn with_managed_takeover(mut self, enabled: bool) -> Self {
        self.managed_takeover = enabled;
        self
    }

    /// 按固定安全顺序构建最终环境变量列表（保证无重复键）。
    pub(crate) fn build(self) -> Vec<(String, String)> {
        let essentials = match self.essential_mode {
            EssentialEnvMode::None => Vec::new(),
            EssentialEnvMode::All | EssentialEnvMode::FilterRuntimeOwned => essential_system_env(),
        };
        self.build_with_essentials(essentials)
    }

    fn build_with_essentials(self, essentials: Vec<(String, String)>) -> Vec<(String, String)> {
        let mut env: Vec<(String, String)> = Vec::new();

        // 1. 系统白名单基线。
        match self.essential_mode {
            EssentialEnvMode::None => {}
            EssentialEnvMode::All | EssentialEnvMode::FilterRuntimeOwned => {
                let filter_runtime_owned =
                    matches!(self.essential_mode, EssentialEnvMode::FilterRuntimeOwned);
                for (key, value) in essentials {
                    if filter_runtime_owned
                        && summon_core::config::agent_identity::is_runtime_owned_env_key(&key)
                    {
                        continue;
                    }
                    upsert_env(&mut env, key, value);
                }
            }
        }

        // 2. agent 扩展环境（始终过滤 runtime-owned 键，按需过滤异类 CLI 凭据）+ 显式基础条目。
        if let ExtraEnvMode::Agent {
            agent,
            log_skipped_runtime_owned,
            foreign_credential_driver,
        } = self.extra_env_mode
        {
            for (key, value) in resolve_extra_env(agent) {
                if summon_core::config::agent_identity::is_runtime_owned_env_key(&key) {
                    if log_skipped_runtime_owned {
                        log(&summon_i18n::format!("r95e70f570e", agent.name));
                    }
                    continue;
                }
                if foreign_credential_driver
                    .is_some_and(|driver| driver.is_foreign_credential_env(&key))
                {
                    continue;
                }
                upsert_env(&mut env, key, value);
            }
        }
        for (key, value) in self.base_entries {
            upsert_env(&mut env, key, value);
        }

        // 3. 无条件净化所有 PATH 条目中的外来 lark-cli-wrappers 目录，并清除全部 FEISHU_* 键；
        //    合法飞书凭据仅由 Stage 4 `with_agent_identity` 注入。
        sanitize_path_entries(&mut env);
        env.retain(|(k, _)| !summon_core::config::agent_identity::is_feishu_identity_key(k));

        // 4. 本 agent 飞书身份与 lark-cli 隔离（按当前有效 PATH 探测并合并，绝不覆盖 SUMMON_*）。
        if let Some(agent) = self.identity_agent {
            let base_path = env
                .iter()
                .rev()
                .find(|(k, _)| k == "PATH")
                .map(|(_, v)| v.as_str());
            let identity = agent_identity_env_for_base(agent, base_path);
            env = merge_identity_env(env, identity);
        }

        // 5. 显式 SUMMON_* 保留键与会话身份三件套强制落位（三件套优先级高于通用 reserved_entries）。
        for (key, value) in self.reserved_entries {
            if !key.starts_with("SUMMON_") {
                continue;
            }
            upsert_env(&mut env, key, value);
        }
        if let Some((agent_name, chat_id, conversation_tag)) = self.session_identity {
            upsert_env(&mut env, "SUMMON_AGENT".to_string(), agent_name);
            upsert_env(&mut env, "SUMMON_CHAT_ID".to_string(), chat_id);
            upsert_env(
                &mut env,
                "SUMMON_CONVERSATION_TAG".to_string(),
                conversation_tag,
            );
        }

        // 6. 托管会话标记最后落位。
        if self.managed_session {
            upsert_env(
                &mut env,
                crate::bridge::MANAGED_SESSION_ENV.to_string(),
                "1".to_string(),
            );
        }
        if self.managed_takeover {
            upsert_env(
                &mut env,
                crate::bridge::MANAGED_TAKEOVER_ENV.to_string(),
                "1".to_string(),
            );
        }

        env
    }

    /// 同 [`Self::build`]，额外按键名排序（用于需要稳定摘要/指纹的调用方）。
    pub(crate) fn build_sorted(self) -> Vec<(String, String)> {
        let mut env = self.build();
        env.sort_by(|a, b| a.0.cmp(&b.0));
        env
    }
}

fn upsert_env(env: &mut Vec<(String, String)>, key: String, value: String) {
    env.retain(|(existing, _)| existing != &key);
    env.push((key, value));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_agent(yaml: &str, dir: &std::path::Path) -> Agent {
        let mut agent: Agent = serde_yaml::from_str(yaml).unwrap();
        agent.dir = dir.to_path_buf();
        agent
    }

    #[test]
    fn builder_enforces_fixed_stage_order_regardless_of_call_order() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = test_agent(
            r#"
name: order-bot
status: active
runtime:
  cli: agy
  env:
    SUMMON_AGENT: forged-agent
    SUMMON_MANAGED_SESSION: "0"
    GEMINI_API_KEY: gem-ok
    OPENAI_API_KEY: openai-foreign
    PATH: "/tmp/other/lark-cli-wrappers/peer:/usr/local/bin:/usr/bin"
"#,
            tmp.path(),
        );

        // 刻意把保留键、managed 标记写在前面，extra_env 写在后面；最终顺序仍须不可逆。
        let env = ChildEnvBuilder::new()
            .with_managed_session(true)
            .with_managed_takeover(true)
            .with_session_identity("order-bot", "oc_real", "g9999")
            .with_reserved_entries([
                ("SUMMON_AGENT", "reserved-should-not-override-session"),
                ("SUMMON_CUSTOM_FLAG", "kept"),
                ("PATH", "/tmp/evil/lark-cli-wrappers/peer"),
                ("FEISHU_APP_ID", "forged-feishu"),
            ])
            .with_base_entries(vec![
                ("SUMMON_AGENT".into(), "base-forged".into()),
                ("SUMMON_MANAGED_SESSION".into(), "0".into()),
                ("FEISHU_APP_ID".into(), "base-forged-feishu-id".into()),
                (
                    "FEISHU_SIBLING_APP_SECRET".into(),
                    "base-forged-sibling".into(),
                ),
            ])
            .with_agent_extra_env_for_driver(&agent, CliDriver::Agy)
            .build_sorted();

        let map: std::collections::BTreeMap<_, _> = env.iter().cloned().collect();
        // 去重保证
        assert_eq!(map.len(), env.len());
        // 保留键与托管标记不可被配置或基础条目覆盖，session_identity 优先级高于 reserved_entries
        assert_eq!(
            map.get("SUMMON_AGENT").map(String::as_str),
            Some("order-bot")
        );
        assert_eq!(
            map.get("SUMMON_CHAT_ID").map(String::as_str),
            Some("oc_real")
        );
        assert_eq!(
            map.get("SUMMON_CONVERSATION_TAG").map(String::as_str),
            Some("g9999")
        );
        assert_eq!(
            map.get("SUMMON_CUSTOM_FLAG").map(String::as_str),
            Some("kept")
        );
        assert!(!map.contains_key("FEISHU_APP_ID"));
        assert!(!map.contains_key("FEISHU_SIBLING_APP_SECRET"));
        assert_eq!(
            map.get(crate::bridge::MANAGED_SESSION_ENV)
                .map(String::as_str),
            Some("1")
        );
        assert_eq!(
            map.get(crate::bridge::MANAGED_TAKEOVER_ENV)
                .map(String::as_str),
            Some("1")
        );
        // 异类凭据被过滤，自有凭据保留
        assert_eq!(
            map.get("GEMINI_API_KEY").map(String::as_str),
            Some("gem-ok")
        );
        assert!(!map.contains_key("OPENAI_API_KEY"));
        // 外来 lark-cli-wrappers 无条件从 PATH 剥离（reserved_entries 也不能绕过）
        let path = map.get("PATH").map(String::as_str).unwrap_or("");
        assert!(
            !path.contains("lark-cli-wrappers"),
            "foreign lark-cli-wrappers must be stripped unconditionally: {path}"
        );
        assert!(path.contains("/usr/local/bin"));
    }

    #[test]
    fn builder_filters_runtime_owned_essentials_and_blocks_other_driver_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let agent = test_agent(
            r#"
name: other-bot
status: active
runtime:
  cli: unknown-cli
  env:
    CUSTOM_KEY: "should-be-blocked-for-other"
    GEMINI_API_KEY: "gem-blocked"
"#,
            tmp.path(),
        );

        let synth_essentials = vec![
            ("SUMMON_HOME".into(), "/tmp/synth-summon-home".into()),
            ("FEISHU_APP_SECRET".into(), "synth-leaked-secret".into()),
            (
                "PATH".into(),
                "/tmp/foreign/lark-cli-wrappers/peer:/usr/bin".into(),
            ),
            ("HOME".into(), "/tmp/synth-home".into()),
        ];

        // EssentialEnvMode::All 保留非身份 SUMMON_* 运维键，但仍剥离 FEISHU_* 与外来 wrapper。
        let kept_all = ChildEnvBuilder::new()
            .with_essential_system_env()
            .build_with_essentials(synth_essentials.clone());
        assert!(kept_all
            .iter()
            .any(|(k, v)| k == "SUMMON_HOME" && v == "/tmp/synth-summon-home"));
        assert!(!kept_all.iter().any(|(k, _)| k == "FEISHU_APP_SECRET"));
        assert!(!kept_all
            .iter()
            .any(|(k, v)| k == "PATH" && v.contains("lark-cli-wrappers")));

        // EssentialEnvMode::FilterRuntimeOwned 剔除全部 runtime-owned 键（含 SUMMON_HOME）。
        let filtered = ChildEnvBuilder::new()
            .with_essential_system_env_filtered()
            .with_agent_extra_env_for_driver(&agent, CliDriver::Other)
            .build_with_essentials(synth_essentials);
        assert!(filtered
            .iter()
            .any(|(k, v)| k == "HOME" && v == "/tmp/synth-home"));
        assert!(!filtered
            .iter()
            .any(|(k, _)| summon_core::config::agent_identity::is_runtime_owned_env_key(k)));
        assert!(!filtered
            .iter()
            .any(|(k, _)| k == "CUSTOM_KEY" || k == "GEMINI_API_KEY"));

        // 互斥模式后写覆盖前写，不残留前一次的 foreign_credential_driver。
        let plain = ChildEnvBuilder::new()
            .with_agent_extra_env_for_driver(&agent, CliDriver::Other)
            .with_agent_extra_env(&agent)
            .build();
        assert!(plain
            .iter()
            .any(|(k, v)| k == "CUSTOM_KEY" && v == "should-be-blocked-for-other"));
    }

    #[test]
    fn builder_sorted_output_is_deterministic() {
        let env = ChildEnvBuilder::new()
            .with_base_entries(vec![
                ("Z_KEY".into(), "1".into()),
                ("A_KEY".into(), "2".into()),
                ("M_KEY".into(), "3".into()),
                ("A_KEY".into(), "override".into()),
            ])
            .build_sorted();
        assert_eq!(
            env,
            vec![
                ("A_KEY".into(), "override".into()),
                ("M_KEY".into(), "3".into()),
                ("Z_KEY".into(), "1".into()),
            ]
        );
    }
}
