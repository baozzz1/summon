use super::*;
use crate::bridge::store::BridgeStore;
use std::{fs, path::Path, sync::RwLock};

const GROUP: &str = "oc_group";

fn agent(root: &Path, name: &str, operator: &str) -> Agent {
    let dir = root.join("agents").join(name);
    fs::create_dir_all(&dir).unwrap();
    let yaml = format!("name: {name}\nruntime:\n  cli: codex\nfeishu:\n  app_id_env: TEST_APP\n  app_secret_env: TEST_KEY\n  allowed_users: [{operator}]\n");
    let mut a: Agent = serde_yaml::from_str(&yaml).unwrap();
    a.dir = dir;
    fs::create_dir_all(a.state_dir()).unwrap();
    fs::write(a.manifest_path(), yaml).unwrap();
    fs::write(
        a.dir.join(".env"),
        format!("TEST_APP={name}\nTEST_KEY=example\n"),
    )
    .unwrap();
    a
}

fn epoch(a: &Agent) -> FeishuEpochIdentity {
    FeishuEpochIdentity::from_resolved(a, Some(&a.name), Some("example"))
}

fn batch(source: &Agent, root: &Path) -> Batch {
    let path = root.join("project dir");
    fs::create_dir_all(&path).unwrap();
    Batch {
        source: source.clone(),
        epoch: epoch(source),
        request: Arc::new(Request {
            chat: GROUP.into(),
            kind: "group".into(),
            user: "ou_owner".into(),
            union: "on_owner".into(),
            path: path.to_str().unwrap().into(),
            reply: Reply::Group(None),
        }),
    }
}

#[test]
fn all_workdir_arg_is_explicit_and_keeps_spaces() {
    let command = summon_core::ipc::cd_command("/cd --all ~/project dir", &[]).unwrap();
    assert_eq!(all_path(&command), Some("~/project dir"));
    assert_eq!(all_path("--all"), Some(""));
    assert_eq!(all_path("--all  /my project "), Some("/my project"));
    for arg in ["", "--all-other", "--all/p", "/path --all"] {
        assert_eq!(all_path(arg), None);
    }
    for arg in ["", ".", "../", "/\n", "/tmp\0"] {
        assert_eq!(directory(arg), None);
    }
}

#[test]
fn group_workdir_rechecks_live_authority_deadline_and_storage() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = agent(root, "source", "ou_owner");
    let target = agent(root, "target", "on_owner");
    let wal = InboxWal::new(root.join("inbox"));
    let bridge = BridgeStore::new(root.join("bridge"));
    let session = target.tmux_name_for_chat("group", GROUP, false);
    let mut c = Change {
        batch: batch(&source, root),
        name: target.name.clone(),
        scope: feishu_delivery_scope(&target),
        open: String::new(),
        deadline: Instant::now() + Duration::from_secs(60),
        reply: channel().0,
    };
    let commit = |c: &Change| {
        c.commit(
            &target,
            &epoch(&target),
            &HashMap::new(),
            &bridge,
            &wal,
            false,
        )
    };
    Arc::make_mut(&mut c.batch.request).kind = "p2p".into();
    assert_eq!(commit(&c), Outcome::Denied);
    c.batch = batch(&source, root);
    Arc::make_mut(&mut c.batch.request).union.clear();
    assert_eq!(commit(&c), Outcome::Denied);
    c.batch = batch(&source, root);
    c.deadline = Instant::now();
    assert_eq!(commit(&c), Outcome::Unavailable);
    c.deadline = Instant::now() + Duration::from_secs(60);
    agent(root, "target", "on_other");
    assert_eq!(commit(&c), Outcome::Denied);
    agent(root, "target", "on_owner");
    agent(root, "source", "ou_other");
    assert_eq!(commit(&c), Outcome::Denied);
    agent(root, "source", "ou_owner");
    fs::write(
        target.dir.join(".env"),
        "TEST_APP=target\nTEST_KEY=changed\n",
    )
    .unwrap();
    assert_eq!(commit(&c), Outcome::Denied);
    agent(root, "target", "on_owner");
    let set_enabled = |enabled| {
        crate::runtime::agent_availability::AgentAvailability::lock(&root.join("inbox"), "target")
            .unwrap()
            .set_enabled(enabled)
            .unwrap()
    };
    set_enabled(false);
    assert_eq!(commit(&c), Outcome::Denied);
    set_enabled(true);
    let slot = summon_core::bridge::ScopedChatKey::new(&c.scope, &target.name, GROUP).storage_key();
    bridge
        .with_state(|state| {
            state.slots.insert(
                slot.clone(),
                summon_core::bridge::ChatSlot::Pending {
                    ticket_id: "ticket".into(),
                    revision: 1,
                    expires_at_ms: u64::MAX,
                },
            );
            Ok(())
        })
        .unwrap();
    assert_eq!(commit(&c), Outcome::Unavailable);
    bridge
        .with_state(|state| {
            state.slots.remove(&slot);
            Ok(())
        })
        .unwrap();
    assert!(read_chat_cwd(&target, &session).is_none());
    fs::remove_dir(&c.batch.request.path).unwrap();
    assert_eq!(commit(&c), Outcome::Failed);
    fs::create_dir(&c.batch.request.path).unwrap();
    fs::create_dir_all(chat_cwd_path(&target, &session)).unwrap();
    assert_eq!(commit(&c), Outcome::Failed);
    fs::remove_dir(chat_cwd_path(&target, &session)).unwrap();
    assert_eq!(commit(&c), Outcome::Saved);
    assert_eq!(commit(&c), Outcome::Saved);
    assert_eq!(
        read_chat_cwd(&target, &session).as_ref(),
        Some(&c.batch.request.path)
    );
}

fn mock(pages: Vec<&'static str>) -> (Arc<FeishuClient>, thread::JoinHandle<()>) {
    let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
    let client = FeishuClient::with_test_base_connection_close(format!(
        "http://{}",
        server.server_addr().to_ip().unwrap()
    ));
    let handle = thread::spawn(move || {
        for body in std::iter::once(r#"{"code":0,"tenant_access_token":"token","expire":7200}"#)
            .chain(pages)
        {
            let req = server
                .recv_timeout(Duration::from_secs(8))
                .unwrap()
                .unwrap();
            req.respond(tiny_http::Response::from_string(body)).unwrap();
        }
    });
    (Arc::new(client), handle)
}

const IN_GROUP: &str = r#"{"code":0,"data":{"items":[{"chat_id":"oc_group"}],"has_more":false}}"#;
const OUTSIDE: &str = r#"{"code":0,"data":{"items":[],"has_more":false}}"#;

#[test]
fn group_workdir_routes_only_members_maps_open_ids_and_preserves_other_chats() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = agent(root, "source", "ou_owner");
    let b = batch(&source, root);
    let mut identities = HashMap::new();
    let mut routes = HashMap::new();
    let mut workers = vec![];
    let mut servers = vec![];
    let mut expect = Report::default();
    let bridge = BridgeStore::new(root.join("bridge"));
    let wal = InboxWal::new(root.join("inbox"));
    let (tx, rx) = channel();
    for (name, op, pages, outcome) in [
        ("source", "ou_owner", vec![IN_GROUP], Some(Outcome::Saved)),
        (
            "mapped",
            "ou_mapped",
            vec![
                IN_GROUP,
                r#"{"code":0,"data":{"user":{"open_id":"ou_mapped","union_id":"on_owner"}}}"#,
            ],
            Some(Outcome::Saved),
        ),
        (
            "denied",
            "ou_owner",
            vec![
                IN_GROUP,
                r#"{"code":0,"data":{"user":{"open_id":"ou_different"}}}"#,
            ],
            Some(Outcome::Denied),
        ),
        ("outside", "on_owner", vec![OUTSIDE], None),
        (
            "incomplete",
            "on_owner",
            vec![r#"{"code":0,"data":{"items":[],"page_token":"next"}}"#],
            Some(Outcome::Unavailable),
        ),
        (
            "malformed",
            "on_owner",
            vec![r#"{"code":0,"data":{"items":[],"has_more":"false"}}"#],
            Some(Outcome::Unavailable),
        ),
        (
            "mismatch",
            "ou_owner",
            vec![
                IN_GROUP,
                r#"{"code":0,"data":{"user":{"open_id":"ou_owner","union_id":"on_another"}}}"#,
            ],
            Some(Outcome::Unavailable),
        ),
        (
            "unknown",
            "on_owner",
            vec![r#"{"code":1}"#],
            Some(Outcome::Unavailable),
        ),
    ] {
        let a = agent(root, name, op);
        let (client, server) = mock(pages);
        servers.push(server);
        let mut d = drain_agent_for_test(&a, name, "example");
        d.client = client;
        identities.insert(name.to_string(), d);
        routes.insert(name.to_string(), tx.clone());
        if let Some(outcome) = outcome {
            expect.record(name, outcome);
        }
        let other = a.tmux_name_for_chat("group", "oc_other", false);
        write_chat_cwd_checked(&a, &other, "/").unwrap();
        workers.push((a, other, outcome));
    }
    let fc = identities["source"].client.clone();
    let core = Core::new(HashMap::new(), routes, vec![]);
    core.attach_agent_identities(Arc::new(RwLock::new(identities)));
    let (live_tx, live_rx) = channel();
    let live = ChatHandle {
        tx: live_tx,
        last_activity: SystemTime::now(),
        idle_prompted: false,
        chat_type: "group".into(),
        tmux_name: source.tmux_name_for_chat("group", GROUP, false),
        tmux_seen_live: false,
        local_claimed: true,
        last_inbound_scheduled: false,
        last_inbound_id: String::new(),
        turn_was_active: false,
        subagent_state: None,
        menu_ledger: None,
    };
    let chats = HashMap::from([(GROUP.to_string(), live)]);
    thread::scope(|s| {
        let result = s.spawn(|| run(&core, &fc, &b));
        for _ in 0..3 {
            let DispatchMsg::GroupWorkdir(c) = rx.recv_timeout(Duration::from_secs(8)).unwrap()
            else {
                panic!()
            };
            let (a, _, _) = workers.iter().find(|(a, _, _)| a.name == c.name).unwrap();
            let empty = HashMap::new();
            c.apply(
                a,
                &epoch(a),
                if a.name == "source" { &chats } else { &empty },
                &bridge,
                &wal,
                false,
            );
        }
        let text = result.join().unwrap();
        assert_eq!(text, expect.render(false));
        assert!(!text.contains("project dir") && !text.contains("mapped"));
    });
    for server in servers {
        server.join().unwrap();
    }
    assert!(matches!(live_rx.try_recv(),Ok(ThreadMsg::GroupWorkdir(p)) if p==b.request.path));
    for (a, other, outcome) in workers {
        let session = a.tmux_name_for_chat("group", GROUP, false);
        assert_eq!(
            read_chat_cwd(&a, &session).as_ref(),
            (outcome == Some(Outcome::Saved)).then_some(&b.request.path)
        );
        assert_eq!(read_chat_cwd(&a, &other).as_deref(), Some("/"));
    }
    assert!(expect.render(true).contains("mapped"));
    assert!(!expect.render(true).contains("outside"));
}

#[test]
fn stale_private_workdir_card_cannot_update_after_leaving() {
    let tmp = tempfile::tempdir().unwrap();
    let source = agent(tmp.path(), "source", "ou_owner");
    let mut b = batch(&source, tmp.path());
    Arc::make_mut(&mut b.request).reply = Reply::Private;
    let (fc, server) = mock(vec![IN_GROUP, OUTSIDE]);
    let core = Core::new(HashMap::new(), HashMap::new(), vec![]);
    assert_eq!(run(&core, &fc, &b), summon_i18n::text!("group_cd.denied"));
    server.join().unwrap();
}

#[test]
fn source_identity_must_match_before_cache_or_cross_bot_write() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let source = agent(root, "source", "ou_owner");
    let target = agent(root, "target", "on_other");
    let (fc, server) = mock(vec![
        r#"{"code":1,"data":{"user":{"open_id":"ou_owner","union_id":"on_other"}}}"#,
        r#"{"code":0,"data":{"user":{"open_id":"ou_other","union_id":"on_other"}}}"#,
        r#"{"code":0,"data":{"user":{"open_id":"ou_owner","union_id":"on_owner"}}}"#,
    ]);
    let mut b = batch(&source, root);
    for _ in 0..2 {
        Arc::make_mut(&mut b.request).union = fc.resolve_union_id("ou_owner");
        assert!(b.request.union.is_empty());
        assert!(!b.current_source());
        assert!(!b.request.allowed(&target, ""));
    }
    assert_eq!(fc.resolve_union_id("ou_owner"), "on_owner");
    server.join().unwrap();
    assert_eq!(fc.resolve_union_id("ou_owner"), "on_owner");
}

#[test]
fn group_workdir_never_answers_a_menu_or_retries_on_timeout() {
    let source = include_str!("../chat_thread.rs");
    let arm = source
        .split_once("ThreadMsg::GroupWorkdir(path) => {")
        .unwrap()
        .1
        .split_once("ThreadMsg::SwitchApply {")
        .unwrap()
        .0;
    assert_eq!(arm.matches(".send_command_once(").count(), 1);
    assert!(arm.contains("InjectGate::IdleOnly"));
    for unsafe_action in [
        "send_enter(",
        "send_key(",
        "poll_switch_confirm(",
        "send_line_for_driver(",
        "inject_command(",
    ] {
        assert!(!arm.contains(unsafe_action), "{unsafe_action}");
    }
}
