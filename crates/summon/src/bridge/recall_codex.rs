//! Codex TUI 的显式接管。共享服务按线程释放，只有独占 rollout 的独立终端才可请求退出。
use super::process_probe::{observe_exact_fingerprint, probe_exact_process, ExactProcessStatus};
use super::recall::RecallSourceObservation;
use super::recall_headless::{ensure_not_open, open_processes, HeadlessRecallCandidate};
use super::store::BridgeStore;
use crate::observe::external_sessions::{
    discover_terminal_processes, is_rollout, lsof_names, parse_codex_tui_session, TerminalProvider,
};
use anyhow::{ensure, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use summon_core::bridge::ProcessFingerprint;
use summon_core::recall::{RecallOwnership, RecallProvider};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Source {
    path: PathBuf,
    device: u64,
    inode: u64,
    cwd: String,
    turn_id: Option<String>,
    // 长轮次可能已把 task_started 挤出扫描范围。此时文件变化也要求刷新卡片。
    untracked_len: Option<u64>,
    /// 记录实际端点，不能在点击时自动切到新 daemon，也不允许退回到给共享进程发信号。
    socket: Option<PathBuf>,
}

pub(super) fn codex_home() -> Result<PathBuf> {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|p| p.join(".codex")))
        .context(summon_i18n::text!("rde14ef2c2a"))
}

fn shared_server(home: &Path) -> Option<(u32, PathBuf)> {
    use nix::sys::socket::{getsockopt, sockopt};
    let path = home
        .join("app-server-control/app-server-control.sock")
        .canonicalize()
        .ok()?;
    let stream = UnixStream::connect(&path).ok()?;
    #[cfg(target_os = "macos")]
    let (pid, uid) = (
        getsockopt(&stream, sockopt::LocalPeerPid).ok()?,
        nix::unistd::getpeereid(&stream).ok()?.0.as_raw(),
    );
    #[cfg(target_os = "linux")]
    let (pid, uid) = {
        let cred = getsockopt(&stream, sockopt::PeerCredentials).ok()?;
        (cred.pid(), cred.uid())
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (pid, uid) = (0, 0);
    (pid > 1 && uid == nix::unistd::getuid().as_raw()).then_some((pid as u32, path))
}

pub(super) fn mark_shared_sessions(home: &Path, entries: &mut [HeadlessRecallCandidate]) {
    let Some((pid, _)) = shared_server(home) else {
        return;
    };
    let files = lsof_names(&[pid], false);
    let Some(paths) = files.get(&pid) else { return };
    for entry in entries {
        if paths.contains(&entry.source_path) {
            entry.candidate.live_pid = Some(pid);
        }
    }
}

fn stale() -> &'static str {
    summon_i18n::text!("r1b843af126")
}

fn same_file(source: &Source, path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.dev() == source.device && m.ino() == source.inode)
}

fn standalone(process: &ProcessFingerprint, path: &Path) -> bool {
    let program = summon_core::tools::resolve(summon_core::tools::Tool::Codex);
    let executable = summon_core::tools::find_executable(
        &program,
        &std::env::var_os("PATH").unwrap_or_default(),
    )
    .and_then(|path| path.canonicalize().ok());
    if executable.as_deref() != Some(Path::new(&process.executable)) {
        return false;
    }
    discover_terminal_processes().into_iter().any(|p| {
        p.pid == process.pid
            && p.provider == TerminalProvider::Codex
            && p.open_files.iter().filter(|f| is_rollout(f)).eq([path])
    })
}

fn snapshot(entry: &HeadlessRecallCandidate, home: &Path) -> Result<(ProcessFingerprint, Source)> {
    let item = &entry.candidate;
    let path = &entry.source_path;
    let pid = item.live_pid.context(stale())?;
    let parsed = parse_codex_tui_session(path)?.context(stale())?;
    ensure!(
        item.provider == RecallProvider::Codex
            && item.ownership == RecallOwnership::External
            && uuid::Uuid::parse_str(&item.sid).is_ok_and(|id| id.to_string() == item.sid)
            && path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.ends_with(&format!("-{}.jsonl", item.sid)))
            && path
                .canonicalize()?
                .starts_with(home.join("sessions").canonicalize()?)
            && parsed.id == item.sid
            && parsed.cwd.as_ref() == Some(&item.cwd),
        stale()
    );
    let metadata = path.symlink_metadata()?;
    ensure!(
        metadata.is_file() && metadata.uid() == nix::unistd::getuid().as_raw(),
        stale()
    );
    let process = observe_exact_fingerprint(pid)?.context(stale())?;
    ensure!(
        Path::new(&process.executable)
            .file_name()
            .is_some_and(|name| name == "codex"),
        stale()
    );
    let socket = shared_server(home)
        .filter(|(owner, _)| *owner == pid)
        .map(|(_, s)| s);
    ensure!(socket.is_some() || standalone(&process, path), stale());
    Ok((
        process,
        Source {
            path: path.clone(),
            device: metadata.dev(),
            inode: metadata.ino(),
            cwd: item.cwd.clone(),
            untracked_len: parsed.turn_id.is_none().then_some(metadata.len()),
            turn_id: parsed.turn_id,
            socket,
        },
    ))
}

pub(super) fn observe(
    entry: &HeadlessRecallCandidate,
    store: &BridgeStore,
    now_ms: u64,
) -> Result<String> {
    let (process, source) = snapshot(entry, &codex_home()?)?;
    let mut observation = RecallSourceObservation::new(&entry.candidate.sid, process, now_ms);
    observation.codex = Some(source);
    store.persist_recall_source_observation(&observation)?;
    Ok(observation.id)
}

fn verify(
    entry: &HeadlessRecallCandidate,
    observation: &RecallSourceObservation,
    home: &Path,
) -> Result<()> {
    ensure!(
        entry.candidate.sid == observation.sid && observation.codex.is_some(),
        stale()
    );
    let (current, source) = snapshot(entry, home)?;
    ensure!(
        current == observation.process
            && Some(&source) == observation.codex.as_ref()
            && open_processes(&source.path)? == std::collections::HashSet::from([current.pid])
            && probe_exact_process(&current)? == ExactProcessStatus::AliveExact,
        stale()
    );
    Ok(())
}

fn release_command(program: &Path, op: &str, socket: &Path) -> Result<Command> {
    let mut command = Command::new(program);
    match op {
        "archive" => command.args([
            "archive",
            "--remote",
            &format!("unix://{}", socket.to_str().context(stale())?),
        ]),
        // 经共享服务恢复会广播 thread/unarchived，仍在运行的 TUI 随即自动 resume，
        // 重新占用原文件。独立恢复只更新本地存储，原终端保留在已归档页面。
        "unarchive" => command.args(["--no-daemon", "unarchive"]),
        _ => anyhow::bail!(stale()),
    };
    Ok(command)
}

fn run_cli(command: &mut Command, home: &Path) -> Result<()> {
    let mut child = command
        .env_clear()
        .envs(crate::runtime::daemon::essential_system_env())
        .env("CODEX_HOME", home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(status) = child.try_wait()? {
            ensure!(status.success(), summon_i18n::format!("rac2418eb28"));
            return Ok(());
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            anyhow::bail!(summon_i18n::text!("rac2418eb28"));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Codex 没有强制退订其他客户端的接口。原生 archive 只关闭指定线程，unarchive
/// 将同一文件移回 sessions。即使 archive 回执丢失也要检查并恢复，绝不覆盖另一份文件。
fn release_shared(
    source: &Source,
    home: &Path,
    sid: &str,
    mut run: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let archived = home
        .join("archived_sessions")
        .join(source.path.file_name().context(stale())?);
    ensure!(!archived.try_exists()?, stale());
    let result = run("archive");
    let moved = same_file(source, &archived) && !source.path.try_exists()?;
    if moved {
        let _ = run("unarchive");
        if same_file(source, &archived) && !source.path.try_exists()? {
            let _ = run("unarchive");
        }
    }
    ensure!(
        same_file(source, &source.path) && !archived.try_exists()?,
        summon_i18n::format!("r021d6a401d")
    );
    result?;
    ensure!(moved, summon_i18n::format!("rac2418eb28"));
    Ok(())
}

pub(crate) fn take_over(
    entry: &HeadlessRecallCandidate,
    store: &BridgeStore,
    id: &str,
) -> Result<()> {
    let observation = store.load_recall_source_observation(id)?;
    let home = codex_home()?;
    let source = observation.codex.as_ref().context(stale())?;
    let sid = &observation.sid;
    if let Some(socket) = &source.socket {
        let program = summon_core::tools::resolve(summon_core::tools::Tool::Codex);
        // 旧版 CLI 可能不支持独立恢复。先确认参数可用，再操作源会话。
        run_cli(
            release_command(&program, "unarchive", socket)?.arg("--help"),
            &home,
        )?;
        verify(entry, &observation, &home)?;
        release_shared(source, &home, sid, |op| {
            run_cli(release_command(&program, op, socket)?.arg(sid), &home)
        })?;
    } else {
        super::handoff::signal_exact_interactive_source(&observation.process, || {
            verify(entry, &observation, &home)
        })?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while probe_exact_process(&observation.process)? != ExactProcessStatus::Gone {
            ensure!(Instant::now() < deadline, stale());
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    ensure!(same_file(source, &entry.source_path), stale());
    if source.socket.is_none() {
        // 旧版独立 TUI 响应退出时可能来不及写 turn_aborted。只在已确认该进程退出、
        // 文件稳定且无人打开时接受原轮次。历史卡和共享服务仍要求明确的终态。
        let before = source.path.metadata()?;
        std::thread::sleep(Duration::from_millis(150));
        let parsed = parse_codex_tui_session(&source.path)?.context(stale())?;
        let after = source.path.metadata()?;
        ensure!(
            same_file(source, &source.path)
                && before.len() == after.len()
                && before.modified()? == after.modified()?
                && parsed.id == *sid
                && parsed.cwd.as_ref() == Some(&source.cwd)
                && parsed.turn_id == source.turn_id
                && open_processes(&source.path)?.is_empty(),
            stale()
        );
        return Ok(());
    }
    let mut released = entry.clone();
    released.candidate.live_pid = None;
    ensure_not_open(&released)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn fixture(home: &Path) -> (Source, PathBuf) {
        fs::create_dir(home.join("sessions")).unwrap();
        fs::create_dir(home.join("archived_sessions")).unwrap();
        let path = home.join("sessions/rollout-example.jsonl");
        let archived = home.join("archived_sessions/rollout-example.jsonl");
        fs::write(&path, b"fixture").unwrap();
        let metadata = path.metadata().unwrap();
        (
            Source {
                path,
                device: metadata.dev(),
                inode: metadata.ino(),
                cwd: "/fixture".into(),
                turn_id: Some("turn".into()),
                untracked_len: None,
                socket: Some(home.join("test.sock")),
            },
            archived,
        )
    }

    #[test]
    fn codex_recall_only_archives_on_the_server_with_the_live_tui() {
        let program = Path::new("codex");
        let socket = Path::new("/fixture/shared.sock");
        let args = |op| {
            release_command(program, op, socket)
                .unwrap()
                .get_args()
                .map(|arg| arg.to_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            args("archive"),
            ["archive", "--remote", "unix:///fixture/shared.sock"]
        );
        assert_eq!(args("unarchive"), ["--no-daemon", "unarchive"]);
    }

    #[test]
    fn codex_recall_restores_same_rollout_even_on_lost_reply_or_transient_failure() {
        for lost_reply in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let (source, archived) = fixture(root.path());
            let mut ops = Vec::new();
            let result = release_shared(&source, root.path(), "thread", |op| {
                ops.push(op.to_owned());
                match op {
                    "archive" => {
                        fs::rename(&source.path, &archived)?;
                        ensure!(!lost_reply, "lost reply");
                    }
                    "unarchive" if ops.len() == 2 => anyhow::bail!("transient"),
                    "unarchive" => fs::rename(&archived, &source.path)?,
                    _ => unreachable!(),
                }
                Ok(())
            });
            assert_eq!(ops, ["archive", "unarchive", "unarchive"]);
            assert_eq!(result.is_err(), lost_reply);
            assert!(same_file(&source, &source.path));
        }
    }

    #[test]
    fn codex_recall_refuses_conflicts_replacements_and_noop_archive() {
        let root = tempfile::tempdir().unwrap();
        let (source, archived) = fixture(root.path());
        assert!(release_shared(&source, root.path(), "thread", |_| Ok(())).is_err());
        fs::write(&archived, b"another").unwrap();
        assert!(release_shared(&source, root.path(), "thread", |_| panic!("conflict")).is_err());
        fs::rename(&archived, root.path().join("unrelated")).unwrap();
        assert!(release_shared(&source, root.path(), "thread", |op| {
            assert_eq!(op, "archive");
            fs::rename(&source.path, root.path().join("original"))?;
            fs::write(&archived, b"another")?;
            Ok(())
        })
        .is_err());
    }

    #[test]
    fn codex_recall_requires_interactive_top_level_and_tracks_the_current_turn() {
        let root = tempfile::tempdir().unwrap();
        let (source, _) = fixture(root.path());
        for (origin, kind, role, allowed) in [
            ("codex-tui", "vscode", "user", true),
            ("codex", "cli", "user", true),
            ("codex-tui", "vscode", "subagent", false),
            ("codex-tui", "vscode", "automation", false),
            ("Codex Desktop", "vscode", "user", false),
            ("codex", "exec", "user", false),
        ] {
            let meta = serde_json::json!({"type":"session_meta","payload":{"source":kind,"originator":origin,"thread_source":role,"id":"demo","cwd":root.path()}});
            let event = |turn| serde_json::json!({"type":"event_msg","payload":{"type":"task_started","turn_id":turn}});
            fs::write(
                &source.path,
                format!("{meta}\n{}\n{}\n", event("old"), event("new")),
            )
            .unwrap();
            let parsed = parse_codex_tui_session(&source.path).unwrap();
            assert_eq!(
                parsed.and_then(|s| s.turn_id).as_deref(),
                allowed.then_some("new")
            );
        }
    }
}
