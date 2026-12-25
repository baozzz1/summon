use super::*;
use crate::runtime::inbox_wal::InboxWal;
use crate::runtime::outbox_store::OutboxStore;
use std::sync::Mutex;

const ALLOW: &str = r#"echo '{"decision":"allow"}'"#;

/// 一条 agent.yaml 里的 hook。单引号按 YAML 规则转义。
fn hooks_yaml(hooks: &[(&str, &str)]) -> String {
    let mut yaml = String::from("hooks:\n  before_prompt:\n");
    for (command, extra) in hooks {
        yaml.push_str(&format!(
            "    - command: '{}'\n",
            command.replace('\'', "''")
        ));
        for line in extra.lines() {
            yaml.push_str(&format!("      {line}\n"));
        }
    }
    yaml
}

fn agent(hooks: &[(&str, &str)]) -> (Agent, tempfile::TempDir) {
    crate::test_support::agent_dir("claude", &hooks_yaml(hooks))
}

fn task(id: &str, text: &str) -> ChatTask {
    ChatTask {
        create_time_ms: 0,
        anchor_message_id: None,
        schedule_notice: None,
        fresh_context: false,
        fresh_requested: false,
        queued: false,
        handoff: None,
        sender_is_bot: false,
        text: text.into(),
        message_id: id.into(),
        who: "张三".into(),
        who_id: "ou_x".into(),
        who_union_id: String::new(),
        sender_is_peer: false,
        is_group: false,
        kind: ChatTaskKind::Conversation,
        slash_admitted: false,
        addressed: true,
        parent_id: None,
        thread_id: None,
        root_id: None,
        resources: Vec::new(),
        co_mentioned: Vec::new(),
        hide_context_hint: false,
        reattach: false,
        hook: Default::default(),
        messaging: summon_core::config::builtin_messaging(),
    }
}

fn slash(text: &str) -> ChatTask {
    let mut task = task("om_slash", text);
    task.kind = ChatTaskKind::SlashCommand;
    task.slash_admitted = true;
    task
}

fn scheduled(fire_id: &str, prompt: &str) -> ChatTask {
    scheduled_chat_task(
        fire_id.into(),
        prompt,
        false,
        summon_core::config::builtin_messaging(),
        summon_core::ScheduleOutput::Result,
        summon_core::ScheduleContext::Resume,
        true,
    )
}

/// 假飞书:记下每个请求;`quoted` 是按 id 取消息时返回的正文,发信人固定是本 bot。
struct Feishu {
    client: Arc<FeishuClient>,
    seen: Arc<Mutex<Vec<(String, String, String)>>>,
    server: Arc<tiny_http::Server>,
    thread: Option<thread::JoinHandle<()>>,
}

impl Feishu {
    fn start(quoted: &str) -> Self {
        let server = Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
        let base = format!("http://{}", server.server_addr().to_ip().unwrap());
        let seen: Arc<Mutex<Vec<(String, String, String)>>> = Default::default();
        let (recorded, listener) = (seen.clone(), server.clone());
        let quoted = quoted.to_string();
        let thread = thread::spawn(move || {
            let mut sent = 0;
            while let Ok(Some(mut request)) = listener.recv_timeout(Duration::from_secs(30)) {
                let (method, url) = (request.method().to_string(), request.url().to_string());
                let mut body = String::new();
                std::io::Read::read_to_string(request.as_reader(), &mut body).unwrap();
                recorded
                    .lock()
                    .unwrap()
                    .push((method.clone(), url.clone(), body));
                let response = if url.contains("tenant_access_token") {
                    serde_json::json!({"code": 0, "tenant_access_token": "token", "expire": 7200})
                } else if url.contains("/bot/v3/info") {
                    serde_json::json!({"code": 0, "bot": {"open_id": "ou_bot", "app_name": "bot"}})
                } else if method == "GET" {
                    serde_json::json!({"code": 0, "data": {"items": [{
                        "msg_type": "text",
                        "body": {"content": serde_json::json!({"text": quoted}).to_string()},
                        "sender": {"id": "ou_bot"}
                    }]}})
                } else {
                    sent += 1;
                    serde_json::json!({"code": 0, "data": {
                        "message_id": format!("om_sent_{sent}"),
                        "reaction_id": format!("reaction_{sent}"),
                    }})
                };
                let _ = request.respond(tiny_http::Response::from_string(response.to_string()));
            }
        });
        Self {
            client: Arc::new(FeishuClient::with_test_base_connection_close(base)),
            seen,
            server,
            thread: Some(thread),
        }
    }

    /// 除换 token 之外的请求:(方法, 路径, 正文)。
    fn calls(&self) -> Vec<(String, String, String)> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|(_, url, _)| !url.contains("tenant_access_token"))
            .cloned()
            .collect()
    }
}

impl Drop for Feishu {
    fn drop(&mut self) {
        self.server.unblock();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// 一条 chat 的队列与 WAL,跑一次 hook 阶段。
struct Chat {
    tx: Sender<ThreadMsg>,
    rx: Receiver<ThreadMsg>,
    dir: tempfile::TempDir,
}

impl Chat {
    fn new() -> Self {
        let (tx, rx) = channel();
        Self {
            tx,
            rx,
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn wal(&self) -> InboxWal {
        InboxWal::new(self.dir.path().join("inbox"))
    }

    fn run(&self, agent: &Agent, fc: &Arc<FeishuClient>, task: &mut ChatTask) -> HookStage {
        run_before_prompt(
            agent,
            "scope",
            fc,
            task,
            "ou_x",
            "p2p",
            self.wal(),
            &self.rx,
            &self.tx,
            &super::super::cot_follower::CotFollowers::feishu(fc.clone()),
        )
    }
}

fn ran(agent: &Agent, file: &str) -> bool {
    agent.dir.join(file).exists()
}

#[test]
fn no_hook_or_no_match_leaves_the_message_alone_without_any_request() {
    let feishu = Feishu::start("");
    let (plain, _a) = crate::test_support::agent_dir("claude", "");
    let mut quoting = task("om_1", "你好");
    quoting.parent_id = Some("om_quoted".into());
    assert_eq!(
        Chat::new().run(&plain, &feishu.client, &mut quoting),
        HookStage::Continue
    );
    assert!(quoting.hook.inbound.is_none(), "没配 hook 不提前取引用");

    let (matching, _b) = agent(&[("touch ran", "matcher: '工单'")]);
    let mut other = task("om_2", "你好");
    assert_eq!(
        Chat::new().run(&matching, &feishu.client, &mut other),
        HookStage::Continue
    );
    assert!(!ran(&matching, "ran"));
    assert_eq!(other.text, "你好");
    assert!(feishu.calls().is_empty());
}

#[test]
fn hooks_run_in_order_and_each_sees_what_the_previous_one_left() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[
        (
            r#"cat > first.json; echo '{"decision":"replace","prompt":"第二版"}'"#,
            "",
        ),
        ("touch skipped", "matcher: 第一版"),
        (&format!("cat > last.json; {ALLOW}"), "matcher: 第二版"),
    ]);
    let mut task = task("om_1", "第一版");
    task.resources = vec![Resource {
        kind: "file".into(),
        file_key: "k".into(),
        name: "a.txt".into(),
    }];
    task.parent_id = Some("om_quoted".into());
    task.hook.inbound = Some(InboundContext {
        attachments: vec!["/tmp/a.txt".into()],
        quote: Some(HookQuote {
            message_id: "om_quoted".into(),
            text: Some("原文".into()),
            attachments: Vec::new(),
        }),
        ..Default::default()
    });
    assert_eq!(
        Chat::new().run(&agent, &feishu.client, &mut task),
        HookStage::Continue
    );
    let read = |file: &str| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(agent.dir.join(file)).unwrap()).unwrap()
    };
    let first = read("first.json");
    assert_eq!(first["prompt"], "第一版");
    assert_eq!(first["message_id"], "om_1");
    assert_eq!(first["chat_type"], "p2p");
    assert_eq!(first["sender"]["open_id"], "ou_x");
    assert_eq!(first["quote"]["text"], "原文");
    assert_eq!(first["attachments"], serde_json::json!(["/tmp/a.txt"]));
    let last = read("last.json");
    assert_eq!(last["prompt"], "第二版");
    assert!(last["quote"].is_null());
    assert_eq!(last["attachments"], serde_json::json!([]));
    assert!(!ran(&agent, "skipped"), "匹配的是当前正文,不是原文");
    assert_eq!(task.text, "第二版");
    assert!(task.parent_id.is_none() && task.resources.is_empty());
}

#[test]
fn a_reply_stops_the_chain_and_failures_follow_on_failure() {
    let feishu = Feishu::start("");
    let run = |hooks: &[(&str, &str)]| {
        let (agent, tmp) = agent(hooks);
        let stage = Chat::new().run(&agent, &feishu.client, &mut task("om_1", "你好"));
        (stage, ran(&agent, "next"), tmp)
    };
    let next = format!("touch next; {ALLOW}");
    let (stage, next_ran, _t) = run(&[
        (r#"echo '{"decision":"reply","text":"直接回"}'"#, ""),
        (&next, ""),
    ]);
    assert_eq!(stage, HookStage::Finish(HookEnd::Reply("直接回".into())));
    assert!(!next_ran);

    let (stage, next_ran, _t) = run(&[("exit 7", ""), (&next, "")]);
    assert_eq!(
        stage,
        HookStage::Finish(HookEnd::Blocked(HookFailure::Exit(Some(7))))
    );
    assert!(!next_ran);

    let (stage, next_ran, _t) = run(&[("exit 7", "on_failure: allow"), (&next, "")]);
    assert_eq!(stage, HookStage::Continue);
    assert!(next_ran, "放行后继续跑下一条");
}

/// 引用里的内容也会进模型,要一起匹配;取不到正文时判不了,按命中处理。
#[test]
fn the_matcher_also_covers_the_quoted_message() {
    let hook = |matcher: &str| -> BeforePromptHook {
        serde_yaml::from_str(&format!("command: x\nmatcher: '{matcher}'")).unwrap()
    };
    let quote = |text: Option<&str>| HookQuote {
        message_id: "om_q".into(),
        text: text.map(str::to_string),
        attachments: Vec::new(),
    };
    let hook = hook("工单");
    assert!(hook_matches(&hook, "看下工单", None));
    assert!(!hook_matches(&hook, "看下", None));
    assert!(hook_matches(&hook, "看下", Some(&quote(Some("工单 1")))));
    assert!(!hook_matches(&hook, "看下", Some(&quote(Some("别的")))));
    assert!(hook_matches(&hook, "看下", Some(&quote(None))));
}

#[test]
fn only_text_that_reaches_the_model_is_covered() {
    let (agent, _tmp) = crate::test_support::agent_dir("claude", "operate:\n  allow: [ou_x]\n");
    let reaches = |task: &ChatTask| reaches_model(&agent, task, "oc_x");
    assert!(reaches(&task("om_1", "你好")));
    assert!(reaches(&scheduled("sched-SCH-1-0", "巡检")));
    for (text, expected) in [
        ("/goal 修好构建", true),
        ("/没见过的命令 参数", true),
        ("/compact 保留接口约定", true),
        ("/compact", false),
        ("/context", false),
    ] {
        assert_eq!(reaches(&slash(text)), expected, "{text}");
    }
    let mut refused = slash("/goal 修好构建");
    refused.slash_admitted = false;
    assert!(!reaches(&refused), "没获准的命令不会执行");
    let mut elsewhere = slash("/goal 修好构建");
    elsewhere.is_group = true;
    elsewhere.addressed = false;
    assert!(!reaches(&elsewhere), "群里没 @ 本 bot 的命令会被静默丢弃");
}

/// summon 自己加的前后缀不给 hook 看,换正文时原样留着。
#[test]
fn replacing_a_scheduled_prompt_keeps_what_summon_wrapped_around_it() {
    let mut fire = scheduled("sched-SCH-1-0", "巡检一下");
    assert_eq!(fire.hook_prompt(), "巡检一下");
    let (before, after) = fire.text.split_once("巡检一下").unwrap();
    let (before, after) = (before.to_string(), after.to_string());
    assert!(!before.is_empty() && !after.is_empty());
    for prompt in ["换成更长的一段正文", "短"] {
        fire.replace_prompt(prompt);
        assert_eq!(fire.text, format!("{before}{prompt}{after}"));
        assert_eq!(fire.hook_prompt(), prompt);
    }
    assert_eq!(fire.kind, ChatTaskKind::ScheduledResult);
}

/// 换来的正文只当文本:命令变普通消息,以 `/` `!` 开头也不会被 CLI 执行。
#[test]
fn replaced_text_is_never_parsed_as_a_command() {
    let (agent, _tmp) = crate::test_support::agent_dir("claude", "");
    let mut goal = slash("/goal 修好构建");
    goal.replace_prompt("/quit");
    assert_eq!(goal.kind, ChatTaskKind::Conversation);
    assert!(!goal.slash_admitted);

    let mut shell = task("om_1", "你好");
    shell.replace_prompt("!ls");
    assert_eq!(
        bang_admission_for(&agent, &shell, "ou_x"),
        BangAdmission::NotApplicable
    );
    for text in ["!ls", " /quit"] {
        let mut prompt = text.to_string();
        guard_replaced_prompt(&shell, &mut prompt);
        assert!(prompt.ends_with(text) && !prompt.trim_start().starts_with(['/', '!']));
        assert!(summon_core::driver::bang_command(&prompt).is_none());
        let mut untouched = text.to_string();
        guard_replaced_prompt(&task("om_2", text), &mut untouched);
        assert_eq!(untouched, text, "没被换过的正文不动");
    }
}

/// 不带备注的 `/handoff` 只有 summon 写的指令,没有要看的;带了备注就只看备注。
#[test]
fn a_handoff_shows_the_hook_only_the_note() {
    use summon_core::handoff::{instruction, note_range, HandoffAfter};
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[(&format!("cat > seen.json; {ALLOW}"), "")]);
    for (note, expected) in [("", None), ("把 MR 合了", Some("把 MR 合了"))] {
        let after = HandoffAfter::NewSession;
        let text = instruction(after, note);
        let mut handoff = task("om_1", &text);
        handoff.hook = HookState::authored(note_range(&text, after, note).unwrap());
        let before = handoff.text.clone();
        Chat::new().run(&agent, &feishu.client, &mut handoff);
        assert_eq!(handoff.text, before);
        assert_eq!(ran(&agent, "seen.json"), expected.is_some());
        if let Some(expected) = expected {
            let seen: serde_json::Value =
                serde_json::from_slice(&std::fs::read(agent.dir.join("seen.json")).unwrap())
                    .unwrap();
            assert_eq!(seen["prompt"], expected);
        }
    }
}

/// 换掉的备注不会再随接手消息交出去;用户发来的空消息照样要过不带 matcher 的 hook。
#[test]
fn a_replaced_note_replaces_the_followup_and_an_empty_message_is_still_checked() {
    let mut handoff = task("om_1", "指令:原备注。");
    handoff.hook = HookState::authored("指令:".len().."指令:原备注".len());
    handoff.handoff = Some(summon_core::handoff::HandoffCommand {
        target: None,
        note: "原备注".into(),
    });
    handoff.replace_prompt("新备注");
    assert_eq!(handoff.text, "指令:新备注。");
    assert_eq!(handoff.handoff.unwrap().note, "新备注");

    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[("exit 1", "")]);
    assert_eq!(
        Chat::new().run(&agent, &feishu.client, &mut task("om_2", "")),
        HookStage::Finish(HookEnd::Blocked(HookFailure::Exit(Some(1))))
    );
}

/// chat 线程手上的配置要等这一轮结束才换;刚保存的 hook 仍要管住下一条消息,包括轮内追加的。
#[test]
fn a_hook_saved_moments_ago_already_covers_the_next_message() {
    let feishu = Feishu::start("");
    let (stale, _tmp) = crate::test_support::agent_dir("claude", "");
    let command = format!("touch ran; {ALLOW}");
    let manifest = std::fs::read_to_string(stale.manifest_path()).unwrap();
    std::fs::write(
        stale.manifest_path(),
        format!("{manifest}\n{}", hooks_yaml(&[(&command, "")])),
    )
    .unwrap();
    assert!(stale.before_prompt_hooks().is_empty());
    let mut followup = task("om_1", "你好");
    assert!(awaits_hook(
        &stale,
        &feishu.client,
        &mut followup,
        "ou_x",
        "p2p"
    ));
    assert_eq!(
        Chat::new().run(&stale, &feishu.client, &mut followup),
        HookStage::Continue
    );
    assert!(ran(&stale, "ran"));
}

/// 等 hook 时到达的打断立即生效,其余消息按原序留在队列里。
#[test]
fn an_interrupt_stops_the_hook_and_keeps_the_queue_in_order() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[("sleep 60", "")]);
    let chat = Chat::new();
    for id in ["om_a", "om_b"] {
        chat.tx
            .send(ThreadMsg::Task(Box::new(task(id, "后面的消息"))))
            .unwrap();
    }
    chat.tx.send(ThreadMsg::Interrupt).unwrap();
    let started = Instant::now();
    assert_eq!(
        chat.run(&agent, &feishu.client, &mut task("om_1", "你好")),
        HookStage::Finish(HookEnd::Interrupted)
    );
    assert!(started.elapsed() < Duration::from_secs(30));
    let left: Vec<String> = chat
        .rx
        .try_iter()
        .map(|message| match message {
            ThreadMsg::Task(task) => task.message_id,
            _ => "其它".into(),
        })
        .collect();
    assert_eq!(left, ["om_a", "om_b"]);
}

#[test]
fn a_message_recalled_while_the_hook_runs_goes_no_further() {
    let feishu = Feishu::start("");
    for command in ["sleep 60", r#"echo '{"decision":"reply","text":"晚了"}'"#] {
        let (agent, _tmp) = agent(&[(command, "")]);
        let chat = Chat::new();
        chat.wal().mark_recalled(&agent.name, "om_1");
        assert_eq!(
            chat.run(&agent, &feishu.client, &mut task("om_1", "你好")),
            HookStage::Recalled,
            "{command}"
        );
    }
}

/// 跑得久才外显:贴处理中表情、发一次配置里的提示,往下走之前撤掉表情。
#[test]
fn a_slow_hook_shows_progress_once_and_cleans_up() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[(&format!("sleep 4; {ALLOW}"), "status_message: 稍等")]);
    assert_eq!(
        Chat::new().run(&agent, &feishu.client, &mut task("om_1", "你好")),
        HookStage::Continue
    );
    let calls = feishu.calls();
    let count = |method: &str, path: &str| {
        calls
            .iter()
            .filter(|(m, url, _)| m == method && url.contains(path))
            .count()
    };
    assert_eq!(count("POST", "/om_1/reactions"), 1, "{calls:?}");
    assert_eq!(count("DELETE", "/om_1/reactions"), 1, "{calls:?}");
    assert_eq!(
        calls
            .iter()
            .filter(|(_, _, body)| body.contains("稍等"))
            .count(),
        1,
        "{calls:?}"
    );
}

fn finish(agent: &Agent, fc: &FeishuClient, task: &ChatTask, end: HookEnd) -> (TurnResult, usize) {
    let dir = tempfile::tempdir().unwrap();
    let outbox = OutboxStore::new(dir.path().join("outbox"));
    let result = finish_without_turn(agent, "scope", fc, &outbox, task, &end, "ou_x", "p2p");
    let queued = std::fs::read_dir(dir.path().join("outbox")).map_or(0, |entries| entries.count());
    (result, queued)
}

/// hook 直接发出的回复没经过模型:再被引用时要给全文,不能当成 agent 自己说过的话。
#[test]
fn a_hook_reply_is_quoted_in_full_later() {
    let text = "这是一段由 hook 直接发回来的内容,模型从来没有见过它,所以引用时必须带上完整的正文";
    let feishu = Feishu::start(text);
    let (agent, _tmp) = agent(&[(ALLOW, "")]);
    let (result, queued) = finish(
        &agent,
        &feishu.client,
        &task("om_1", "你好"),
        HookEnd::Reply(text.into()),
    );
    assert_eq!((result, queued), (TurnResult::Done, 0));
    let sent = feishu
        .calls()
        .into_iter()
        .find(|(_, _, body)| body.contains(text))
        .expect("回复应发出");
    assert!(sent.1.contains("/om_1/reply"), "回到原消息:{}", sent.1);

    let (note, quote) = fetch_quote_note(&agent, &feishu.client, "om_sent_1");
    assert!(note.contains(text), "{note}");
    assert_eq!(quote.unwrap().text.as_deref(), Some(text));
    let (note, quote) = fetch_quote_note(&agent, &feishu.client, "om_from_model");
    assert!(!note.contains(text), "agent 自己说过的仍只给指代:{note}");
    assert_eq!(
        quote.unwrap().text.as_deref(),
        Some(text),
        "hook 拿到的是全文"
    );
}

#[test]
fn a_blocked_message_says_why_and_an_undelivered_notice_is_queued() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[(ALLOW, "")]);
    let blocked = || HookEnd::Blocked(HookFailure::Exit(Some(3)));
    let (result, queued) = finish(&agent, &feishu.client, &task("om_1", "你好"), blocked());
    assert_eq!((result, queued), (TurnResult::Failed, 0));
    let (result, _) = finish(
        &agent,
        &feishu.client,
        &scheduled("sched-SCH-7-0", "巡检"),
        blocked(),
    );
    assert_eq!(result, TurnResult::Failed);
    let bodies: Vec<String> = feishu
        .calls()
        .into_iter()
        .map(|(_, _, body)| body)
        .collect();
    assert!(bodies.iter().any(|body| body.contains("退出码 3")));
    assert!(
        bodies.iter().any(|body| body.contains("SCH-7")),
        "定时任务要说是哪一条"
    );
    assert!(read_replies(&agent).is_empty(), "拦截说明不是 hook 的回复");

    let unreachable = FeishuClient::with_test_base_connection_close("http://127.0.0.1:1".into());
    let (result, queued) = finish(
        &agent,
        &unreachable,
        &task("om_2", "你好"),
        HookEnd::Reply("补发".into()),
    );
    assert_eq!((result, queued), (TurnResult::Done, 1));
}

/// 一张卡装不下的回复分段发出,每一段再被引用时都算 hook 的回复。
#[test]
fn a_long_reply_is_split_across_messages() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[(ALLOW, "")]);
    let (result, queued) = finish(
        &agent,
        &feishu.client,
        &task("om_1", "你好"),
        HookEnd::Reply("很长的一段回复\n".repeat(3000)),
    );
    assert_eq!((result, queued), (TurnResult::Done, 0));
    let sent = feishu
        .calls()
        .iter()
        .filter(|(_, url, _)| url.contains("/om_1/reply"))
        .count();
    assert!(sent > 1);
    assert_eq!(read_replies(&agent).len(), sent);
}

/// 从恢复卡重来的消息换了内部 id;命令看到的仍是原来那条,才能据此去重。
#[test]
fn a_replayed_message_keeps_its_original_id_for_the_command() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[(&format!("cat > seen.json; {ALLOW}"), "")]);
    let mut replayed = task("replay-1", "你好");
    replayed.anchor_message_id = Some("om_original".into());
    Chat::new().run(&agent, &feishu.client, &mut replayed);
    let seen: serde_json::Value =
        serde_json::from_slice(&std::fs::read(agent.dir.join("seen.json")).unwrap()).unwrap();
    assert_eq!(seen["message_id"], "om_original");
}

#[test]
fn only_the_most_recent_hook_replies_are_remembered() {
    let (agent, _tmp) = agent(&[(ALLOW, "")]);
    for index in 0..REMEMBERED_REPLIES + 2 {
        remember_reply(&agent, &format!("om_{index}"));
    }
    assert!(!is_hook_reply(&agent, "om_1"));
    assert!(is_hook_reply(&agent, "om_2"));
    assert_eq!(read_replies(&agent).len(), REMEMBERED_REPLIES);
}

/// 轮内追加:要过 hook 的那条留在队列里排下一轮,别的照旧并进当前轮。
#[test]
fn a_followup_the_hook_wants_is_not_merged_into_the_running_turn() {
    let feishu = Feishu::start("");
    let (agent, _tmp) = agent(&[(ALLOW, "matcher: 工单")]);
    let chat = Chat::new();
    let wal = chat.wal();
    for (id, text) in [("om_a", "顺便看下日志"), ("om_b", "处理工单 1")] {
        wal.append(
            "test",
            "scope",
            &Inbound {
                anchor_message_id: None,
                chat_id: "oc_1".into(),
                chat_type: Some("p2p".into()),
                text: text.into(),
                sender: "ou_x".into(),
                sender_union_id: String::new(),
                sender_type: String::new(),
                message_id: id.into(),
                parent_id: None,
                thread_id: None,
                root_id: None,
                mentions: Vec::new(),
                resources: Vec::new(),
                create_time_ms: 1,
                replayed: false,
                reattach: false,
            },
        )
        .unwrap();
        chat.tx
            .send(ThreadMsg::Task(Box::new(task(id, text))))
            .unwrap();
    }
    let context = FollowupCtx {
        rx: &chat.rx,
        requeue: chat.tx.clone(),
        steer_transcript: true,
        steer_rpc: false,
        steer_cli_session: false,
        wal,
        agent_name: "test".into(),
        delivery_scope: "scope".into(),
        requester_open_id: "ou_x".into(),
        requester_union_id: String::new(),
        session_end_evidence: None,
        handoff_turn: false,
        event_turn: false,
        compose: &|_, body| body.to_string(),
        awaits_hook: &|task| awaits_hook(&agent, &feishu.client, task, "ou_x", "p2p"),
        reinjection_awaits_hook: &|| false,
    };
    let Some(crate::capture::TurnInterrupt::Steer(steered)) =
        poll_transcript_steer(&context, "test", None)
    else {
        panic!("没命中的那条应并进当前轮");
    };
    assert_eq!(steered.message_ids, ["om_a"]);
    let left: Vec<_> = chat.rx.try_iter().collect();
    let [ThreadMsg::Task(left)] = left.as_slice() else {
        panic!("只该留下一条");
    };
    assert_eq!(left.message_id, "om_b");
    assert!(left.hook.required, "结论留在任务上,不必每个轮询拍重判");
}

/// 结构守护:hook 在写「已开跑」之前执行;接管失败要重投原文时先问有没有 hook 要看。
#[test]
fn the_chat_loop_runs_hooks_before_the_durable_start() {
    let source = include_str!("../chat_thread.rs");
    let body = &source[source.find("pub(super) fn chat_thread_run(").unwrap()..];
    let fresh = body.find("fresh_context_reset(").unwrap();
    let hook = body.find("run_before_prompt(").unwrap();
    let start = body.find(concat!("run_after_durable_start", "(")).unwrap();
    assert!(fresh < hook && hook < start);
    let gate = source.find("(f.reinjection_awaits_hook)()").unwrap();
    assert!(
        source[gate..].contains("let reinjection = followup.map("),
        "判断要在重投之前"
    );
}

const LOOP_CASE: &str = "SUMMON_TEST_BEFORE_PROMPT_LOOP";

/// 主循环用的是 HOME 下的入站 WAL,停机标志又是进程级的:放进独立 HOME 的子进程里跑。
fn run_chat_loop_in_subprocess(case: &str) {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::daemon::before_prompt::tests::chat_loop_worker",
            "--nocapture",
        ])
        .env("HOME", home.path())
        .env(LOOP_CASE, case)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains(&format!("LOOP_OK:{case}")),
        "{case}\n{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn the_chat_loop_applies_every_decision_end_to_end() {
    run_chat_loop_in_subprocess("decisions");
}

#[test]
fn a_shutdown_during_the_hook_leaves_the_message_for_the_next_daemon() {
    run_chat_loop_in_subprocess("shutdown");
}

/// 子进程里的那一半:真实的 chat 主循环 + 真实入站 WAL + 假 ACP 模型 + 假飞书。
#[test]
fn chat_loop_worker() {
    let Ok(case) = std::env::var(LOOP_CASE) else {
        return;
    };
    let _guard = crate::test_support::process_test_guard();
    let (mut agent, tmp) = crate::test_support::agent_dir("cursor", "");
    let model = crate::test_support::write_fake_acp_server(
        tmp.path(),
        r#"
    *'session/new'*) printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"sessionId":"sess-hook"}}' ;;
    *'session/prompt'*) printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-hook","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"模型的回答"}}}}';
        printf '%s\n' '{"jsonrpc":"2.0","id":'"$id"',"result":{"stopReason":"end_turn"}}' ;;
"#,
    );
    crate::test_support::write_test_executable(
        &agent.dir.join("gate.sh"),
        r#"#!/bin/sh
input=$(cat)
case "$input" in
  *需要改写*) echo '{"decision":"replace","prompt":"改写后的正文"}' ;;
  *直接回答*) echo '{"decision":"reply","text":"hook 的回答"}' ;;
  *会出错*) exit 3 ;;
  *等很久*) touch waiting; sleep 300 ;;
  *) echo '{"decision":"allow"}' ;;
esac
"#,
    );
    let manifest = serde_yaml::to_string(&serde_json::json!({
        "name": agent.name,
        "runtime": {"cli": "cursor", "cli_cmd": model, "working_dir": tmp.path()},
        "hooks": {"before_prompt": [{
            "command": "./gate.sh",
            // 停机那一例里,后一条消息没有 hook 要看。
            "matcher": if case == "shutdown" { "等很久" } else { "" },
        }]},
    }))
    .unwrap();
    std::fs::write(agent.manifest_path(), &manifest).unwrap();
    let dir = agent.dir.clone();
    agent = serde_yaml::from_str(&manifest).unwrap();
    agent.dir = dir;

    let feishu = Feishu::start("");
    let wal = InboxWal::new(run_dir().join("inbox"));
    let (tx, rx) = channel();
    let texts: &[&str] = match case.as_str() {
        "decisions" => &[
            "普通消息",
            "需要改写的原文",
            "直接回答我",
            "会出错的消息",
            "/handoff 直接回答我",
        ],
        "shutdown" => &["要等很久", "后面的消息"],
        other => panic!("{other}"),
    };
    for (index, text) in texts.iter().enumerate() {
        let mut task = task(&format!("om_loop_{index}"), text);
        if let Some(note) = text.strip_prefix("/handoff ") {
            let after = summon_core::handoff::HandoffAfter::NewSession;
            task.text = summon_core::handoff::instruction(after, note);
            task.hook = HookState::authored(
                summon_core::handoff::note_range(&task.text, after, note).unwrap(),
            );
            task.handoff = Some(summon_core::handoff::HandoffCommand {
                target: None,
                note: note.into(),
            });
        }
        wal.append(
            &agent.name,
            "scope",
            &Inbound {
                anchor_message_id: None,
                chat_id: "ou_x".into(),
                chat_type: Some("p2p".into()),
                text: task.text.clone(),
                sender: task.who_id.clone(),
                sender_union_id: String::new(),
                sender_type: "user".into(),
                message_id: task.message_id.clone(),
                parent_id: None,
                thread_id: None,
                root_id: None,
                mentions: Vec::new(),
                resources: Vec::new(),
                create_time_ms: 1_000,
                replayed: false,
                reattach: false,
            },
        )
        .unwrap();
        tx.send(ThreadMsg::Task(Box::new(task))).unwrap();
    }
    tx.send(ThreadMsg::SilentExit).unwrap();

    let stopper = (case == "shutdown").then(|| {
        let waiting = agent.dir.join("waiting");
        thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_secs(20);
            while !waiting.exists() {
                assert!(Instant::now() < deadline, "hook 没跑起来");
                thread::sleep(Duration::from_millis(20));
            }
            let started = Instant::now();
            prompt_hook::stop_all(Duration::from_secs(10));
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "停机没等到 hook 收手"
            );
        })
    });
    let core = Arc::new(crate::runtime::core::Core::new(
        HashMap::new(),
        HashMap::new(),
        vec![agent.clone()],
    ));
    let (dispatch_tx, _dispatch_rx) = channel();
    let session = format!("soul-test-{}", chat_tag("p2p", "ou_x"));
    let _ = chat_thread_run(
        &agent,
        "scope",
        &session,
        1,
        1,
        &feishu.client,
        &FeishuEpochIdentity::capture(&agent),
        &rx,
        &tx,
        "ou_x",
        "p2p",
        &dispatch_tx,
        &core,
        &crate::capture::rpc_pool::shared_inflight_for_tests(),
        &Default::default(),
        &Default::default(),
        &super::super::cot_follower::CotFollowers::feishu(feishu.client.clone()),
        &mut false,
        &mut ChatOverrides::default(),
        None,
    );
    if let Some(stopper) = stopper {
        stopper.join().unwrap();
    }
    crate::capture::rpc_pool::evict_shared(&agent.name, &chat_tag("p2p", "ou_x"));

    let model_log = std::fs::read_to_string(crate::test_support::fake_rpc_server_log(tmp.path()))
        .unwrap_or_default();
    let prompts: Vec<&str> = model_log
        .lines()
        .filter(|line| line.contains("session/prompt"))
        .collect();
    let pending = wal.scan_pending_strict().unwrap();
    if case == "shutdown" {
        assert!(prompts.is_empty(), "没等到裁决的消息不能进模型");
        assert_eq!(pending.len(), 2, "后面那条不能越过它先跑,一起留给下一代");
        assert!(
            pending.iter().all(|record| !record.started),
            "没标记开跑,下一代才会自动重来"
        );
    } else {
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        assert!(prompts[0].contains("普通消息"));
        assert!(prompts[1].contains("改写后的正文") && !prompts[1].contains("需要改写的原文"));
        for text in ["直接回答我", "会出错的消息"] {
            assert!(!model_log.contains(text), "{text} 不该进模型");
        }
        assert!(pending.is_empty(), "都已销账");
        let bodies: Vec<String> = feishu
            .calls()
            .into_iter()
            .map(|(_, _, body)| body)
            .collect();
        for text in ["模型的回答", "hook 的回答", "退出码 3"] {
            assert!(bodies.iter().any(|body| body.contains(text)), "{text}");
        }
        assert!(
            !bodies.iter().any(|body| body.contains("交接没写成")),
            "hook 已经答掉的交接不再报一次失败"
        );
    }
    println!("LOOP_OK:{case}");
}
