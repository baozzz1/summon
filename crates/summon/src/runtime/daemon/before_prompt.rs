//! chat 线程里的 `before_prompt` 阶段:一条消息要交给模型之前,先跑 agent.yaml 里配的命令。
//!
//! **它在入站 WAL 标记「已开跑」之前执行。** 已开跑的 claude 消息在重启后不会自动重投,只会退成一张
//! 人工恢复卡;hook 可能要跑很久,放在标记之后,期间重启就等于把消息丢给用户手点。放在之前,重启
//! 后这条消息原样重来、hook 重跑一次,命令按 `message_id` 去重。
//!
//! 覆盖面按「这段文字会不会交给模型」判,不按消息类型列:普通消息、定时与事件任务、会开一轮的
//! 斜杠命令、shell 直通、轮内追加、重启后的重投,全部经过这里。

use super::*;
use crate::frontend::outbound::send_markdown_archived_id;
use crate::runtime::prompt_hook::{
    self, Decision, HookFailure, HookInput, HookQuote, HookRun, HookSender,
};
use summon_core::config::hooks::{BeforePromptHook, OnFailure};
use summon_core::driver::slash_pool::RpcGoalCommand;
use summon_core::driver::BangAdmission;

/// 跑过这么久还没出结果,就贴处理中表情、发配置里的提示。
const SLOW_AFTER: Duration = Duration::from_secs(3);
/// 等待期间多久看一次本 chat 的队列(打断、退出)与撤回标记。
const WATCH_EVERY: Duration = Duration::from_millis(200);
/// 每个 agent 记住最近多少条由 hook 直接发出的回复。
const REMEMBERED_REPLIES: usize = 200;

/// 一条任务在这个阶段的状态,跟着 `ChatTask` 走。
#[derive(Default)]
pub(super) struct HookState {
    /// 已取回的引用与附件。hook 要先看它们,后面组装 prompt 直接用这一份,不重复下载。
    pub(super) inbound: Option<InboundContext>,
    /// 已判定有 hook 要看。被退回队列的消息每个轮询拍都会再经过一次判定,不能每拍都联网。
    pub(super) required: bool,
    /// 正文已被 hook 换掉。
    pub(super) replaced: bool,
    /// `text` 里由人写的那一段。summon 自己加的前后缀不给 hook 看,换正文时也留着;`None` = 全部。
    authored: Option<std::ops::Range<usize>>,
}

impl HookState {
    pub(super) fn authored(range: std::ops::Range<usize>) -> Self {
        Self {
            authored: Some(range),
            ..Self::default()
        }
    }
}

/// 正处在 hook 阶段的会话:(agent, 会话标签)。这时还没有「正在跑的轮」记录,空闲扫描据它知道
/// 会话并不空闲。
static RUNNING: std::sync::Mutex<std::collections::BTreeSet<(String, String)>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

fn running() -> std::sync::MutexGuard<'static, std::collections::BTreeSet<(String, String)>> {
    RUNNING
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// 登记一个会话进入 hook 阶段,析构时注销。
pub(super) struct Running((String, String));

impl Running {
    pub(super) fn enter(agent: &str, tag: &str) -> Self {
        let key = (agent.to_string(), tag.to_string());
        running().insert(key.clone());
        Self(key)
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        running().remove(&self.0);
    }
}

pub(super) fn is_running(agent: &str, tag: &str) -> bool {
    running().contains(&(agent.to_string(), tag.to_string()))
}

impl ChatTask {
    /// 给 hook 看的正文。
    fn hook_prompt(&self) -> &str {
        match &self.hook.authored {
            Some(range) => &self.text[range.clone()],
            None => &self.text,
        }
    }

    /// 用 hook 给的内容换掉正文、引用和附件。之后它只是普通文本,不再按命令解析。
    fn replace_prompt(&mut self, prompt: &str) {
        match &mut self.hook.authored {
            Some(range) => {
                self.text.replace_range(range.clone(), prompt);
                range.end = range.start + prompt.len();
            }
            None => self.text = prompt.to_string(),
        }
        // 接手消息会再带上这份备注,不能把换掉的原文交过去。
        if let Some(handoff) = &mut self.handoff {
            handoff.note = prompt.to_string();
        }
        self.parent_id = None;
        self.resources.clear();
        self.hook.inbound = Some(InboundContext::default());
        self.hook.replaced = true;
        if self.kind.uses_provider_slash_syntax() {
            self.kind = ChatTaskKind::Conversation;
            self.slash_admitted = false;
        }
    }
}

/// 不带信封的正文(事件任务、自定义模板)被换成以 `/` 或 `!` 开头的内容时,CLI 会当命令执行。
/// 前面加一行,让它停在普通文本。
pub(super) fn guard_replaced_prompt(task: &ChatTask, prompt: &mut String) {
    if task.hook.replaced && prompt.trim_start().starts_with(['/', '!']) {
        prompt.insert_str(0, summon_i18n::text!("hooks.replaced_lead"));
    }
}

/// 这个阶段之后,本条消息往哪走。
#[derive(Debug, PartialEq, Eq)]
pub(super) enum HookStage {
    /// 照常开跑;`task` 可能已被就地改写。
    Continue,
    /// 不交给模型,按 [`HookEnd`] 收尾。
    Finish(HookEnd),
    /// 等待期间被用户撤回。
    Recalled,
    /// daemon 正在停机:不开跑,留给下一代重投。
    Leave,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum HookEnd {
    Reply(String),
    Blocked(HookFailure),
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HookStop {
    Interrupted,
    Recalled,
    Shutdown,
}

/// 这条消息的文字会不会交给模型。会被静默丢弃或拒绝的消息、只在 summon 本地生效的命令不算。
fn reaches_model(agent: &Agent, task: &ChatTask, chat_id: &str) -> bool {
    // 正文全是 summon 写的(不带备注的 `/handoff`),也没有引用和附件:没有要看的内容。用户发来的
    // 空消息不在此列。
    if task
        .hook
        .authored
        .as_ref()
        .is_some_and(|range| range.is_empty())
        && task.parent_id.is_none()
        && task.resources.is_empty()
    {
        return false;
    }
    if task.kind.uses_provider_slash_syntax() && task.is_group && !task.addressed {
        return false;
    }
    if task.kind != ChatTaskKind::SlashCommand {
        return bang_admission_for(agent, task, chat_id) != BangAdmission::Denied;
    }
    if !slash_was_admitted_by_dispatcher(task) {
        return false;
    }
    match slash_command_plan(task.kind, agent, &task.messaging, &task.text) {
        SlashPlan::Passthrough { entry, line } => match entry.class_for_line(&line) {
            SlashClass::Turn => true,
            // `/compact <指令>` 的参数是给模型的压缩要求,裸 `/compact` 没有用户文字。
            SlashClass::Slow => line.trim() != entry.name,
            SlashClass::Print | SlashClass::Panel => false,
        },
        // 未知命令事前不知道会不会开一轮,按会开处理。
        SlashPlan::Generic { .. } => true,
        SlashPlan::Rpc(RpcSlashCommand::Goal(RpcGoalCommand::Set(_))) => true,
        _ => false,
    }
}

/// 引用正文没取到时判不了匹配,按命中处理。
fn hook_matches(hook: &BeforePromptHook, prompt: &str, quote: Option<&HookQuote>) -> bool {
    let Some(matcher) = &hook.matcher else {
        return true;
    };
    matcher.is_match(prompt)
        || quote.is_some_and(|quote| match &quote.text {
            Some(text) => matcher.is_match(text),
            None => true,
        })
}

/// 遥控中的群把消息打进 cmux 窗口,那里跑不了 hook。跑不了就是失败,同样按 `on_failure` 处理。
pub(super) fn blocks_remote(agent: &Agent, prompt: &str) -> bool {
    agent
        .before_prompt_hooks()
        .iter()
        .any(|hook| hook.on_failure == OnFailure::Block && hook_matches(hook, prompt, None))
}

/// 换上盘上当前的 hook。chat 线程要等手上这一轮结束才换上新配置,而 hook 保存后就该管住下一条
/// 消息。读不出时沿用手上这份;名字等身份字段在 daemon 运行期间不能变,不跟着换。
fn latest(agent: &Agent) -> Agent {
    let mut agent = agent.clone();
    if let Some(fresh) = agent.reread() {
        agent.hooks = fresh.hooks;
    }
    agent
}

/// 有没有 hook 要先看这条消息。引用没取过就取一次,会联网。
pub(super) fn needs_hook(
    agent: &Agent,
    fc: &FeishuClient,
    task: &ChatTask,
    chat_id: &str,
    chat_type: &str,
) -> bool {
    any_hook_matches(&latest(agent), fc, task, chat_id, chat_type)
}

fn any_hook_matches(
    agent: &Agent,
    fc: &FeishuClient,
    task: &ChatTask,
    chat_id: &str,
    chat_type: &str,
) -> bool {
    if agent.before_prompt_hooks().is_empty() || !reaches_model(agent, task, chat_id) {
        return false;
    }
    let context = fetch_inbound_context(agent, fc, task, chat_id, chat_type);
    agent
        .before_prompt_hooks()
        .iter()
        .any(|hook| hook_matches(hook, task.hook_prompt(), context.quote.as_ref()))
}

/// 同上,给轮内追加用:命中的消息不并进正在跑的那一轮。
pub(super) fn awaits_hook(
    agent: &Agent,
    fc: &FeishuClient,
    task: &mut ChatTask,
    chat_id: &str,
    chat_type: &str,
) -> bool {
    task.hook.required || require_hook(&latest(agent), fc, task, chat_id, chat_type)
}

/// 取回的引用与附件和「要看」的结论都留在 `task` 上。
fn require_hook(
    agent: &Agent,
    fc: &FeishuClient,
    task: &mut ChatTask,
    chat_id: &str,
    chat_type: &str,
) -> bool {
    if task.hook.required {
        return true;
    }
    if agent.before_prompt_hooks().is_empty() || !reaches_model(agent, task, chat_id) {
        return false;
    }
    if task.hook.inbound.is_none() {
        task.hook.inbound = Some(fetch_inbound_context(agent, fc, task, chat_id, chat_type));
    }
    task.hook.required = any_hook_matches(agent, fc, task, chat_id, chat_type);
    task.hook.required
}

/// 开跑前的整个阶段。没配 hook 或都不命中时立即返回 `Continue`,不改动 `task` 的内容。
#[allow(clippy::too_many_arguments)] // 一条消息的身份与本 chat 的队列两组入参,合并只是多一层间接
pub(super) fn run_before_prompt(
    agent: &Agent,
    delivery_scope: &str,
    fc: &Arc<FeishuClient>,
    task: &mut ChatTask,
    chat_id: &str,
    chat_type: &str,
    wal: crate::runtime::inbox_wal::InboxWal,
    rx: &Receiver<ThreadMsg>,
    requeue: &Sender<ThreadMsg>,
    cot_followers: &super::cot_follower::CotFollowers,
) -> HookStage {
    // 接管轮不注入新 prompt,上一代已经跑过 hook;它万一要重投,在重投点另判(见 `FollowupCtx`)。
    if task.reattach {
        return HookStage::Continue;
    }
    let agent = &latest(agent);
    if !require_hook(agent, fc, task, chat_id, chat_type) {
        return HookStage::Continue;
    }
    if prompt_hook::stopping() {
        return HookStage::Leave;
    }
    let _running = Running::enter(&agent.name, &chat_tag(chat_type, chat_id));
    let who = resolve_task_who(fc, chat_id, task);
    // 队列的看法与轮内完全一致(打断、退出、`/new`、撤回),只是不接受追加。
    let queue = FollowupCtx {
        rx,
        requeue: requeue.clone(),
        steer_transcript: false,
        steer_rpc: false,
        steer_cli_session: false,
        wal,
        agent_name: agent.name.clone(),
        delivery_scope: delivery_scope.to_string(),
        requester_open_id: task.who_id.clone(),
        requester_union_id: task.who_union_id.clone(),
        session_end_evidence: None,
        handoff_turn: false,
        event_turn: false,
        compose: &|_, body| body.to_string(),
        awaits_hook: &|_| false,
        reinjection_awaits_hook: &|| false,
    };
    let notify = SlowNotice {
        agent,
        fc,
        chat_id,
        chat_type,
        anchor: task.feishu_anchor().map(str::to_string),
        reply_target: turn_reply_target(task).map(|(id, thread)| (id.to_string(), thread)),
        reaction: task.messaging.working_reaction.clone(),
        silent: task.kind == ChatTaskKind::ScheduledResult,
    };
    let message_id = task.message_id.clone();
    let mut working: Option<String> = None;
    let mut notified: Option<usize> = None;
    let mut watched = Instant::now();
    let stage = run_hooks(
        agent,
        task,
        &who,
        (chat_id, chat_type),
        &mut |index, hook, waited| {
            if prompt_hook::stopping() {
                return Some(HookStop::Shutdown);
            }
            if waited >= SLOW_AFTER && notified != Some(index) {
                notified = Some(index);
                notify.show(hook, &mut working);
            }
            if watched.elapsed() < WATCH_EVERY {
                return None;
            }
            watched = Instant::now();
            if queue.wal.is_recalled(&queue.agent_name, &message_id) {
                return Some(HookStop::Recalled);
            }
            poll_transcript_steer(&queue, &queue.agent_name, Some(cot_followers))
                .map(|_| HookStop::Interrupted)
        },
    );
    if let Some(reaction) = working {
        let _ = unreact_task(fc, task, &reaction);
    }
    // 命令返回与撤回可能前后脚:撤回的消息不再开跑,也不再替它发回复。
    if stage != HookStage::Leave && queue.wal.is_recalled(&agent.name, &message_id) {
        return HookStage::Recalled;
    }
    stage
}

/// 逐条跑命中的 hook。前一条换掉的内容就是后一条看到的内容。
fn run_hooks(
    agent: &Agent,
    task: &mut ChatTask,
    who: &str,
    (chat_id, chat_type): (&str, &str),
    tick: &mut dyn FnMut(usize, &BeforePromptHook, Duration) -> Option<HookStop>,
) -> HookStage {
    let origin = ledger_origin(task);
    // 恢复卡重放的消息带合成 id;给命令去重用的必须是原来那条。
    let message_id = task.feishu_anchor().unwrap_or(&task.message_id).to_string();
    let stderr_file = agent
        .state_dir()
        .join("hooks")
        .join(format!("{}.stderr", chat_tag(chat_type, chat_id)));
    for (index, hook) in agent.before_prompt_hooks().iter().enumerate() {
        let context = task.hook.inbound.clone().unwrap_or_default();
        if !hook_matches(hook, task.hook_prompt(), context.quote.as_ref()) {
            continue;
        }
        let input = HookInput {
            hook_event_name: "before_prompt",
            agent: agent.name.clone(),
            chat_id: chat_id.to_string(),
            chat_type: chat_type.to_string(),
            message_id: message_id.clone(),
            sender: HookSender {
                name: who.to_string(),
                open_id: task.who_id.clone(),
                is_bot: task.sender_is_bot,
            },
            origin,
            prompt: task.hook_prompt().to_string(),
            quote: context.quote,
            attachments: context.attachments,
        };
        let started = Instant::now();
        let run = prompt_hook::run(hook, &input, &agent.dir, &stderr_file, |waited| {
            tick(index, hook, waited)
        });
        // 只记裁决的种类:正文与命令输出都不进日志。
        let outcome = match &run {
            HookRun::Decided(Decision::Allow) => "allow".to_string(),
            HookRun::Decided(Decision::Replace { .. }) => "replace".to_string(),
            HookRun::Decided(Decision::Reply { .. }) => "reply".to_string(),
            HookRun::Failed(failure) => format!("{failure:?}"),
            HookRun::Stopped(stop) => format!("{stop:?}"),
        };
        log(&summon_i18n::format!(
            "hooks.log.run",
            agent = agent.name,
            message = task.message_id,
            index = index + 1,
            outcome = outcome,
            millis = started.elapsed().as_millis()
        ));
        match run {
            HookRun::Decided(Decision::Allow) => {}
            HookRun::Decided(Decision::Replace { prompt }) => task.replace_prompt(&prompt),
            HookRun::Decided(Decision::Reply { text }) => {
                return HookStage::Finish(HookEnd::Reply(text));
            }
            HookRun::Failed(failure) => match hook.on_failure {
                OnFailure::Allow => {}
                OnFailure::Block => return HookStage::Finish(HookEnd::Blocked(failure)),
            },
            HookRun::Stopped(HookStop::Interrupted) => {
                return HookStage::Finish(HookEnd::Interrupted);
            }
            HookRun::Stopped(HookStop::Recalled) => return HookStage::Recalled,
            HookRun::Stopped(HookStop::Shutdown) => return HookStage::Leave,
        }
    }
    HookStage::Continue
}

/// hook 跑得久时的外显。
struct SlowNotice<'a> {
    agent: &'a Agent,
    fc: &'a FeishuClient,
    chat_id: &'a str,
    chat_type: &'a str,
    anchor: Option<String>,
    reply_target: Option<(String, bool)>,
    reaction: String,
    /// 仅结果的定时任务不展示过程。
    silent: bool,
}

impl SlowNotice<'_> {
    fn show(&self, hook: &BeforePromptHook, working: &mut Option<String>) {
        if working.is_none() {
            *working = self
                .anchor
                .as_deref()
                .and_then(|anchor| self.fc.react(anchor, &self.reaction).ok());
        }
        let Some(message) = hook.status_message.as_deref().filter(|_| !self.silent) else {
            return;
        };
        if let Err(error) = send_markdown_archived_replying(
            self.fc,
            &self.agent.state_dir(),
            self.chat_type,
            self.chat_id,
            self.reply_target
                .as_ref()
                .map(|(id, thread)| (id.as_str(), *thread)),
            message,
        ) {
            log(&summon_i18n::format!(
                "hooks.log.notice_failed",
                agent = self.agent.name,
                error = error
            ));
        }
    }
}

/// 不经过模型的收尾:发回复或原因、贴表情。调用时消息已标记开跑,回复不会因重启再发一次。
#[allow(clippy::too_many_arguments)] // 会话、消息、结局与兜底队列各自独立
pub(super) fn finish_without_turn(
    agent: &Agent,
    delivery_scope: &str,
    fc: &FeishuClient,
    outbox: &crate::runtime::outbox_store::OutboxStore,
    task: &ChatTask,
    end: &HookEnd,
    chat_id: &str,
    chat_type: &str,
) -> TurnResult {
    let m = &task.messaging;
    let (text, reaction, result) = match end {
        HookEnd::Reply(text) => (
            Some(text.clone()),
            m.done_reaction.as_str(),
            TurnResult::Done,
        ),
        HookEnd::Blocked(failure) => (
            Some(blocked_notice(task, *failure)),
            error_reaction(m),
            TurnResult::Failed,
        ),
        // 定时与事件任务没有可贴表情的消息,要说一句哪条没跑成。
        HookEnd::Interrupted => (
            scheduled_interruption(task),
            m.interrupted_reaction.as_str(),
            TurnResult::Interrupted,
        ),
    };
    if let Some(text) = text {
        let frontend = record_frontend(agent, fc);
        let chat = ChatRef {
            thread_anchor: thread_anchor_for(task),
            chat_id,
            chat_type,
            agent_dir: &agent.state_dir(),
            agent_name: &agent.name,
            delivery_scope,
        };
        // 一张卡装不下就分段发。哪一段没发出去,从那一段起整体转补发队列,不会乱序。
        let segments = frontend.split_final_reply(&chat, &text);
        for (index, segment) in segments.iter().enumerate() {
            match send_markdown_archived_id(
                fc,
                chat.agent_dir,
                chat_type,
                chat_id,
                turn_reply_target(task),
                segment,
            ) {
                Ok(message_id) => {
                    if matches!(end, HookEnd::Reply(_)) {
                        remember_reply(agent, &message_id);
                    }
                }
                Err(error) => {
                    log(&summon_i18n::format!(
                        "hooks.log.reply_failed",
                        agent = agent.name,
                        message = task.message_id,
                        error = error
                    ));
                    enqueue_incomplete_turn_reply(
                        outbox,
                        frontend.as_ref(),
                        &chat,
                        &agent.name,
                        DeliveryReport {
                            any_sent: index > 0,
                            complete: false,
                        },
                        &segments[index..].concat(),
                        false,
                    );
                    break;
                }
            }
        }
    }
    let _ = react_task(fc, task, reaction);
    result
}

/// 没有原消息可回的任务要说清是哪一条。
fn blocked_notice(task: &ChatTask, failure: HookFailure) -> String {
    let reason = failure.reason();
    if !task.kind.is_scheduled() {
        return summon_i18n::format!("hooks.blocked", reason = reason);
    }
    let id = if super::subscriptions::is_event(&task.message_id) {
        task.message_id.as_str()
    } else {
        summon_core::schedule_id_of_fire(&task.message_id)
    };
    summon_i18n::format!("hooks.blocked_task", id = id, reason = reason)
}

fn replies_file(agent: &Agent) -> PathBuf {
    agent.state_dir().join("hooks").join("replies.json")
}

fn read_replies(agent: &Agent) -> Vec<String> {
    std::fs::read(replies_file(agent))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// 记下由 hook 直接发出的回复。它以本 bot 的身份发出,模型却没见过:用户再引用它时,不能按
/// 「自己说过的话」只给一句指代。落盘是因为引用可能发生在重启之后。
fn remember_reply(agent: &Agent, message_id: &str) {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    if message_id.is_empty() {
        return;
    }
    let _guard = LOCK.lock();
    let mut replies = read_replies(agent);
    replies.push(message_id.to_string());
    let excess = replies.len().saturating_sub(REMEMBERED_REPLIES);
    replies.drain(..excess);
    let path = replies_file(agent);
    let saved = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .map_err(anyhow::Error::from)
        .and_then(|()| Ok(serde_json::to_vec(&replies)?))
        .and_then(|bytes| crate::runtime::fsio::atomic_write(&path, &bytes));
    if let Err(error) = saved {
        log(&summon_i18n::format!(
            "hooks.log.remember_failed",
            agent = agent.name,
            error = error
        ));
    }
}

/// 这条消息是不是 hook 直接发出的回复。
pub(super) fn is_hook_reply(agent: &Agent, message_id: &str) -> bool {
    read_replies(agent).iter().any(|id| id == message_id)
}

#[cfg(test)]
mod tests;
