use super::*;
use crate::runtime::current_turn_store::CurrentTurnOrigin;
use clap::Parser;
use std::{
    collections::HashMap,
    sync::{mpsc::channel, RwLock},
};

fn fixture() -> (tempfile::TempDir, Agent, Store, CurrentTurnContext) {
    let (agent,tmp)=crate::test_support::agent_dir("codex","feishu:\n  app_id_env: TEST_APP\n  app_secret_env: TEST_KEY\n  allowed_users: [ou_owner]\n");
    fs::write(
        agent.dir.join(".env"),
        "TEST_APP=fixture\nTEST_KEY=example\n",
    )
    .unwrap();
    fs::create_dir_all(agent.dir.join("event-sources")).unwrap();
    let store = Store(tmp.path().join("subscriptions"));
    let turn = CurrentTurnContext {
        turn_id: uuid::Uuid::new_v4().to_string(),
        agent_alias: agent.name.clone(),
        delivery_scope: super::super::feishu_delivery_scope(&agent),
        chat_id: "oc_test".into(),
        chat_type: "group".into(),
        conversation_tag: "g-test".into(),
        message_id: "om_example".into(),
        origin: CurrentTurnOrigin::Feishu,
        schedule_output: ScheduleOutput::Progress,
        requester_open_id: "ou_owner".into(),
        requester_union_id: String::new(),
        requester_is_peer: false,
        requester_is_bot: false,
        thread_id: None,
        root_id: None,
        started_at_ms: 1,
        reattached: false,
    };
    (tmp, agent, store, turn)
}

fn install(
    agent: &Agent,
    store: &Store,
    turn: &CurrentTurnContext,
    source: &str,
    answer: &str,
) -> Record {
    let path = source_path(agent, source);
    crate::test_support::write_test_executable(&path, &format!("#!/bin/sh\necho {answer}\n"));
    let args = || Action::Add {
        source: source.into(),
        key: "project.438".into(),
        timeout: "48h".into(),
        interval: 300,
        content: "run-benchmark".into(),
        on_timeout: Some("report-wait".into()),
    };
    execute(store, agent, turn, args()).unwrap();
    assert!(execute(store, agent, turn, args()).is_err());
    store
        .scan(false)
        .unwrap()
        .into_iter()
        .find(|r| r.source == source)
        .unwrap()
}

#[test]
fn offline_merge_and_training_timeout_resume_in_original_chat() {
    let (tmp, agent, store, turn) = fixture();
    let wal = InboxWal::new(tmp.path().join("inbox"));
    let agents = Arc::new(RwLock::new(HashMap::from([(
        agent.name.clone(),
        super::super::drain_agent_for_test(&agent, "fixture", "example"),
    )])));
    let (tx, rx) = channel();
    let core = Core::new(
        HashMap::new(),
        HashMap::from([(agent.name.clone(), tx)]),
        Vec::new(),
    );
    for (source, answer, outcome) in [
        ("mr-merged", "19", Outcome::Matched),
        ("training", "pending", Outcome::TimedOut),
        ("late", "21", Outcome::Late),
        ("offline", "broken", Outcome::Unverified),
    ] {
        let mut r = install(&agent, &store, &turn, source, answer);
        r.created_ms = 10;
        r.deadline_ms = 20;
        r.next_ms = 20;
        store.save(&r).unwrap();
        for _ in 0..2 {
            tick(
                &Store(store.0.clone()),
                &wal,
                &agents,
                &core,
                &AtomicBool::new(false),
            )
            .unwrap();
        }
        let DispatchMsg::ScheduledFire {
            fire_id,
            prompt,
            chat_id,
            context,
            output,
            ..
        } = rx.try_recv().unwrap()
        else {
            panic!()
        };
        assert_eq!(chat_id, turn.chat_id);
        assert_eq!(fire_id, r.id);
        assert_eq!(context, ScheduleContext::Resume);
        assert_eq!(output, ScheduleOutput::Result);
        assert_eq!(
            prompt.contains("run-benchmark"),
            outcome == Outcome::Matched
        );
        assert_eq!(prompt.contains("report-wait"), outcome != Outcome::Matched);
        assert!(rx.try_recv().is_err());
        let saved = store.read(&r.id).unwrap();
        assert!(matches!(saved.state,State::Accepted{decision,..} if decision.outcome==outcome));
        let verify = |scope: &str, chat: &str, p: &str| {
            verify_in(&store, &agent, scope, chat, "group", &r.id, Some(p))
        };
        verify(&turn.delivery_scope, &chat_id, &prompt).unwrap();
        assert!(verify("wrong", &chat_id, &prompt).is_err());
        assert!(verify(&turn.delivery_scope, "oc_elsewhere", &prompt).is_err());
        assert!(verify(&turn.delivery_scope, &chat_id, "other").is_err());
        assert!(store.cancel(&r.target, &r.id).is_err());
        assert!(store.scan(false).unwrap().is_empty());
    }
    assert_eq!(wal.scan_pending().len(), 4);
    assert_eq!(
        history(&store.scan(true).unwrap(), "mr-merged")["p90_ms"],
        9
    );
    assert_eq!(
        history(&store.scan(true).unwrap(), "training")["p90_ms"],
        Value::Null
    );
}

#[test]
fn durable_decision_survives_route_failure_and_lost_checkpoint() {
    let (tmp, agent, store, turn) = fixture();
    let wal = InboxWal::new(tmp.path().join("inbox"));
    let r = install(&agent, &store, &turn, "merge", "pending");
    store
        .settle(
            &r,
            Some((r.deadline_ms, r.deadline_ms, Observation::Pending)),
            |r, p| deliver(&wal, r, p, |_| false),
        )
        .unwrap();
    assert!(wal.scan_pending().is_empty());
    let ready = store.read(&r.id).unwrap();
    assert!(matches!(ready.state, State::Ready { .. }));
    assert!(store
        .settle(&ready, None, |r, p| {
            assert!(deliver(&wal, r, p, |_| true)?);
            anyhow::bail!("checkpoint")
        })
        .is_err());
    assert_eq!(wal.scan_pending().len(), 1);
    store
        .settle(&ready, None, |r, p| {
            deliver(&wal, r, p, |_| panic!("duplicate"))
        })
        .unwrap();
    assert!(matches!(
        store.read(&r.id).unwrap().state,
        State::Accepted { .. }
    ));
    assert_eq!(wal.scan_pending().len(), 1);
}

#[test]
fn lost_checkpoint_retains_consumed_evidence_until_archived() {
    use crate::runtime::inbox_wal::MarkStartedOutcome;
    let (tmp, agent, store, turn) = fixture();
    let wal = InboxWal::new(tmp.path().join("inbox"));
    let r = install(&agent, &store, &turn, "merge", "pending");
    assert!(store
        .settle(
            &r,
            Some((r.deadline_ms, r.deadline_ms, Observation::Pending)),
            |r, p| {
                assert!(deliver(&wal, r, p, |_| true)?);
                anyhow::bail!("checkpoint")
            }
        )
        .is_err());
    let ready = store.read(&r.id).unwrap();
    let claim = || {
        wal.mark_started(&r.target.agent, &r.target.scope, &r.id)
            .unwrap()
    };
    assert_eq!(claim(), MarkStartedOutcome::Marked);
    wal.mark_consumed_after_start(&r.target.agent, &r.target.scope, &r.id)
        .unwrap();
    let later = now() as u64 + 8 * 86_400_000;
    wal.cleanup_consumed(later);
    assert_eq!(claim(), MarkStartedOutcome::AlreadyConsumed);
    store
        .settle(&ready, None, |r, p| {
            deliver(&wal, r, p, |_| panic!("duplicate"))
        })
        .unwrap();
    assert_eq!(claim(), MarkStartedOutcome::AlreadyConsumed);
    wal.cleanup_consumed(later);
    assert_eq!(claim(), MarkStartedOutcome::Missing);
}

#[test]
fn optional_union_id_does_not_split_subscriptions() {
    for (before, after) in [("", "on_owner"), ("on_owner", "")] {
        let (_tmp, agent, store, mut turn) = fixture();
        turn.requester_union_id = before.into();
        let r = install(&agent, &store, &turn, "merge", "pending");
        turn.requester_union_id = after.into();
        let target = authorize(&agent, &turn).unwrap();
        assert_ne!(r.target, target);
        assert!(r.target.same_destination(&target));
        let mut duplicate = r.clone();
        duplicate.target = target.clone();
        duplicate.id = format!("evt-{}", uuid::Uuid::new_v4());
        assert!(store.add(&duplicate).is_err());
        assert_eq!(store.scan(true).unwrap().len(), 1);
        let mut other = target.clone();
        other.open_id = "ou_other".into();
        assert!(!r.target.same_destination(&other));
        store.cancel(&target, &r.id).unwrap();
        assert_eq!(store.read(&r.id).unwrap().target.union_id, before);
    }
}

#[test]
fn owner_needs_operate_at_creation_and_after_restart() {
    let (_tmp, mut agent, store, turn) = fixture();
    let r = install(&agent, &store, &turn, "merge", "pending");
    store
        .settle(
            &r,
            Some((r.deadline_ms, r.deadline_ms, Observation::Pending)),
            |_, _| Ok(true),
        )
        .unwrap();
    let verify = || {
        verify_in(
            &store,
            &agent,
            &turn.delivery_scope,
            &turn.chat_id,
            "group",
            &r.id,
            None,
        )
    };
    assert_eq!(
        verify().unwrap(),
        (turn.requester_open_id.clone(), String::new())
    );
    let manifest = agent.manifest_path();
    let yaml = fs::read_to_string(&manifest).unwrap();
    fs::write(&manifest, format!("{yaml}  operators: [ou_another]\n")).unwrap();
    assert!(verify().is_err());
    agent = agent.reread().unwrap();
    assert!(authorize(&agent, &turn).is_err());
    assert!(!r.target.permits(&agent, &turn.delivery_scope));
}

#[test]
fn cancelled_mid_probe_and_corrupt_entries_are_isolated() {
    let (_tmp, agent, store, turn) = fixture();
    let r = install(&agent, &store, &turn, "merge", "pending");
    let mut wrong = r.target.clone();
    wrong.chat = "oc_other".into();
    assert!(store.cancel(&wrong, &r.id).is_err());
    store.cancel(&r.target, &r.id).unwrap();
    store
        .settle(&r, Some((1, 2, Observation::Occurred(2))), |_, _| panic!())
        .unwrap();
    assert_eq!(store.read(&r.id).unwrap().state, State::Cancelled);
    fs::write(store.0.join("evt-broken.json"), "{").unwrap();
    assert_eq!(store.scan(true).unwrap().len(), 1);
    assert!(store.read("../secret").is_err());
    for key in ["../example", "--help", "a b", "/tmp/probe", "source;run"] {
        assert!(!valid_name(key))
    }
}

#[test]
fn registration_requires_a_live_owner_message_and_explicit_timeout() {
    let (_tmp, agent, _store, turn) = fixture();
    authorize(&agent, &turn).unwrap();
    assert!(authorize(
        &agent,
        &CurrentTurnContext {
            thread_id: Some("omt_example".into()),
            ..turn.clone()
        }
    )
    .is_err());
    assert!(authorize(
        &agent,
        &CurrentTurnContext {
            chat_type: "topic_group".into(),
            ..turn.clone()
        }
    )
    .is_err());
    for origin in [CurrentTurnOrigin::Event, CurrentTurnOrigin::Schedule] {
        assert!(authorize(
            &agent,
            &CurrentTurnContext {
                origin,
                ..turn.clone()
            }
        )
        .is_err());
    }
    assert!(authorize(
        &agent,
        &CurrentTurnContext {
            requester_is_bot: true,
            ..turn.clone()
        }
    )
    .is_err());
    assert!(authorize(
        &agent,
        &CurrentTurnContext {
            requester_open_id: "ou_other".into(),
            ..turn.clone()
        }
    )
    .is_err());
    let args = [
        "summon",
        "events",
        "add",
        "--turn-id",
        "fixture",
        "--source",
        "merge",
        "--key",
        "job",
        "--content",
        "check",
    ];
    assert!(crate::cli::cli::Cli::try_parse_from(args).is_err());
    crate::cli::cli::Cli::try_parse_from(args.into_iter().chain(["--timeout", "1h"])).unwrap();
}
