//! 群目录按同一套安装下的 chat tag 共享。升级边界按 Bot 记录，
//! 这样同群历史会话可以各自续用原工作目录，也不会覆盖用户的 /cd。

use std::fs;
use std::io::{self, ErrorKind};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use summon_core::registry::{chat_tag, Agent};

fn workspace_root(agent: &Agent) -> Option<PathBuf> {
    if crate::remote_tools::integration::binding(agent).is_some()
        || Path::new(&agent.working_dir()?) != agent.dir.join("workspace")
    {
        return None;
    }
    // 交互式 rollout 只能按 cwd 和时间回捞 SID，同群不同 Bot 不能共用查找目录。
    use summon_core::driver::{CliDriver, IdAcquire};
    if !agent.capture_mode().is_headless()
        && CliDriver::from_kind(agent.cli_kind()).id_acquisition() == IdAcquire::CaptureRollout
    {
        return Some(agent.dir.join("workspaces"));
    }
    Some(agent.dir.parent()?.parent()?.join("workspaces"))
}

fn snapshot(agent: &Agent) -> PathBuf {
    agent.state_dir().join("runtime/legacy-group-workspaces-v1")
}

fn directory_or_missing(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(true),
        Ok(_) => Err(io::Error::new(
            ErrorKind::InvalidInput,
            path.display().to_string(),
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

fn mark(staging: &Path, tag: &str) -> io::Result<()> {
    if tag.len() == 17 && tag.starts_with('g') && tag[1..].bytes().all(|c| c.is_ascii_hexdigit()) {
        fs::create_dir_all(staging.join(tag))?;
    }
    Ok(())
}

/// 在接收入站前一次性发布完整快照。中途失败时不提交，重启可重试；
/// 只存 tag，使用户之后显式设置的目录仍能生效。
pub(super) fn migrate(agent: &Agent) -> io::Result<()> {
    // runtime.working_dir 可热重载，升级边界必须独立于接入时的目录配置。
    let index = snapshot(agent);
    if directory_or_missing(&index)? {
        return Ok(());
    }
    let runtime = agent.state_dir().join("runtime");
    fs::create_dir_all(&runtime)?;
    let pending = tempfile::tempdir_in(&runtime)?;
    for component in ["runtime/chats", "sessions", "threads"] {
        let entries = match fs::read_dir(agent.state_dir().join(component)) {
            Ok(entries) => entries,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let path = entry?.path();
            if component != "runtime/chats" {
                if let Some(tag) = path.file_name().and_then(|s| s.to_str()) {
                    mark(pending.path(), tag)?;
                }
                continue;
            }
            let ext = path.extension().and_then(|s| s.to_str());
            if !matches!(ext, Some("meta" | "session" | "previous-session" | "cwd")) {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                mark(pending.path(), stem.rsplit('-').next().unwrap_or_default())?;
            }
            if ext == Some("meta") {
                let meta = summon_core::chat_meta::ChatMeta::parse(&fs::read_to_string(&path)?);
                if let Some(tag) = meta.tag {
                    mark(pending.path(), &tag)?;
                }
                if let Some(id) = meta
                    .chat_id
                    .filter(|_| meta.chat_type.as_deref() != Some("p2p"))
                {
                    mark(pending.path(), &chat_tag("group", &id))?;
                }
            }
        }
    }
    fs::rename(pending.path(), index)
}

/// 只读入口也能预测首轮目录。会话名与群 tag 必须同时匹配，
/// 避免把私聊、临时 worker 或接管的外部会话当作新群。
pub(super) fn candidate(
    agent: &Agent,
    session: &str,
    chat_id: Option<&str>,
) -> Option<summon_core::work_dir::WorkDirCandidate> {
    use summon_core::work_dir::{WorkDirCandidate, WorkDirSource};
    let id = chat_id?;
    if session != agent.tmux_name_for_chat("group", id, false) {
        return None;
    }
    let root = workspace_root(agent)?;
    let tag = chat_tag("group", id);
    let index = snapshot(agent);
    let target = root.join(&tag);
    // 快照不可读时不能把群判成新群，也不能回退到公共目录。
    let available = match directory_or_missing(&index).and_then(|ready| {
        if !ready {
            return Err(ErrorKind::NotFound.into());
        }
        directory_or_missing(&index.join(&tag))
    }) {
        Ok(true) => return None,
        Ok(false) => directory_or_missing(&root)
            .and_then(|_| directory_or_missing(&target))
            .is_ok(),
        Err(_) => false,
    };
    Some(WorkDirCandidate::new(
        WorkDirSource::GroupWorkspace,
        target.display().to_string(),
        available,
    ))
}

pub(super) fn prepare(path: &Path) -> io::Result<()> {
    for dir in [path.parent().ok_or(ErrorKind::InvalidInput)?, path] {
        match fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => (),
            Err(e) if e.kind() == ErrorKind::AlreadyExists && directory_or_missing(dir)? => (),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
