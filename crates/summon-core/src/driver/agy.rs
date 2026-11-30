//! Google Antigravity CLI (`agy`) 驱动:参数构造、模型与 effort 校验、无头命令约定。
//!
//! - 走 `agy -p --output-format stream-json --dangerously-skip-permissions`（`CliSession`），
//!   续接历史使用 `--conversation <id>`（同时兼容 v1.5.16 之前与之后的版本，`-r`/`--resume` 是其别名）。
//! - `--model` 与 `--effort` 是正交轴：`--effort` 接受 `low|medium|high|xhigh|max`。
//! - 无头模式下 TUI 无法交互答复工具确认框，托管会话默认加 `--dangerously-skip-permissions`
//!   （对齐 Claude `bypassPermissions` 与 Cursor `--yolo`）；用户 `~/.gemini/antigravity-cli/settings.json`
//!   中的 `deny` 规则仍由 `agy` 自身强制执行。

use super::{LaunchModel, ModelEffortError};

/// `agy --effort` 合法档位（与 `agy --help` / 官方 `/effort` 文档对齐）。
pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// 默认命令名。
pub fn default_cmd() -> &'static str {
    "agy"
}

/// agy 默认走无头 `stream-json`（`CliSession`），不是 tmux TUI 抓屏器。
pub fn captures() -> bool {
    false
}

/// 续接已有会话的 CLI 命令（tmux / 交互调试路径复用）。
pub fn resume_cmd(base: &str, id: &str) -> String {
    format!("{base} --conversation {id}")
}

/// 无头模式参数：`--output-format stream-json --dangerously-skip-permissions`，
/// 续接会话时附带 `--conversation <sid>`。
///
/// `_sys_prompt_file` 被忽略：agy CLI 没有 `--append-system-prompt-file`，PRIMER 由
/// `CliDriver::compose_first_prompt` 在冷启时前置进首条用户消息。
pub fn headless_args(resume: Option<&str>, _sys_prompt_file: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--dangerously-skip-permissions".to_string(),
    ];
    if let Some(sid) = resume {
        args.push("--conversation".to_string());
        args.push(sid.to_string());
    }
    args
}

/// 进程内不处理同轮追加，按 `CliSession` 单轮子进程语义走打断+重跑或排队。
pub fn interrupts_followup() -> bool {
    false
}

/// 把逻辑 `(model, effort)` 解析成 `agy` 启动参数。
///
/// `model` 走 `--model <id>`，`effort` 校验在 [`EFFORTS`] 范围内后走 `--effort <level>`；
/// 二者正交，可任意单独或同时传入。
pub fn resolve_launch(
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<LaunchModel, ModelEffortError> {
    let mut args = Vec::new();
    if let Some(m) = model.map(str::trim).filter(|s| !s.is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }
    if let Some(raw) = effort.map(str::trim).filter(|s| !s.is_empty()) {
        let lower = raw.to_ascii_lowercase();
        if !EFFORTS.contains(&lower.as_str()) {
            return Err(ModelEffortError::InvalidEffort {
                cli: "agy",
                value: raw.to_string(),
                allowed: EFFORTS.join("/"),
            });
        }
        args.push("--effort".to_string());
        args.push(lower);
    }
    Ok(LaunchModel { args })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headless_args_cold_start_and_resume() {
        assert_eq!(
            headless_args(None, Some("/tmp/unused.txt")),
            vec![
                "--output-format",
                "stream-json",
                "--dangerously-skip-permissions",
            ]
        );
        assert_eq!(
            headless_args(Some("conv-123"), None),
            vec![
                "--output-format",
                "stream-json",
                "--dangerously-skip-permissions",
                "--conversation",
                "conv-123",
            ]
        );
    }

    #[test]
    fn resolve_launch_accepts_model_and_all_legal_efforts() {
        assert!(resolve_launch(None, None).unwrap().args.is_empty());
        assert_eq!(
            resolve_launch(Some("gemini-4-neon-high"), Some("XHIGH"))
                .unwrap()
                .args,
            vec!["--model", "gemini-4-neon-high", "--effort", "xhigh"]
        );
        for level in EFFORTS {
            let args = resolve_launch(None, Some(level)).unwrap().args;
            assert_eq!(args, vec!["--effort", *level]);
        }
    }

    #[test]
    fn resolve_launch_rejects_unknown_effort() {
        let err = resolve_launch(Some("gemini-4-neon-high"), Some("ultra")).unwrap_err();
        assert_eq!(
            err,
            ModelEffortError::InvalidEffort {
                cli: "agy",
                value: "ultra".to_string(),
                allowed: "low/medium/high/xhigh/max".to_string(),
            }
        );
    }

    #[test]
    fn resume_cmd_uses_conversation_flag() {
        assert_eq!(
            resume_cmd("/opt/homebrew/bin/agy", "abc-123"),
            "/opt/homebrew/bin/agy --conversation abc-123"
        );
    }
}
