use super::*;
use crate::runtime::daemon::chat_meta::{
    effective_work_dir, start_work_dir, work_dir_plan, write_chat_cwd_checked,
    write_chat_meta_checked,
};
use summon_core::work_dir::{WorkDirPlan, WorkDirSource};

fn agent(home: &Path, name: &str) -> Agent {
    let mut a: Agent =
        serde_yaml::from_str(&format!("name: {name}\nruntime:\n  cli: claude")).unwrap();
    a.dir = home.join("agents").join(name);
    let workspace = a.dir.join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    a.runtime.as_mut().unwrap().working_dir = Some(workspace.display().to_string());
    a
}

fn session(a: &Agent, id: &str) -> String {
    a.tmux_name_for_chat("group", id, false)
}

fn launch(a: &Agent, id: &str) -> PathBuf {
    start_work_dir(a, &session(a, id), Some(id), None)
        .unwrap()
        .unwrap()
        .into()
}

#[test]
fn new_groups_share_only_within_the_same_group_and_home() {
    let home = tempfile::tempdir().unwrap();
    let a = agent(home.path(), "alpha");
    let b = agent(home.path(), "beta");
    for bot in [&a, &b] {
        migrate(bot).unwrap();
    }
    let id = "oc_project";
    let name = session(&a, id);
    let expected = home.path().join("workspaces").join(chat_tag("group", id));
    assert_eq!(
        effective_work_dir(&a, &name, Some(id)).as_deref(),
        expected.to_str()
    );
    assert!(matches!(
        work_dir_plan(&a, &name, Some(id), None),
        WorkDirPlan::Use {
            source: WorkDirSource::GroupWorkspace,
            ..
        }
    ));
    assert!(!expected.exists());
    let (first, second) = std::thread::scope(|scope| {
        let other = scope.spawn(|| launch(&b, id));
        (launch(&a, id), other.join().unwrap())
    });
    assert_eq!(first, expected);
    assert_eq!(first, second);
    assert!(first.is_dir());
    use std::os::unix::fs::PermissionsExt;
    for dir in [first.as_path(), first.parent().unwrap()] {
        assert_eq!(fs::metadata(dir).unwrap().permissions().mode() & 0o077, 0);
    }
    assert_ne!(first, launch(&a, "oc_other"));
    write_chat_meta_checked(&a, &name, id, "group", None, "test", None).unwrap();
    migrate(&a).unwrap();
    assert_eq!(launch(&a, id), first);
    for owner in [true, false] {
        let dm = a.tmux_name_for_chat("p2p", id, owner);
        assert_eq!(
            start_work_dir(&a, &dm, Some(id), None).unwrap(),
            a.working_dir()
        );
    }
}

#[test]
fn upgrade_preserves_history_across_reset_and_does_not_move_files() {
    let home = tempfile::tempdir().unwrap();
    let a = agent(home.path(), "alpha");
    let old = a.dir.join("workspace");
    fs::write(old.join("notes"), b"keep").unwrap();
    let state = a.state_dir();
    write_chat_meta_checked(&a, &session(&a, "one"), "one", "group", None, "test", None).unwrap();
    for ext in ["session", "previous-session"] {
        fs::write(
            state
                .join("runtime/chats")
                .join(format!("{}.{ext}", session(&a, ext))),
            "id=test",
        )
        .unwrap();
    }
    for dir in ["sessions", "threads"] {
        fs::create_dir_all(state.join(dir).join(chat_tag("group", dir))).unwrap();
    }
    migrate(&a).unwrap();
    fs::remove_dir_all(state.join("runtime/chats")).unwrap();
    migrate(&a).unwrap();
    for id in ["one", "session", "previous-session", "sessions", "threads"] {
        assert_eq!(launch(&a, id), old);
    }
    assert_eq!(fs::read(old.join("notes")).unwrap(), b"keep");
    assert!(!home.path().join("workspaces").exists());
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    write_chat_cwd_checked(&a, &session(&a, "one"), project.to_str().unwrap()).unwrap();
    migrate(&a).unwrap();
    assert_eq!(launch(&a, "one"), project);
}

#[test]
fn higher_priority_directories_win_without_creating_shared_files() {
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), "alpha");
    migrate(&a).unwrap();
    let id = "project";
    let name = session(&a, id);
    let project = home.path().join("project");
    fs::create_dir(&project).unwrap();
    a.runtime.as_mut().unwrap().chat_working_dirs =
        Some([(id.into(), project.display().to_string())].into());
    assert_eq!(launch(&a, id), project);
    write_chat_cwd_checked(&a, &name, home.path().to_str().unwrap()).unwrap();
    assert_eq!(launch(&a, id), home.path());
    assert_eq!(
        start_work_dir(&a, &name, Some(id), project.to_str())
            .unwrap()
            .as_deref(),
        project.to_str()
    );
    a.runtime.as_mut().unwrap().working_dir = Some(project.display().to_string());
    assert_eq!(launch(&a, "another"), project);
    assert!(!home.path().join("workspaces").exists());
}

#[test]
fn directory_failure_cannot_redirect_group_to_agent_or_peer() {
    let home = tempfile::tempdir().unwrap();
    let a = agent(home.path(), "alpha");
    migrate(&a).unwrap();
    let root = home.path().join("workspaces");
    std::os::unix::fs::symlink(&a.dir, &root).unwrap();
    let start = || start_work_dir(&a, &session(&a, "new"), Some("new"), None);
    assert!(start().is_err());
    fs::remove_file(&root).unwrap();
    fs::create_dir(&root).unwrap();
    let target = root.join(chat_tag("group", "new"));
    std::os::unix::fs::symlink(&a.dir, &target).unwrap();
    assert!(start().is_err());
    fs::remove_file(&target).unwrap();
    fs::write(target, "blocker").unwrap();
    assert!(start().is_err());
}

#[test]
fn incomplete_scan_is_retryable_and_does_not_publish_a_partial_index() {
    let home = tempfile::tempdir().unwrap();
    let a = agent(home.path(), "alpha");
    let old = session(&a, "old");
    write_chat_meta_checked(&a, &old, "old", "group", None, "test", None).unwrap();
    let blocked = a.state_dir().join("threads");
    fs::write(&blocked, "file").unwrap();
    assert!(migrate(&a).is_err());
    assert!(!snapshot(&a).exists());
    assert!(start_work_dir(&a, &old, Some("old"), None).is_err());
    fs::remove_file(blocked).unwrap();
    migrate(&a).unwrap();
    assert_eq!(launch(&a, "old"), a.dir.join("workspace"));
    let new = session(&a, "new");
    fs::remove_dir_all(snapshot(&a)).unwrap();
    assert!(start_work_dir(&a, &new, Some("new"), None).is_err());
}

#[test]
fn reset_retains_the_new_group_directory_and_files() {
    let home = tempfile::tempdir().unwrap();
    let a = agent(home.path(), "alpha");
    migrate(&a).unwrap();
    let id = "example";
    let cwd = launch(&a, id);
    fs::write(cwd.join("notes"), "example").unwrap();
    let name = session(&a, id);
    write_chat_meta_checked(&a, &name, id, "group", None, "test", None).unwrap();
    crate::session::resume_store::write(&a, &name, a.cli_kind(), "test", cwd.to_str(), None);
    assert!(crate::session::resume_store::clear_chat(
        &a,
        &name,
        &chat_tag("group", id)
    ));
    migrate(&a).unwrap();
    assert_eq!(
        fs::read_to_string(launch(&a, id).join("notes")).unwrap(),
        "example"
    );
}

#[test]
fn switching_from_custom_to_generated_directory_uses_the_admission_snapshot() {
    let home = tempfile::tempdir().unwrap();
    let mut a = agent(home.path(), "alpha");
    let default = a.working_dir().unwrap();
    a.runtime.as_mut().unwrap().working_dir = Some(home.path().display().to_string());
    write_chat_meta_checked(&a, &session(&a, "old"), "old", "group", None, "test", None).unwrap();
    migrate(&a).unwrap();
    assert_eq!(launch(&a, "old"), home.path());
    fs::write(
        a.manifest_path(),
        format!("name: alpha\nruntime:\n  cli: claude\n  working_dir: {default}\n"),
    )
    .unwrap();
    let reloaded = a.reread().unwrap();
    assert_eq!(launch(&reloaded, "old"), a.dir.join("workspace"));
    assert_eq!(
        launch(&reloaded, "new"),
        home.path()
            .join("workspaces")
            .join(chat_tag("group", "new"))
    );
}

#[test]
fn interactive_rollout_lookup_has_a_unique_directory_per_bot_and_group() {
    for cli in ["codex", "traex", "agy"] {
        let home = tempfile::tempdir().unwrap();
        let mut a = agent(home.path(), "alpha");
        let mut b = agent(home.path(), "beta");
        for bot in [&mut a, &mut b] {
            bot.runtime.as_mut().unwrap().cli = Some(cli.into());
            migrate(bot).unwrap();
        }
        assert_eq!(launch(&a, "shared"), launch(&b, "shared"));
        for bot in [&mut a, &mut b] {
            bot.runtime.as_mut().unwrap().headless = Some(false);
        }
        let (left, right) = std::thread::scope(|scope| {
            let other = scope.spawn(|| launch(&b, "project"));
            (launch(&a, "project"), other.join().unwrap())
        });
        assert_ne!(
            left.canonicalize().unwrap(),
            right.canonicalize().unwrap(),
            "{cli}"
        );
        assert_ne!(left, launch(&a, "other"));
        assert_eq!(left, launch(&a, "project"));
    }
}
