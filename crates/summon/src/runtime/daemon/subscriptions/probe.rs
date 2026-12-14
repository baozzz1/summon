//! 可信只读探针。stdout 只接受状态或时间戳，任意其他输出均不进入指令。
use std::io::Read;
use std::os::unix::{
    fs::{MetadataExt, OpenOptionsExt},
    process::CommandExt,
};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use summon_core::subscription::Observation;

const MAX_BYTES: u64 = 16 * 1024 * 1024;

fn source_bytes(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file()
        || meta.mode() & 0o022 != 0
        || meta.mode() & 0o100 == 0
        || meta.uid() != nix::unistd::Uid::effective().as_raw()
        || meta.len() > MAX_BYTES
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= MAX_BYTES).then_some(bytes)
}

pub(super) fn fingerprint(path: &Path) -> Option<String> {
    Some(crate::runtime::document_comments::hex_digest(
        &source_bytes(path)?,
    ))
}

// 安装者可能在校验与 spawn 之间替换路径。执行私有快照，文件内容与授权的摘要绑定。
fn snapshot(path: &Path, digest: &str) -> Option<tempfile::TempDir> {
    let bytes = source_bytes(path)?;
    if crate::runtime::document_comments::hex_digest(&bytes) != digest {
        return None;
    }
    let dir = tempfile::tempdir().ok()?;
    crate::runtime::fsio::atomic_write_mode(&dir.path().join("probe"), &bytes, 0o500).ok()?;
    Some(dir)
}

pub(super) fn query(
    path: &Path,
    digest: &str,
    key: &str,
    stop: &AtomicBool,
    limit: Duration,
) -> Observation {
    let Some(dir) = snapshot(path, digest) else {
        return Observation::Unknown;
    };
    let mut cmd = Command::new(dir.path().join("probe"));
    cmd.env_clear()
        .current_dir("/")
        .arg(key)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    for k in ["HOME", "PATH", "LANG", "TMPDIR"] {
        if let Some(v) = std::env::var_os(k) {
            cmd.env(k, v);
        }
    }
    let Ok(mut child) = cmd.spawn() else {
        return Observation::Unknown;
    };
    let start = Instant::now();
    let mut out = child.stdout.take().expect("piped stdout");
    // 输出最多 32 字节。先等程序退出，大量输出填满管道时由查询时限收口。
    loop {
        if stop.load(Ordering::Relaxed) || start.elapsed() >= limit {
            break;
        }
        match child.try_wait() {
            Ok(None) => std::thread::sleep(Duration::from_millis(40)),
            Ok(Some(status)) if status.success() => {
                // 子进程可能继承写端，必须读到 EOF 才承认结果完整。
                if nix::fcntl::fcntl(
                    &out,
                    nix::fcntl::FcntlArg::F_SETFL(nix::fcntl::OFlag::O_NONBLOCK),
                )
                .is_err()
                {
                    return Observation::Unknown;
                }
                let mut buf = String::new();
                return match (&mut out).take(33).read_to_string(&mut buf) {
                    Ok(n) if n <= 32 && buf.trim() == "pending" => Observation::Pending,
                    Ok(n) if n <= 32 && buf.trim().bytes().all(|b| b.is_ascii_digit()) => buf
                        .trim()
                        .parse()
                        .map(Observation::Occurred)
                        .unwrap_or(Observation::Unknown),
                    _ => Observation::Unknown,
                };
            }
            Ok(Some(_)) => return Observation::Unknown,
            Err(_) => break,
        }
    }
    let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
    let _ = child.kill();
    let _ = child.wait();
    Observation::Unknown
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::write_test_executable;
    #[test]
    fn replacement_after_validation_cannot_change_the_program() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source");
        write_test_executable(&path, "#!/bin/sh\necho pending\n");
        let digest = fingerprint(&path).unwrap();
        let frozen = snapshot(&path, &digest).unwrap();
        write_test_executable(&path, "#!/bin/sh\necho 100\n");
        assert_eq!(
            Command::new(frozen.path().join("probe"))
                .output()
                .unwrap()
                .stdout,
            b"pending\n"
        );
        assert!(snapshot(&path, &digest).is_none());
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(fingerprint(&link).is_none());
    }

    #[test]
    fn isolated_source_and_query_deadline() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("source");
        write_test_executable(
            &path,
            r#"#!/bin/sh
case "$1" in
    build.8) echo 1700000000000 ;;
    mr.9) echo pending ;;
    failure) echo pending; exit 1 ;;
    hang) sleep 10 ;;
    *) echo "untrusted payload" ;;
esac
"#,
        );
        let digest = fingerprint(&path).unwrap();
        let read = |key| {
            query(
                &path,
                &digest,
                key,
                &AtomicBool::new(false),
                Duration::from_millis(500),
            )
        };
        assert_eq!(read("build.8"), Observation::Occurred(1700000000000));
        assert_eq!(read("mr.9"), Observation::Pending);
        for key in ["failure", "payload", "hang"] {
            assert_eq!(read(key), Observation::Unknown)
        }
        write_test_executable(&path, "#!/bin/sh\necho pending");
        assert_eq!(read("mr.9"), Observation::Unknown);
    }
}
