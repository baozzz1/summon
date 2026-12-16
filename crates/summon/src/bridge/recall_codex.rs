//! Codex TUI 的显式接管。共享服务按线程释放，只有独占 rollout 的独立终端才可请求退出。
use super::process_probe::{observe_exact_fingerprint, probe_exact_process, ExactProcessStatus};
use super::recall::RecallSourceObservation;
use super::recall_headless::{open_processes, HeadlessRecallCandidate};
use super::store::BridgeStore;
use crate::observe::external_sessions::{
    discover_terminal_processes, is_rollout, lsof_names, parse_codex_tui_session, CodexPhase,
    TerminalProvider,
};
use anyhow::{ensure, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Seek as _};
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use summon_core::bridge::ProcessFingerprint;
use summon_core::recall::{RecallOwnership, RecallProvider};
use summon_core::registry::{Agent, CaptureMode};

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
    // 旧卡缺少程序身份，点击时要求刷新。
    #[serde(default)]
    program: PathBuf,
}

pub(crate) struct Runtime {
    pub(super) home: PathBuf,
    program: Option<PathBuf>,
    env: Vec<(String, String)>,
}

impl Runtime {
    pub(super) fn for_agent(agent: &Agent) -> Result<Self> {
        // 与 RPC 的 env_clear + ChildEnvBuilder 一致，不能继承 daemon 自己的 CODEX_HOME。
        let env = crate::runtime::daemon::ChildEnvBuilder::new()
            .with_essential_system_env()
            .with_agent_extra_env(agent)
            .build();
        let get = |key: &str| env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        let home = get("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| get("HOME").map(|dir| Path::new(dir).join(".codex")))
            .context(stale())?;
        // 相对路径会随 RPC 的工作目录变化，不能按 daemon 的 cwd 猜测。
        ensure!(home.is_absolute(), stale());
        let home = home.canonicalize()?;
        // 遇到相对 PATH 项后，后续命中可能被源 cwd 下的同名文件抢先匹配。
        let search = std::env::join_paths(
            std::env::split_paths(get("PATH").unwrap_or_default())
                .take_while(|dir| dir.is_absolute()),
        )?;
        let program = summon_core::tools::find_executable(Path::new(&agent.cli_cmd()), &search)
            .filter(|p| p.is_absolute() && agent.capture_mode() == CaptureMode::Rpc);
        Ok(Self { home, program, env })
    }
}

fn shared_server(home: &Path) -> Result<Option<(u32, PathBuf)>> {
    use nix::sys::socket::{
        connect, getsockopt, socket, sockopt, AddressFamily, SockFlag, SockType, UnixAddr,
    };
    let path = home.join("app-server-control/app-server-control.sock");
    // 只有明确没有共享端点时才允许按独立终端判断。队列满、拒连和身份不明都拒绝接管。
    match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        other => {
            other?;
        }
    }
    let path = path.canonicalize()?;
    #[cfg(target_os = "linux")]
    let flags = SockFlag::SOCK_CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = SockFlag::empty();
    let fd = socket(AddressFamily::Unix, SockType::Stream, flags, None)?;
    #[cfg(not(target_os = "linux"))]
    nix::fcntl::fcntl(
        &fd,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::FD_CLOEXEC),
    )?;
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true)?;
    connect(stream.as_raw_fd(), &UnixAddr::new(&path)?)?;
    #[cfg(target_os = "macos")]
    let (pid, uid) = (
        getsockopt(&stream, sockopt::LocalPeerPid)?,
        nix::unistd::getpeereid(&stream)?.0.as_raw(),
    );
    #[cfg(target_os = "linux")]
    let (pid, uid) = {
        let cred = getsockopt(&stream, sockopt::PeerCredentials)?;
        (cred.pid(), cred.uid())
    };
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let (pid, uid) = (0, 0);
    ensure!(pid > 1 && uid == nix::unistd::getuid().as_raw(), stale());
    Ok(Some((pid as u32, path)))
}

pub(super) fn mark_shared_sessions(home: &Path, entries: &mut [HeadlessRecallCandidate]) {
    let Ok(Some((pid, _))) = shared_server(home) else {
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

fn standalone(process: &ProcessFingerprint, path: &Path, program: &Path) -> bool {
    let executable = program.canonicalize().ok();
    if executable.as_deref() != Some(Path::new(&process.executable)) {
        return false;
    }
    discover_terminal_processes().into_iter().any(|p| {
        p.pid == process.pid
            && p.provider == TerminalProvider::Codex
            && p.open_files.iter().filter(|f| is_rollout(f)).eq([path])
    })
}

fn snapshot(
    entry: &HeadlessRecallCandidate,
    runtime: &Runtime,
) -> Result<(ProcessFingerprint, Source)> {
    let home = &runtime.home;
    let program = runtime.program.as_ref().context(stale())?;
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
        .map_err(|_| anyhow::anyhow!(stale()))?
        .filter(|(owner, _)| *owner == pid)
        .map(|(_, s)| s);
    ensure!(
        socket.is_some() || standalone(&process, path, program),
        stale()
    );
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
            program: program.clone(),
        },
    ))
}

pub(super) fn observe(
    entry: &HeadlessRecallCandidate,
    store: &BridgeStore,
    now_ms: u64,
    runtime: &Runtime,
) -> Result<String> {
    let (process, source) = snapshot(entry, runtime)?;
    let mut observation = RecallSourceObservation::new(&entry.candidate.sid, process, now_ms);
    observation.codex = Some(source);
    store.persist_recall_source_observation(&observation)?;
    Ok(observation.id)
}

/// 卡片发现时的 FD 上限只能用于筛选。向整个进程发信号前，单独检查其全部 FD。
fn ensure_exclusive(pid: u32, path: &Path) -> Result<()> {
    ensure!(unique_process_rollout(pid)?.path == path, stale());
    Ok(())
}

#[derive(Debug, PartialEq)]
struct OpenRollout {
    path: PathBuf,
    writable: bool,
}

/// 续聊只认写入者。召回检查全部描述符时，额外打开的只读转录也会破坏独占性。
pub(crate) fn writable_process_rollout(pid: u32) -> Result<PathBuf> {
    let rollout = unique_process_rollout(pid)?;
    ensure!(rollout.writable, stale());
    Ok(rollout.path)
}

fn unique_process_rollout(pid: u32) -> Result<OpenRollout> {
    let mut output = tempfile::tempfile()?;
    let errors = tempfile::tempfile()?;
    let mut command = Command::new("lsof");
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        // -w 关掉其他挂载点的 can't stat 警告，否则这些机器上 stderr 永远非空。
        // 本进程的描述符信息不全时，由 only_rollout 按缺字段拒绝。
        .args(["-w", "-nP", "-a", "-p", &pid.to_string(), "-F0pfatn"])
        .stdout(output.try_clone()?)
        .stderr(errors.try_clone()?);
    run_checked(&mut command, Duration::from_secs(3))?;
    ensure!(
        errors.metadata()?.len() == 0 && output.metadata()?.len() <= 8 * 1024 * 1024,
        stale()
    );
    output.rewind()?;
    let mut bytes = Vec::new();
    output.read_to_end(&mut bytes)?;
    only_rollout(&bytes, pid).context(stale())
}

fn only_rollout(output: &[u8], pid: u32) -> Option<OpenRollout> {
    use std::os::unix::ffi::OsStrExt as _;
    let files = output.strip_prefix(format!("p{pid}\0\n").as_bytes())?;
    // -F0 的字段以 NUL 结尾。截断、类型未知、常规文件无路径时都无法证明独占。
    let mut found = None;
    let records = files.strip_suffix(b"\n")?;
    for record in records.split(|b| *b == b'\n') {
        let record = record.strip_suffix(b"\0")?;
        let mut fields = record.split(|b| *b == 0).peekable();
        let fd = fields.next()?.strip_prefix(b"f")?;
        if fd.is_empty() {
            return None;
        }
        let access = fields.next_if(|field| field.starts_with(b"a"));
        let kind = fields.next()?.strip_prefix(b"t")?;
        if kind.is_empty() || kind.eq_ignore_ascii_case(b"unknown") || kind == b"UNKN" {
            return None;
        }
        let Some(name) = fields.next().and_then(|f| f.strip_prefix(b"n")) else {
            if kind == b"REG" {
                return None;
            }
            continue;
        };
        let file = Path::new(std::ffi::OsStr::from_bytes(name));
        if fields.next().is_some() || (kind == b"REG" && !file.is_absolute()) {
            return None;
        }
        if is_rollout(file) {
            if found.is_some() || kind != b"REG" {
                return None;
            }
            found = Some(OpenRollout {
                path: file.to_owned(),
                writable: fd.iter().all(u8::is_ascii_digit)
                    && matches!(access, Some(b"aw" | b"au")),
            });
        }
    }
    found
}

/// 共享服务和独立终端都必须对照旧卡的进程身份，不能让新持有者用自己的快照自证。
fn release_verified(
    observation: &RecallSourceObservation,
    current: &ProcessFingerprint,
    source: &Source,
    archive: impl FnOnce(&Path) -> Result<()>,
    signal: impl FnOnce(&ProcessFingerprint) -> Result<()>,
) -> Result<()> {
    ensure!(
        current == &observation.process && Some(source) == observation.codex.as_ref(),
        stale()
    );
    match &source.socket {
        Some(socket) => archive(socket),
        None => signal(current),
    }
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

fn run_cli(command: &mut Command, runtime: &Runtime, cwd: &str) -> Result<()> {
    command
        .env_clear()
        .envs(runtime.env.iter().map(|(k, v)| (k, v)))
        .env("CODEX_HOME", &runtime.home)
        .current_dir(cwd)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    run_checked(command, Duration::from_secs(8))
}

fn run_checked(command: &mut Command, timeout: Duration) -> Result<()> {
    let mut child = command.stdin(Stdio::null()).spawn()?;
    let deadline = Instant::now() + timeout;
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
    // 结束本地 CLI 无法撤销服务端已接受的请求。给迟到的移动留出恢复窗口。
    let deadline = Instant::now() + Duration::from_secs(2);
    while result.is_err()
        && same_file(source, &source.path)
        && !archived.try_exists()?
        && Instant::now() < deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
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
    if !moved && result.is_err() {
        anyhow::bail!(summon_i18n::format!("rc74011cad7"));
    }
    result?;
    ensure!(moved, summon_i18n::format!("rac2418eb28"));
    Ok(())
}

pub(crate) fn take_over(
    entry: &HeadlessRecallCandidate,
    store: &BridgeStore,
    id: &str,
    runtime: &Runtime,
) -> Result<()> {
    let observation = store.load_recall_source_observation(id)?;
    let source = observation.codex.as_ref().context(stale())?;
    let sid = &observation.sid;
    let program = runtime.program.as_ref().context(stale())?;
    let archived = runtime
        .home
        .join("archived_sessions")
        .join(source.path.file_name().context(stale())?);
    // 共享服务归档后 daemon 退出，或归档在复查窗口之后才完成时，发现结果指向归档目录。
    let left_archived =
        source.socket.is_some() && !entry.candidate.is_active() && entry.source_path == archived;
    ensure!(
        entry.candidate.sid == *sid
            && entry.candidate.cwd == source.cwd
            && source.program == *program
            && (source.path == entry.source_path || left_archived),
        stale()
    );
    // 上次点击已释放源、之后某一步失败时，发现结果里不再有持有者。原卡重试只复验释放后的
    // 状态，不再发信号或归档；留在归档目录的同一个文件先独立恢复到原位。
    if !entry.candidate.is_active() {
        if let Some(socket) = source.socket.as_ref().filter(|_| left_archived) {
            ensure!(!source.path.try_exists()?, stale());
            confirm_shared_release(&archived, sid, source)?;
            run_cli(
                release_command(program, "unarchive", socket)?.arg(sid),
                runtime,
                &source.cwd,
            )?;
        }
        return confirm_released(&observation, source);
    }
    if let Some(socket) = &source.socket {
        // 旧版 CLI 可能不支持独立恢复。先确认参数可用，再操作源会话。
        run_cli(
            release_command(program, "unarchive", socket)?.arg("--help"),
            runtime,
            &source.cwd,
        )?;
    }
    let (current, fresh) = snapshot(entry, runtime)?;
    ensure!(
        open_processes(&fresh.path)? == std::collections::HashSet::from([current.pid])
            && probe_exact_process(&current)? == ExactProcessStatus::AliveExact,
        stale()
    );
    release_verified(
        &observation,
        &current,
        &fresh,
        |socket| {
            release_shared(source, &runtime.home, sid, |op| {
                run_cli(
                    release_command(program, op, socket)?.arg(sid),
                    runtime,
                    &source.cwd,
                )
            })
        },
        |process| {
            super::handoff::signal_exact_interactive_source(process, || {
                ensure_exclusive(process.pid, &source.path)
            })
        },
    )?;
    confirm_released(&observation, source)
}

/// 同一文件可追加多轮。撤销归档前和提交绑定前都要对照发卡时的轮次。
fn confirm_shared_release(path: &Path, sid: &str, source: &Source) -> Result<()> {
    ensure!(same_file(source, path), stale());
    let before = path.metadata()?;
    let parsed = parse_codex_tui_session(path)?.context(stale())?;
    ensure!(
        parsed.id == sid
            && parsed.cwd.as_ref() == Some(&source.cwd)
            && matches!(parsed.phase, CodexPhase::Completed(_) | CodexPhase::Aborted)
            && same_turn(source, path, parsed.turn_id.as_deref())?
            && open_processes(path)?.is_empty(),
        stale()
    );
    let after = path.metadata()?;
    ensure!(
        same_file(source, path)
            && before.len() == after.len()
            && before.modified()? == after.modified()?,
        stale()
    );
    Ok(())
}

/// 源释放后的复验，首次接管和原卡重试共用。
fn confirm_released(observation: &RecallSourceObservation, source: &Source) -> Result<()> {
    if source.socket.is_some() {
        return confirm_shared_release(&source.path, &observation.sid, source);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while probe_exact_process(&observation.process)? != ExactProcessStatus::Gone {
        ensure!(Instant::now() < deadline, stale());
        std::thread::sleep(Duration::from_millis(50));
    }
    ensure!(same_file(source, &source.path), stale());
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
            && parsed.id == observation.sid
            && parsed.cwd.as_ref() == Some(&source.cwd)
            && same_turn(source, &source.path, parsed.turn_id.as_deref())?
            && open_processes(&source.path)?.is_empty(),
        stale()
    );
    Ok(())
}

/// 卡片记下的轮次退出后仍是最后一轮。记录时尾部已没有轮次事件的，只能确认之后追加的内容
/// 没有开始新一轮；退出时补写的 turn_aborted 会带上原轮次的 ID，不能按相等比较。
fn same_turn(source: &Source, path: &Path, last_turn: Option<&str>) -> Result<bool> {
    const APPENDED_LIMIT: u64 = 2 * 1024 * 1024;
    let (None, Some(len)) = (&source.turn_id, source.untracked_len) else {
        return Ok(last_turn == source.turn_id.as_deref());
    };
    let mut file = std::fs::File::open(path)?;
    if file.metadata()?.len() < len {
        return Ok(false);
    }
    file.seek(std::io::SeekFrom::Start(len))?;
    let mut appended = Vec::new();
    file.take(APPENDED_LIMIT + 1).read_to_end(&mut appended)?;
    Ok(appended.len() as u64 <= APPENDED_LIMIT
        && !appended.split(|b| *b == b'\n').any(|line| {
            serde_json::from_slice::<serde_json::Value>(line).is_ok_and(|event| {
                event["type"] == "event_msg"
                    && matches!(
                        event["payload"]["type"].as_str(),
                        Some("task_started" | "turn_started")
                    )
            })
        }))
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
                program: home.join("codex"),
            },
            archived,
        )
    }

    #[test]
    fn codex_recall_uses_the_agents_expanded_home_and_program() {
        let (mut agent, root) = crate::test_support::agent_dir("codex", "");
        let dir = root.path().canonicalize().unwrap();
        let home = dir.join(".codex");
        fs::create_dir(&home).unwrap();
        fs::write(
            agent.dir.join(".env"),
            format!("FIXTURE_ROOT={}\n", dir.display()),
        )
        .unwrap();
        let config = agent.runtime.as_mut().unwrap();
        config.cli_cmd = Some("/bin/sh".into());
        config.env = Some(std::collections::HashMap::from([(
            "HOME".into(),
            "${FIXTURE_ROOT}".into(),
        )]));
        let runtime = Runtime::for_agent(&agent).unwrap();
        assert_eq!(runtime.home, home);
        assert_eq!(runtime.program.as_deref(), Some(Path::new("/bin/sh")));
        let env = agent.runtime.as_mut().unwrap().env.as_mut().unwrap();
        env.insert("CODEX_HOME".into(), "${FIXTURE_ROOT}/other".into());
        let other = dir.join("other");
        fs::create_dir(&other).unwrap();
        let runtime = Runtime::for_agent(&agent).unwrap();
        assert_eq!(runtime.home, other);
        let mut probe = Command::new(runtime.program.as_ref().unwrap());
        probe.args(["-c", r#"test "$CODEX_HOME" = "$HOME/other""#]);
        run_cli(&mut probe, &runtime, dir.to_str().unwrap()).unwrap();
        agent
            .runtime
            .as_mut()
            .unwrap()
            .env
            .as_mut()
            .unwrap()
            .insert("CODEX_HOME".into(), "relative".into());
        assert!(Runtime::for_agent(&agent).is_err());
    }

    /// 发现结果里已没有持有者的外部 Codex 会话。
    fn released_entry(sid: &str, cwd: &Path, path: &Path) -> HeadlessRecallCandidate {
        HeadlessRecallCandidate {
            candidate: summon_core::recall::SessionCandidate {
                provider: RecallProvider::Codex,
                ownership: RecallOwnership::External,
                sid: sid.into(),
                cwd: cwd.to_str().unwrap().into(),
                name: String::new(),
                prompt_preview: String::new(),
                last_active_ms: 1,
                live_pid: None,
                live_status: None,
                source_observation_id: None,
                background_tasks: Vec::new(),
            },
            source_path: path.to_path_buf(),
        }
    }

    #[test]
    fn codex_recall_retry_restores_a_thread_left_archived() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let cwd = home.join("work");
        fs::create_dir(&cwd).unwrap();
        let (mut source, archived) = fixture(&home);
        let sid = "00000000-0000-4000-8000-000000000002";
        let meta = serde_json::json!({"type":"session_meta","payload":{"source":"cli","originator":"codex","id":sid,"cwd":cwd}});
        let done = serde_json::json!({"timestamp":"2026-01-01T00:00:00Z","type":"event_msg","payload":{"type":"task_complete","turn_id":"turn"}});
        fs::write(&source.path, format!("{meta}\n{done}\n")).unwrap();
        source.cwd = cwd.to_str().unwrap().into();
        source.program = home.join("codex");
        // 只接受独立恢复这个线程，其它调用都算失败。脚本按内容共享，目录从 $0 推。
        crate::test_support::write_test_executable(
            &source.program,
            &format!(
                "#!/bin/sh\n[ \"$*\" = '--no-daemon unarchive {sid}' ] || exit 2\n\
                 exec /bin/mv \"${{0%/*}}/archived_sessions/rollout-example.jsonl\" \
                 \"${{0%/*}}/sessions/rollout-example.jsonl\"\n"
            ),
        );
        // 归档之后、恢复之前 daemon 退出：文件留在归档目录。
        fs::rename(&source.path, &archived).unwrap();
        let process = ProcessFingerprint {
            pid: 123,
            start_time: "fixture".into(),
            executable: "/fixture/codex".into(),
        };
        let mut observation = RecallSourceObservation::new(sid, process, 1);
        observation.codex = Some(source.clone());
        let store = BridgeStore::new(home.join("bridge"));
        store
            .persist_recall_source_observation(&observation)
            .unwrap();
        let runtime = Runtime {
            home: home.clone(),
            program: Some(source.program.clone()),
            env: Vec::new(),
        };
        let retry = |path: &Path| {
            take_over(
                &released_entry(sid, &cwd, path),
                &store,
                &observation.id,
                &runtime,
            )
        };
        let mut changed = meta.clone();
        changed["payload"]["cwd"] = home.to_str().unwrap().into();
        fs::write(&archived, format!("{changed}\n{done}\n")).unwrap();
        assert!(retry(&archived).is_err());
        assert!(same_file(&source, &archived) && !source.path.exists());
        let mut later = done.clone();
        later["payload"]["turn_id"] = "later".into();
        fs::write(&archived, format!("{meta}\n{later}\n")).unwrap();
        assert!(retry(&archived).is_err());
        assert!(same_file(&source, &archived) && !source.path.exists());
        fs::rename(&archived, &source.path).unwrap();
        assert!(retry(&source.path).is_err());
        fs::rename(&source.path, &archived).unwrap();
        fs::write(&archived, format!("{meta}\n{done}\n")).unwrap();
        let writer = fs::File::open(&archived).unwrap();
        assert!(retry(&archived).is_err());
        assert!(same_file(&source, &archived) && !source.path.exists());
        drop(writer);
        retry(&archived).unwrap();
        assert!(same_file(&source, &source.path) && !archived.exists());
    }

    #[test]
    fn codex_recall_retry_binds_a_released_terminal_and_rejects_a_new_turn() {
        use std::io::Write as _;
        let root = tempfile::tempdir().unwrap();
        let home = root.path().canonicalize().unwrap();
        let cwd = home.join("work");
        fs::create_dir(home.join("sessions")).unwrap();
        fs::create_dir(&cwd).unwrap();
        let sid = "00000000-0000-4000-8000-000000000001";
        let path = home.join(format!("sessions/rollout-fixture-{sid}.jsonl"));
        let meta = serde_json::json!({"type":"session_meta","payload":{"source":"cli","originator":"codex","id":sid,"cwd":cwd}});
        let event = |kind: &str, turn: &str| {
            let event =
                serde_json::json!({"type":"event_msg","payload":{"type":kind,"turn_id":turn}});
            format!("{event}\n")
        };
        // 卡片记下的进程已经退出：上次点击发过信号，或者用户自己关了终端。
        let mut child = Command::new("sleep").arg("60").spawn().unwrap();
        let process = observe_exact_fingerprint(child.id()).unwrap().unwrap();
        child.kill().unwrap();
        child.wait().unwrap();
        let store = BridgeStore::new(home.join("bridge"));
        let runtime = Runtime {
            home: home.clone(),
            program: Some(home.join("codex")),
            env: Vec::new(),
        };
        let entry = released_entry(sid, &cwd, &path);
        // 记录时尾部没有轮次事件（turn_id 为 None）时，退出补写的终态带着原轮次 ID。
        for (recorded, appended, accepted) in [
            (Some("old"), event("turn_aborted", "old"), true),
            (None, event("turn_aborted", "old"), true),
            (Some("old"), event("task_started", "new"), false),
            (
                None,
                event("task_started", "new") + &event("turn_aborted", "new"),
                false,
            ),
        ] {
            fs::write(&path, format!("{meta}\n{}", event("task_started", "old"))).unwrap();
            let metadata = path.metadata().unwrap();
            let mut observation = RecallSourceObservation::new(sid, process.clone(), 1);
            observation.codex = Some(Source {
                path: path.clone(),
                device: metadata.dev(),
                inode: metadata.ino(),
                cwd: entry.candidate.cwd.clone(),
                turn_id: recorded.map(Into::into),
                untracked_len: recorded.is_none().then_some(metadata.len()),
                socket: None,
                program: home.join("codex"),
            });
            store
                .persist_recall_source_observation(&observation)
                .unwrap();
            fs::OpenOptions::new()
                .append(true)
                .open(&path)
                .unwrap()
                .write_all(appended.as_bytes())
                .unwrap();
            let result = take_over(&entry, &store, &observation.id, &runtime);
            assert_eq!(
                result.is_ok(),
                accepted,
                "{recorded:?} {appended} {result:?}"
            );
        }
    }

    #[test]
    fn codex_recall_never_signals_or_archives_a_changed_process() {
        let root = tempfile::tempdir().unwrap();
        let (mut source, _) = fixture(root.path());
        let process = ProcessFingerprint {
            pid: 123,
            start_time: "before".into(),
            executable: "/fixture/codex".into(),
        };
        let mut observation = RecallSourceObservation::new("thread", process.clone(), 1);
        for shared in [true, false] {
            source.socket = shared.then(|| root.path().join("test.sock"));
            observation.codex = Some(source.clone());
            let mut archived = 0;
            let mut signaled = 0;
            let mut attempt = |current: &ProcessFingerprint| {
                release_verified(
                    &observation,
                    current,
                    &source,
                    |_| {
                        archived += 1;
                        Ok(())
                    },
                    |_| {
                        signaled += 1;
                        Ok(())
                    },
                )
            };
            let mut changed = process.clone();
            changed.start_time = "after".into();
            assert!(attempt(&changed).is_err());
            attempt(&process).unwrap();
            assert_eq!((archived, signaled), if shared { (1, 0) } else { (0, 1) });
        }
    }

    #[test]
    fn codex_recall_distinguishes_absent_and_unreachable_control_sockets() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let control = dir.path().join("app-server-control");
        fs::create_dir(&control).unwrap();
        assert!(shared_server(dir.path()).unwrap().is_none());
        let listener =
            std::os::unix::net::UnixListener::bind(control.join("app-server-control.sock"))
                .unwrap();
        assert_eq!(
            shared_server(dir.path()).unwrap().unwrap().0,
            std::process::id()
        );
        drop(listener);
        assert!(shared_server(dir.path()).is_err());
    }

    #[test]
    fn codex_recall_incomplete_descriptors_cannot_prove_exclusivity() {
        let path = Path::new("/tmp/rollout-first.jsonl");
        let first = "p42\0\nf4\0tREG\0n/tmp/rollout-first.jsonl\0\n";
        assert_eq!(
            only_rollout(first.as_bytes(), 42),
            Some(OpenRollout {
                path: path.to_owned(),
                writable: false
            })
        );
        assert_eq!(only_rollout(first.as_bytes(), 43), None);
        for extra in [
            "f1100\0tREG\0n/tmp/rollout-second.jsonl\0\n",
            "f1100\0tunknown\0nreadlink: Permission denied\0\n",
            "f1100\0tREG\0\n",
            "f1100\0\n",
            "f1100\0tREG\0n/tmp/partial",
        ] {
            assert_eq!(only_rollout(format!("{first}{extra}").as_bytes(), 42), None);
        }
    }

    #[test]
    fn codex_recall_preserves_readers_but_only_writers_can_resume() {
        let path = Path::new("/tmp/rollout-first.jsonl");
        for (mode, writable) in [
            ("aw", true),
            ("au", true),
            ("ar", false),
            ("a ", false),
            ("a?", false),
            ("a", false),
        ] {
            let text = format!("p42\0\nf4\0{mode}\0tREG\0n/tmp/rollout-first.jsonl\0\n");
            assert_eq!(
                only_rollout(text.as_bytes(), 42),
                Some(OpenRollout {
                    path: path.to_owned(),
                    writable
                })
            );
        }
        let mut data = b"p42\0\nf4\0aw\0tREG\0n/tmp/rollout-first.jsonl\0\n".to_vec();
        data.extend_from_slice(b"f1100\0ar\0tREG\0n/tmp/rollout-second.jsonl\0\n");
        assert_eq!(only_rollout(&data, 42), None);
    }

    #[test]
    fn codex_recall_exclusivity_includes_high_descriptors() {
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir().unwrap();
        let primary = dir.path().canonicalize().unwrap().join("rollout-one.jsonl");
        let secondary = primary.with_file_name("rollout-two.jsonl");
        let mut child = Command::new("python3")
            .args([
                "-c",
                r#"
import os, resource, sys
soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
high = 1100 if hard == resource.RLIM_INFINITY or hard > 1100 else hard - 1
if soft != resource.RLIM_INFINITY and soft <= high:
    resource.setrlimit(resource.RLIMIT_NOFILE, (high + 1, hard))
primary = open(sys.argv[1], 'w')
print('ready', flush=True)
input()
with open(sys.argv[2], 'w') as other:
    os.dup2(other.fileno(), high)
print('both', flush=True)
sys.stdin.read()
"#,
            ])
            .arg(&primary)
            .arg(secondary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(child.stdout.take().unwrap()).lines();
        assert_eq!(reader.next().unwrap().unwrap(), "ready");
        let first = ensure_exclusive(child.id(), &primary);
        writeln!(child.stdin.as_mut().unwrap()).unwrap();
        assert_eq!(reader.next().unwrap().unwrap(), "both");
        let both = ensure_exclusive(child.id(), &primary);
        assert!(child.wait().unwrap().success());
        first.unwrap();
        assert!(both.is_err());
    }

    #[test]
    fn codex_recall_restores_a_late_archive_without_binding() {
        let root = tempfile::tempdir().unwrap();
        let (source, archived) = fixture(root.path());
        let mut ops = Vec::new();
        std::thread::scope(|scope| {
            let result = release_shared(&source, root.path(), "thread", |op| {
                ops.push(op.to_owned());
                if op == "archive" {
                    scope.spawn(|| {
                        std::thread::sleep(Duration::from_millis(100));
                        fs::rename(&source.path, &archived).unwrap();
                    });
                    anyhow::bail!("timeout");
                }
                fs::rename(&archived, &source.path)?;
                Ok(())
            });
            assert!(result.is_err());
        });
        assert_eq!(ops, ["archive", "unarchive"]);
        assert!(same_file(&source, &source.path));
    }

    #[test]
    fn codex_recall_unknown_archive_reports_the_recovery_command() {
        let root = tempfile::tempdir().unwrap();
        let (source, _) = fixture(root.path());
        let error = release_shared(&source, root.path(), "fixture-id", |op| {
            assert_eq!(op, "archive");
            anyhow::bail!("timeout")
        })
        .unwrap_err();
        assert!(error.to_string().contains("codex unarchive fixture-id"));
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
