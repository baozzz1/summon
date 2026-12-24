use crate::config::settings::PrimerReinject;

use super::CliDriver;

/// 无头捕获通道的默认与可覆盖策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadlessCapturePolicy {
    /// 仅支持长连接 RPC（如 Codex / Traex 的 app-server）。
    RpcOnly,
    /// 仅支持按轮无头子进程（如 agy）。
    CliSessionOnly,
    /// 默认 RPC（ACP），允许经 `runtime.capture: cli` 切到 CliSession（如 Cursor）。
    RpcOrCliSession,
    /// 不提供无头捕获通道，退回 Transcript（如 Claude / Other）。
    None,
}

/// 无头流式文本块的合并语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextStreamMode {
    /// 纯增量 token 流：每条增量片段无损追加，不走前缀快照合并。
    AppendDelta,
    /// 混合快照/分段流：按前缀重叠与分段规则归并。
    MixedSnapshots,
}

/// 被打断轮次的追问合成与 pending 恢复语义。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptedTurnPolicy {
    /// CLI 自身保留被打断上下文（如 Codex / Traex 的原生 rollout、Claude tmux 内存），
    /// 只需发「上轮已中断 + 追加正文」。
    RetainedByCli {
        /// 是否支持无头 `pending.json` 恢复（有 session_id 才可续接，否则 Drop）。
        headless_resume_with_sid: bool,
    },
    /// CLI 丢弃被打断那轮（如 Cursor / agy），必须重喂「原 prompt (+ partial) + 追加正文」；
    /// 无头恢复时有 sid 走 resume，无 sid 走 cold start。
    ReplayPromptAndPartial,
    /// 保守兜底：只发追加正文，不走无头 pending 恢复。
    AppendOnlyNoResume,
}

/// 一次性后台纯只读任务被拒绝的原因语义（不绑定具体驱动名）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShotReadOnlyRefusal {
    /// 一次性运行无法可靠关闭用户、企业或团队 hooks。
    HooksCannotBeDisabled,
    /// 后端尚无可靠的纯只读零工具一次性运行模式。
    NoReadOnlyMode,
    /// 未知 CLI。
    UnknownCli,
}

/// 一次性后台纯只读任务（洞察分析 / 文档评论起草）的支持度。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OneShotReadOnlySupport {
    /// 支持一次性只读运行（Claude `-p` / Codex & Traex 临时只读 thread）。
    Supported,
    /// 不支持一次性只读运行，并标明原因语义。
    Unsupported(OneShotReadOnlyRefusal),
}

/// 清除群覆盖后回到 CLI 默认的生效时机。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CliDefaultInheritTiming {
    /// 下次冷启新会话由 CLI 默认决定（如 Claude / Other）。
    NextSession,
    /// 持久化在线程上，到下次新会话才回到默认（如 Codex / Traex）。
    ThreadPersisted,
    /// 无头 CliSession 每轮起进程时不带对应 flag，下一轮即回到 CLI 默认（如 Cursor / agy）。
    NextTurnProcess,
}

/// 模型目录探测通道能力。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelCatalogSource {
    /// 由 app-server 主动上报（Codex / Traex）。
    AppServer,
    /// 仅在 CliSession 模式下由独立子命令刷新（Cursor / agy）。
    CliSubcommandInCliSession,
    /// 不自报目录（Claude / Other）。
    None,
}

/// 单个 CLI 后端的声明式能力表（单一事实源）。
///
/// 上层业务面向能力而非具体驱动名分支，新增 CLI 后端时在此集中声明一次即可。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DriverCapabilities {
    /// 规范短名（`"claude"` / `"codex"` / `"traex"` / `"cursor"` / `"agy"` / `""`）。
    pub canonical_name: &'static str,
    /// `Agent::headless()` 未显式配置时的默认值。
    pub default_headless: bool,
    /// 无头模式下的捕获通道策略（决定 `Agent::capture_mode()`）。
    pub headless_capture: HeadlessCapturePolicy,
    /// 本后端自有凭据环境变量前缀；异类凭据屏蔽集由全部已知后端的并集自动减去本集推导。
    pub owned_env_prefixes: &'static [&'static str],
    /// 未知 CLI 走 fail-closed：一次性只读进程屏蔽全部 `extra_env` 凭据。
    pub block_all_extra_credentials: bool,
    /// 无头 `CliSession` 运行入口是否展开并转发 `runtime.env` 与前置服务 `agent_env`。
    pub headless_forwards_extra_env: bool,
    /// PRIMER 的重注时机。
    pub primer_reinject: PrimerReinject,
    /// 是否支持同协议会话 fork。
    pub supports_fork: bool,
    /// 一次性只读分析与文档评论起草的支持度。
    pub one_shot_read_only: OneShotReadOnlySupport,
    /// 无头活动卡片是否只展示子任务摘要。
    pub child_summary_only: bool,
    /// 无头独立子进程（`TurnShape::OwnedProcess`）是否支持 CLI steer。
    pub supports_owned_process_steer: bool,
    /// 无头流式文本合并模式。
    pub text_stream_mode: TextStreamMode,
    /// `event_log::TailGrouper` 是否合并无 item 标记的连续思考/正文流。
    pub merge_unmarked_stream: bool,
    /// `event_log::TailGrouper` 是否合并无 item 标记的连续回复块。
    pub merge_unmarked_reply: bool,
    /// 被打断轮次的追问合成与 pending 恢复策略。
    pub interrupted_turn: InterruptedTurnPolicy,
    /// 清除群覆盖回落 CLI 默认时的生效语义。
    pub default_inherit_timing: CliDefaultInheritTiming,
    /// 模型目录探测来源。
    pub model_catalog: ModelCatalogSource,
}

const CLAUDE_CAPS: DriverCapabilities = DriverCapabilities {
    canonical_name: "claude",
    default_headless: false,
    headless_capture: HeadlessCapturePolicy::None,
    owned_env_prefixes: &["ANTHROPIC_", "CLAUDE_"],
    block_all_extra_credentials: false,
    headless_forwards_extra_env: false,
    primer_reinject: PrimerReinject::EveryStart,
    supports_fork: true,
    one_shot_read_only: OneShotReadOnlySupport::Supported,
    child_summary_only: false,
    supports_owned_process_steer: false,
    text_stream_mode: TextStreamMode::MixedSnapshots,
    merge_unmarked_stream: false,
    merge_unmarked_reply: false,
    interrupted_turn: InterruptedTurnPolicy::RetainedByCli {
        headless_resume_with_sid: false,
    },
    default_inherit_timing: CliDefaultInheritTiming::NextSession,
    model_catalog: ModelCatalogSource::None,
};

const CODEX_CAPS: DriverCapabilities = DriverCapabilities {
    canonical_name: "codex",
    default_headless: true,
    headless_capture: HeadlessCapturePolicy::RpcOnly,
    owned_env_prefixes: &["OPENAI_", "CODEX_"],
    block_all_extra_credentials: false,
    headless_forwards_extra_env: false,
    primer_reinject: PrimerReinject::EveryStart,
    supports_fork: true,
    one_shot_read_only: OneShotReadOnlySupport::Supported,
    child_summary_only: true,
    supports_owned_process_steer: false,
    text_stream_mode: TextStreamMode::MixedSnapshots,
    merge_unmarked_stream: false,
    merge_unmarked_reply: true,
    interrupted_turn: InterruptedTurnPolicy::RetainedByCli {
        headless_resume_with_sid: true,
    },
    default_inherit_timing: CliDefaultInheritTiming::ThreadPersisted,
    model_catalog: ModelCatalogSource::AppServer,
};

const TRAEX_CAPS: DriverCapabilities = DriverCapabilities {
    canonical_name: "traex",
    default_headless: true,
    headless_capture: HeadlessCapturePolicy::RpcOnly,
    owned_env_prefixes: &["OPENAI_", "TRAE_"],
    block_all_extra_credentials: false,
    headless_forwards_extra_env: false,
    primer_reinject: PrimerReinject::EveryStart,
    supports_fork: true,
    one_shot_read_only: OneShotReadOnlySupport::Supported,
    child_summary_only: false,
    supports_owned_process_steer: false,
    text_stream_mode: TextStreamMode::MixedSnapshots,
    merge_unmarked_stream: false,
    merge_unmarked_reply: false,
    interrupted_turn: InterruptedTurnPolicy::RetainedByCli {
        headless_resume_with_sid: true,
    },
    default_inherit_timing: CliDefaultInheritTiming::ThreadPersisted,
    model_catalog: ModelCatalogSource::AppServer,
};

const CURSOR_CAPS: DriverCapabilities = DriverCapabilities {
    canonical_name: "cursor",
    default_headless: true,
    headless_capture: HeadlessCapturePolicy::RpcOrCliSession,
    owned_env_prefixes: &["CURSOR_"],
    block_all_extra_credentials: false,
    headless_forwards_extra_env: true,
    primer_reinject: PrimerReinject::ColdStartOnly,
    supports_fork: false,
    one_shot_read_only: OneShotReadOnlySupport::Unsupported(
        OneShotReadOnlyRefusal::HooksCannotBeDisabled,
    ),
    child_summary_only: true,
    supports_owned_process_steer: true,
    text_stream_mode: TextStreamMode::MixedSnapshots,
    merge_unmarked_stream: true,
    merge_unmarked_reply: true,
    interrupted_turn: InterruptedTurnPolicy::ReplayPromptAndPartial,
    default_inherit_timing: CliDefaultInheritTiming::NextTurnProcess,
    model_catalog: ModelCatalogSource::CliSubcommandInCliSession,
};

const AGY_CAPS: DriverCapabilities = DriverCapabilities {
    canonical_name: "agy",
    default_headless: true,
    headless_capture: HeadlessCapturePolicy::CliSessionOnly,
    owned_env_prefixes: &["GEMINI_", "AGY_"],
    block_all_extra_credentials: false,
    headless_forwards_extra_env: true,
    primer_reinject: PrimerReinject::ColdStartOnly,
    supports_fork: false,
    one_shot_read_only: OneShotReadOnlySupport::Unsupported(OneShotReadOnlyRefusal::NoReadOnlyMode),
    child_summary_only: true,
    supports_owned_process_steer: true,
    text_stream_mode: TextStreamMode::AppendDelta,
    merge_unmarked_stream: true,
    merge_unmarked_reply: true,
    interrupted_turn: InterruptedTurnPolicy::ReplayPromptAndPartial,
    default_inherit_timing: CliDefaultInheritTiming::NextTurnProcess,
    model_catalog: ModelCatalogSource::CliSubcommandInCliSession,
};

const OTHER_CAPS: DriverCapabilities = DriverCapabilities {
    canonical_name: "",
    default_headless: false,
    headless_capture: HeadlessCapturePolicy::None,
    owned_env_prefixes: &[],
    block_all_extra_credentials: true,
    headless_forwards_extra_env: false,
    primer_reinject: PrimerReinject::EveryStart,
    supports_fork: false,
    one_shot_read_only: OneShotReadOnlySupport::Unsupported(OneShotReadOnlyRefusal::UnknownCli),
    child_summary_only: false,
    supports_owned_process_steer: false,
    text_stream_mode: TextStreamMode::MixedSnapshots,
    merge_unmarked_stream: false,
    merge_unmarked_reply: false,
    interrupted_turn: InterruptedTurnPolicy::AppendOnlyNoResume,
    default_inherit_timing: CliDefaultInheritTiming::NextSession,
    model_catalog: ModelCatalogSource::None,
};

impl CliDriver {
    /// 全部已知的一等 CLI 后端（不含 `Other`）。
    pub const KNOWN: &'static [CliDriver] = &[
        CliDriver::Claude,
        CliDriver::Codex,
        CliDriver::Traex,
        CliDriver::Cursor,
        CliDriver::Agy,
    ];

    /// 返回该后端的声明式能力表。
    pub const fn capabilities(self) -> &'static DriverCapabilities {
        match self {
            CliDriver::Claude => &CLAUDE_CAPS,
            CliDriver::Codex => &CODEX_CAPS,
            CliDriver::Traex => &TRAEX_CAPS,
            CliDriver::Cursor => &CURSOR_CAPS,
            CliDriver::Agy => &AGY_CAPS,
            CliDriver::Other => &OTHER_CAPS,
        }
    }

    /// 规范短名（未知后端为空串）。
    pub const fn canonical_name(self) -> &'static str {
        self.capabilities().canonical_name
    }

    /// 判断某环境变量键是否属于**其他**后端的凭据前缀（供一次性只读子进程做异类凭据隔离）。
    ///
    /// 由 `CliDriver::KNOWN` 中各后端的 `owned_env_prefixes` 自动推导，避免新增后端时维护 N×N 矩阵；
    /// `Other` 走 fail-closed 返回 `true`。
    pub fn is_foreign_credential_env(self, key: &str) -> bool {
        let caps = self.capabilities();
        if caps.block_all_extra_credentials {
            return true;
        }
        if caps
            .owned_env_prefixes
            .iter()
            .any(|prefix| key.starts_with(prefix))
        {
            return false;
        }
        Self::KNOWN.iter().any(|other| {
            *other != self
                && other
                    .capabilities()
                    .owned_env_prefixes
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_drivers_have_non_empty_canonical_names_and_round_trip() {
        // 穷举检查：新增 CliDriver 变体时此处编译报错，强制同步更新 CliDriver::KNOWN。
        let all_variants = [
            CliDriver::Claude,
            CliDriver::Codex,
            CliDriver::Traex,
            CliDriver::Cursor,
            CliDriver::Agy,
            CliDriver::Other,
        ];
        for driver in all_variants {
            let expected_in_known = match driver {
                CliDriver::Claude
                | CliDriver::Codex
                | CliDriver::Traex
                | CliDriver::Cursor
                | CliDriver::Agy => true,
                CliDriver::Other => false,
            };
            assert_eq!(
                CliDriver::KNOWN.contains(&driver),
                expected_in_known,
                "CliDriver::KNOWN membership mismatch for {driver:?}"
            );
        }
        for &driver in CliDriver::KNOWN {
            let name = driver.canonical_name();
            assert!(!name.is_empty(), "{driver:?} must have canonical_name");
            assert_eq!(CliDriver::from_kind(name), driver);
        }
        assert_eq!(CliDriver::Other.canonical_name(), "");
    }

    #[test]
    fn foreign_credential_isolation_matrix_matches_all_known_drivers() {
        let samples = [
            ("ANTHROPIC_API_KEY", CliDriver::Claude),
            ("CLAUDE_CODE_USE_BEDROCK", CliDriver::Claude),
            ("OPENAI_API_KEY", CliDriver::Codex),
            ("CODEX_HOME", CliDriver::Codex),
            ("TRAE_TOKEN", CliDriver::Traex),
            ("CURSOR_API_KEY", CliDriver::Cursor),
            ("GEMINI_API_KEY", CliDriver::Agy),
            ("AGY_ADC_AUTH", CliDriver::Agy),
        ];

        // 每个已知驱动只放行自有前缀（OPENAI_ 同时属于 Codex 与 Traex）以及非凭据普通键。
        for &driver in CliDriver::KNOWN {
            assert!(!driver.is_foreign_credential_env("CUSTOM_PROXY_URL"));
            for (key, _) in samples {
                let owned = driver
                    .capabilities()
                    .owned_env_prefixes
                    .iter()
                    .any(|p| key.starts_with(p));
                assert_eq!(
                    driver.is_foreign_credential_env(key),
                    !owned,
                    "driver={driver:?} key={key}"
                );
            }
        }

        assert_eq!(
            CliDriver::Traex.capabilities().interrupted_turn,
            CliDriver::Codex.capabilities().interrupted_turn
        );

        // Other 走 fail-closed，拒绝所有键。
        assert!(CliDriver::Other.is_foreign_credential_env("CUSTOM_PROXY_URL"));
        for (key, _) in samples {
            assert!(CliDriver::Other.is_foreign_credential_env(key));
        }
    }
}
