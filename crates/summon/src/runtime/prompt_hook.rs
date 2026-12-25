//! `before_prompt` hook 的协议与进程侧:把一条消息以 JSON 交给用户的命令,读回它的裁决。
//!
//! 输入走 stdin、裁决走 stdout,两头都落临时文件而不是管道:命令不读输入时写端不会堵住,命令留下的
//! 后台进程握着写端时读 EOF 也不会无限期地等。stderr 写到本机文件供作者排查,内容不进日志和会话。
//!
//! 命令自成进程组。超时、打断与停机都结束整组,先 SIGTERM、宽限后 SIGKILL。

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{Read, Seek, Write};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use summon_core::config::hooks::BeforePromptHook;

/// 裁决的体积上限。正文要进模型的输入框,更大的内容该写成文件再给路径。
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;
/// stderr 是给人排障的,放宽许多,只防停不下来的命令写满磁盘。
const MAX_STDERR_BYTES: u64 = 64 * 1024 * 1024;
const POLL: Duration = Duration::from_millis(50);
const TERM_GRACE: Duration = Duration::from_secs(2);

/// 本进程里正在跑的 hook 数,与停机标志。停机方置标志后等它归零,不留孤儿进程。
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static STOPPING: AtomicBool = AtomicBool::new(false);

/// 交给命令的那条消息。字段只增不改。
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HookInput {
    pub(crate) hook_event_name: &'static str,
    pub(crate) agent: String,
    pub(crate) chat_id: String,
    pub(crate) chat_type: String,
    /// 同一条消息在重启重放后不变,命令据此去重。
    pub(crate) message_id: String,
    pub(crate) sender: HookSender,
    pub(crate) origin: summon_core::turn_ledger::TurnOrigin,
    pub(crate) prompt: String,
    pub(crate) quote: Option<HookQuote>,
    /// 附件已下载到本机的绝对路径。
    pub(crate) attachments: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct HookSender {
    pub(crate) name: String,
    pub(crate) open_id: String,
    pub(crate) is_bot: bool,
}

/// 被引用的消息。`text` 为 null 表示正文没取到,不代表没有引用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub(crate) struct HookQuote {
    pub(crate) message_id: String,
    pub(crate) text: Option<String>,
    pub(crate) attachments: Vec<String>,
}

impl HookQuote {
    /// 正文还没取到的引用。
    pub(crate) fn unread(message_id: &str) -> Self {
        Self {
            message_id: message_id.to_string(),
            text: None,
            attachments: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(tag = "decision", rename_all = "lowercase")]
pub(crate) enum Decision {
    /// 原样往下走。
    Allow,
    /// 用 `prompt` 换掉正文、引用和附件。
    Replace { prompt: String },
    /// 不经过模型,直接把 `text` 发回会话。
    Reply { text: String },
}

/// 一次失败属于哪一类。只带类别,不带命令输出:它会进日志和会话。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HookFailure {
    Start,
    Timeout(u64),
    Exit(Option<i32>),
    OversizedOutput,
    InvalidOutput,
}

impl HookFailure {
    /// 给用户看的一句原因。
    pub(crate) fn reason(self) -> String {
        match self {
            Self::Start => summon_i18n::text!("hooks.failure.start").to_string(),
            Self::Timeout(secs) => summon_i18n::format!("hooks.failure.timeout", secs = secs),
            Self::Exit(Some(code)) => summon_i18n::format!("hooks.failure.exit", code = code),
            Self::Exit(None) => summon_i18n::text!("hooks.failure.signal").to_string(),
            Self::OversizedOutput => summon_i18n::text!("hooks.failure.oversized").to_string(),
            Self::InvalidOutput => summon_i18n::text!("hooks.failure.output").to_string(),
        }
    }
}

/// 一次运行的结局。`S` 是调用方要求停下的理由。
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HookRun<S> {
    Decided(Decision),
    Failed(HookFailure),
    Stopped(S),
}

/// 停机开始:调用方的停止判据据此让在跑的 hook 收手。
pub(crate) fn stopping() -> bool {
    STOPPING.load(Ordering::SeqCst)
}

/// daemon 停机:不再等在跑的 hook,结束它们的进程组。对应的消息还没开跑,留给下一代重投。
pub(crate) fn stop_all(limit: Duration) {
    STOPPING.store(true, Ordering::SeqCst);
    let started = Instant::now();
    while ACTIVE.load(Ordering::SeqCst) > 0 && started.elapsed() < limit {
        std::thread::sleep(POLL);
    }
}

struct Active;

impl Active {
    fn enter() -> Self {
        ACTIVE.fetch_add(1, Ordering::SeqCst);
        Self
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
    }
}

/// 跑一条 hook。`tick` 在等待期间反复调用,入参是已等的时长,返回 `Some` 即停下。
pub(crate) fn run<S>(
    hook: &BeforePromptHook,
    input: &HookInput,
    cwd: &Path,
    stderr_file: &Path,
    mut tick: impl FnMut(Duration) -> Option<S>,
) -> HookRun<S> {
    let _active = Active::enter();
    // 先登记再问一次:停机要么等得到这一条,要么在这里就被拦下,不会漏掉刚要启动的命令。
    if let Some(stop) = tick(Duration::ZERO) {
        return HookRun::Stopped(stop);
    }
    let Ok((mut child, mut output)) = spawn(hook, input, cwd, stderr_file) else {
        return HookRun::Failed(HookFailure::Start);
    };
    let started = Instant::now();
    let timeout = Duration::from_secs(hook.timeout_secs);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                stop_group(&mut child);
                return HookRun::Failed(HookFailure::Exit(None));
            }
        }
        // 停不下来的输出不等它跑到时限,免得把磁盘写满。
        if output
            .metadata()
            .is_ok_and(|file| file.len() > MAX_OUTPUT_BYTES)
            || std::fs::metadata(stderr_file).is_ok_and(|file| file.len() > MAX_STDERR_BYTES)
        {
            stop_group(&mut child);
            return HookRun::Failed(HookFailure::OversizedOutput);
        }
        if started.elapsed() >= timeout {
            stop_group(&mut child);
            return HookRun::Failed(HookFailure::Timeout(hook.timeout_secs));
        }
        if let Some(stop) = tick(started.elapsed()) {
            stop_group(&mut child);
            return HookRun::Stopped(stop);
        }
        std::thread::sleep(POLL);
    };
    match read_decision(status, &mut output) {
        Ok(decision) => HookRun::Decided(decision),
        Err(failure) => HookRun::Failed(failure),
    }
}

fn spawn(
    hook: &BeforePromptHook,
    input: &HookInput,
    cwd: &Path,
    stderr_file: &Path,
) -> anyhow::Result<(Child, File)> {
    let mut stdin = tempfile::tempfile()?;
    stdin.write_all(&serde_json::to_vec(input)?)?;
    stdin.rewind()?;
    let output = tempfile::tempfile()?;
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", &hook.command])
        .current_dir(cwd)
        // 只给系统基线:不带 daemon 的环境变量,也不带任何 agent 的飞书凭据与本轮凭证。
        .env_clear()
        .envs(crate::runtime::services::service_base_system_env())
        .stdin(stdin)
        .stdout(output.try_clone()?)
        .stderr(open_stderr(stderr_file)?)
        .process_group(0);
    Ok((command.spawn()?, output))
}

/// 只留最近一次运行的 stderr。它可能带用户自己的数据,仅本人可读。
fn open_stderr(path: &Path) -> std::io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(path)
}

fn stop_group(child: &mut Child) {
    let group = Pid::from_raw(child.id() as i32);
    let _ = killpg(group, Signal::SIGTERM);
    let deadline = Instant::now() + TERM_GRACE;
    while Instant::now() < deadline && matches!(child.try_wait(), Ok(None)) {
        std::thread::sleep(POLL);
    }
    // 组长先退、孙进程还在时也要收干净;整组已空时这一下只会报错。
    let _ = killpg(group, Signal::SIGKILL);
    let _ = child.wait();
}

fn read_decision(status: ExitStatus, output: &mut File) -> Result<Decision, HookFailure> {
    if !status.success() {
        return Err(HookFailure::Exit(status.code()));
    }
    let mut bytes = Vec::new();
    output
        .rewind()
        .and_then(|()| {
            output
                .take(MAX_OUTPUT_BYTES + 1)
                .read_to_end(&mut bytes)
                .map(drop)
        })
        .map_err(|_| HookFailure::InvalidOutput)?;
    if bytes.len() as u64 > MAX_OUTPUT_BYTES {
        return Err(HookFailure::OversizedOutput);
    }
    parse_decision(&bytes).ok_or(HookFailure::InvalidOutput)
}

fn parse_decision(bytes: &[u8]) -> Option<Decision> {
    let decision: Decision = serde_json::from_slice(bytes).ok()?;
    match &decision {
        Decision::Replace { prompt: text } | Decision::Reply { text } if text.trim().is_empty() => {
            None
        }
        _ => Some(decision),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn hook(command: &str) -> BeforePromptHook {
        BeforePromptHook {
            command: command.to_string(),
            matcher: None,
            timeout_secs: 20,
            on_failure: Default::default(),
            status_message: None,
        }
    }

    pub(crate) fn input(prompt: &str) -> HookInput {
        HookInput {
            hook_event_name: "before_prompt",
            agent: "arcadia".into(),
            chat_id: "oc_x".into(),
            chat_type: "group".into(),
            message_id: "om_x".into(),
            sender: HookSender {
                name: "张三".into(),
                open_id: "ou_x".into(),
                is_bot: false,
            },
            origin: summon_core::turn_ledger::TurnOrigin::Human,
            prompt: prompt.into(),
            quote: None,
            attachments: Vec::new(),
        }
    }

    fn run_in(dir: &Path, hook: &BeforePromptHook, prompt: &str) -> HookRun<()> {
        run(hook, &input(prompt), dir, &dir.join("logs/stderr"), |_| {
            None
        })
    }

    /// 停不下来的输出当场结束,不等到时限;调用方已经要停时根本不启动。
    #[test]
    fn runaway_output_and_an_early_stop_do_not_wait() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        for command in ["yes", "yes >&2"] {
            assert_eq!(
                run_in(dir.path(), &hook(command), "你好"),
                HookRun::Failed(HookFailure::OversizedOutput),
                "{command}"
            );
        }
        assert!(started.elapsed() < Duration::from_secs(15));

        let stopped = run(
            &hook("touch ran"),
            &input("你好"),
            dir.path(),
            &dir.path().join("logs/stderr"),
            |_| Some("停机"),
        );
        assert_eq!(stopped, HookRun::Stopped("停机"));
        assert!(!dir.path().join("ran").exists());
    }

    #[test]
    fn decisions_follow_the_documented_shape() {
        let parse = |text: &str| parse_decision(text.as_bytes());
        assert_eq!(parse(r#"{"decision":"allow"}"#), Some(Decision::Allow));
        assert_eq!(
            parse("{\"decision\":\"replace\",\"prompt\":\"新正文\"}\n"),
            Some(Decision::Replace {
                prompt: "新正文".into()
            })
        );
        assert_eq!(
            parse(r#"{"decision":"reply","text":"好","note":"多余字段不影响"}"#),
            Some(Decision::Reply { text: "好".into() })
        );
        for invalid in [
            "",
            "allow",
            "{}",
            r#"{"decision":"block"}"#,
            r#"{"decision":"replace"}"#,
            r#"{"decision":"replace","prompt":"  "}"#,
            r#"{"decision":"reply","text":""}"#,
            "{\"decision\":\"allow\"}\n{\"decision\":\"allow\"}",
        ] {
            assert_eq!(parse(invalid), None, "{invalid:?}");
        }
    }

    #[test]
    fn the_command_reads_the_message_from_stdin_and_runs_in_the_agent_dir() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_in(
            dir.path(),
            &hook("cat > seen.json; echo '{\"decision\":\"allow\"}'"),
            "你好",
        );
        assert_eq!(run, HookRun::Decided(Decision::Allow));
        let seen: serde_json::Value =
            serde_json::from_slice(&std::fs::read(dir.path().join("seen.json")).unwrap()).unwrap();
        assert_eq!(seen["hook_event_name"], "before_prompt");
        assert_eq!(seen["prompt"], "你好");
        assert_eq!(seen["origin"], "human");
        assert_eq!(seen["sender"]["name"], "张三");
        assert!(seen["quote"].is_null());
        assert_eq!(seen["attachments"], serde_json::json!([]));
    }

    /// 命令完全不读 stdin,正文又大过管道缓冲:不能堵住。
    #[test]
    fn a_command_that_ignores_a_large_input_still_finishes() {
        let dir = tempfile::tempdir().unwrap();
        let run = run_in(
            dir.path(),
            &hook("echo '{\"decision\":\"allow\"}'"),
            &"长".repeat(200_000),
        );
        assert_eq!(run, HookRun::Decided(Decision::Allow));
    }

    #[test]
    fn failures_are_told_apart() {
        let dir = tempfile::tempdir().unwrap();
        let fail = |command: &str| match run_in(dir.path(), &hook(command), "x") {
            HookRun::Failed(failure) => failure,
            other => panic!("{command}: {other:?}"),
        };
        assert_eq!(
            fail("echo '{\"decision\":\"allow\"}'; exit 3"),
            HookFailure::Exit(Some(3)),
            "退出码非 0 时不看输出"
        );
        assert_eq!(fail("kill -9 $$"), HookFailure::Exit(None));
        assert_eq!(fail("./没有这个命令"), HookFailure::Exit(Some(127)));
        assert_eq!(fail("true"), HookFailure::InvalidOutput);
        assert_eq!(
            fail("head -c 1100000 /dev/zero"),
            HookFailure::OversizedOutput
        );
        let missing = dir.path().join("没有这个目录");
        assert_eq!(
            run::<()>(
                &hook("true"),
                &input("x"),
                &missing,
                &dir.path().join("e"),
                |_| None
            ),
            HookRun::Failed(HookFailure::Start)
        );
    }

    fn alive(pid_file: &Path) -> bool {
        let pid: i32 = std::fs::read_to_string(pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        nix::sys::signal::kill(Pid::from_raw(pid), None).is_ok()
    }

    /// 孙进程被收养后由 init 回收,进程表里消失要晚一点点。
    fn assert_gone(pid_file: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while alive(pid_file) {
            assert!(Instant::now() < deadline, "孙进程还活着");
            std::thread::sleep(POLL);
        }
    }

    const SPAWN_GRANDCHILD: &str = "sleep 300 & echo $! > grandchild.pid; wait";

    #[test]
    fn a_timeout_ends_the_whole_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let mut slow = hook(SPAWN_GRANDCHILD);
        slow.timeout_secs = 1;
        assert_eq!(
            run_in(dir.path(), &slow, "x"),
            HookRun::Failed(HookFailure::Timeout(1))
        );
        assert_gone(&dir.path().join("grandchild.pid"));
    }

    /// 命令忽略 SIGTERM 也停得下来。
    #[test]
    fn stopping_ends_the_whole_process_group_even_if_it_ignores_sigterm() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let run = run(
            &hook(&format!("trap '' TERM; {SPAWN_GRANDCHILD}")),
            &input("x"),
            dir.path(),
            &dir.path().join("stderr"),
            |_| {
                std::fs::read_to_string(&pid_file)
                    .is_ok_and(|pid| pid.ends_with('\n'))
                    .then_some("打断")
            },
        );
        assert_eq!(run, HookRun::Stopped("打断"));
        assert_gone(&pid_file);
    }

    /// 正常结束的命令留下的后台进程握着 stdout:不等它,也不杀它。
    #[test]
    fn a_background_process_left_behind_does_not_hold_up_the_decision() {
        let dir = tempfile::tempdir().unwrap();
        let started = Instant::now();
        let run = run_in(
            dir.path(),
            &hook("sleep 300 & echo $! > bg.pid; echo '{\"decision\":\"allow\"}'"),
            "x",
        );
        assert_eq!(run, HookRun::Decided(Decision::Allow));
        assert!(started.elapsed() < Duration::from_secs(15));
        let pid_file = dir.path().join("bg.pid");
        assert!(alive(&pid_file));
        let pid: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let _ = nix::sys::signal::kill(Pid::from_raw(pid), Signal::SIGKILL);
    }

    /// 命令拿不到 summon 与飞书的环境变量;stderr 落在本机文件,仅本人可读,每次覆盖。
    #[test]
    fn the_environment_is_scrubbed_and_stderr_stays_on_disk() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let stderr = dir.path().join("logs/stderr");
        std::fs::create_dir_all(stderr.parent().unwrap()).unwrap();
        std::fs::write(&stderr, "上一次的很长很长的诊断输出").unwrap();
        std::fs::set_permissions(&stderr, std::fs::Permissions::from_mode(0o600)).unwrap();
        let run = run_in(
            dir.path(),
            &hook("env > env.txt; echo 诊断 >&2; echo '{\"decision\":\"allow\"}'"),
            "x",
        );
        assert_eq!(run, HookRun::Decided(Decision::Allow));
        let env = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
        assert!(env.lines().any(|line| line.starts_with("PATH=")), "{env}");
        for line in env.lines() {
            assert!(
                !line.starts_with("SUMMON_") && !line.starts_with("FEISHU_"),
                "{line}"
            );
        }
        assert!(!env.contains("CARGO_MANIFEST_DIR"), "没有清掉父进程的环境");
        assert_eq!(std::fs::read_to_string(&stderr).unwrap(), "诊断\n");
        assert_eq!(
            std::fs::metadata(&stderr).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
