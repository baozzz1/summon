//! 群目录只对本 daemon 管理的 Bot 生效。跨应用查人和查群放在工作线程中，
//! 每份写入回到目标 dispatcher，和该 Bot 的单独 /cd 串行。
use super::*;
use crate::runtime::{core::Core, inbox_wal::InboxWal};
use std::collections::HashSet;
use std::sync::{LazyLock, Mutex};

pub(super) fn all_path(arg: &str) -> Option<&str> {
    let mut parts = arg.splitn(2, char::is_whitespace);
    (parts.next() == Some("--all")).then(|| parts.next().unwrap_or("").trim())
}

fn directory(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.chars().any(char::is_control) {
        return None;
    }
    let path = summon_core::work_dir::normalize_work_dir(&summon_core::registry::expand_tilde(raw));
    let dir = std::path::Path::new(&path);
    (dir.is_absolute() && dir.is_dir() && !path.chars().any(char::is_control)).then_some(path)
}

#[derive(Clone)]
pub(super) enum Reply {
    Group(Option<String>),
    Private,
}

#[derive(Clone)]
pub(super) struct Request {
    pub chat: String,
    pub kind: String,
    pub user: String,
    pub union: String,
    pub path: String,
    pub reply: Reply,
}

impl Request {
    fn allowed(&self, agent: &Agent, open: &str) -> bool {
        !self.chat.is_empty()
            && matches!(self.kind.as_str(), "group" | "topic_group")
            && !self.user.is_empty()
            && !self.union.is_empty()
            && !agent.is_steward()
            && agent.is_routable()
            && agent.can_operate(open, &self.union, true, OperateScope::Chat(&self.chat))
    }

    fn reply(&self, agent: &Agent, fc: &FeishuClient, text: &str) {
        let sent = match &self.reply {
            Reply::Group(anchor) => send_markdown_archived_anchored(
                fc,
                &agent.state_dir(),
                &self.kind,
                &self.chat,
                anchor.as_deref(),
                text,
            ),
            Reply::Private => {
                let note = summon_core::feishu::source_group_note(None, &self.chat);
                send_markdown_to_open_id_archived(
                    fc,
                    &agent.state_dir(),
                    &self.user,
                    "group_workdir",
                    &format!("{note}\n{text}"),
                )
            }
        };
        if sent.is_err() {
            log(summon_i18n::text!("group_cd.reply_failed"));
        }
    }
}

static ACTIVE: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);
struct Running(String);

impl Drop for Running {
    fn drop(&mut self) {
        ACTIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

pub(super) fn start(
    core: &Arc<Core>,
    agent: &Agent,
    fc: &Arc<FeishuClient>,
    epoch: &FeishuEpochIdentity,
    mut req: Request,
) {
    if !matches!(req.kind.as_str(), "group" | "topic_group") {
        return req.reply(agent, fc, summon_i18n::text!("group_cd.group_only"));
    }
    if !req.allowed(agent, &req.user) {
        return req.reply(agent, fc, summon_i18n::text!("group_cd.denied"));
    }
    let Some(dir) = directory(&req.path) else {
        return req.reply(agent, fc, summon_i18n::text!("group_cd.invalid"));
    };
    req.path = dir;
    if !ACTIVE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(req.chat.clone())
    {
        return req.reply(agent, fc, summon_i18n::text!("group_cd.busy"));
    }
    let running = Running(req.chat.clone());
    let request = Arc::new(req);
    let batch = Batch {
        request: request.clone(),
        source: agent.clone(),
        epoch: epoch.clone(),
    };
    let (router, client) = (core.clone(), fc.clone());
    let result = thread::Builder::new()
        .name("group-workdir".into())
        .spawn(move || {
            let _running = running;
            let result = run(&router, &client, &batch);
            if batch.current_source() {
                batch.request.reply(&batch.source, &client, &result);
            }
        });
    if result.is_err() {
        request.reply(agent, fc, summon_i18n::text!("group_cd.unavailable"));
    }
}

#[derive(Clone)]
struct Batch {
    request: Arc<Request>,
    source: Agent,
    epoch: FeishuEpochIdentity,
}

impl Batch {
    fn current_source(&self) -> bool {
        self.source.reread().is_some_and(|a| {
            a.name == self.source.name
                && self.epoch.matches_current(&a)
                && self.request.allowed(&a, &self.request.user)
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Outcome {
    Saved,
    Denied,
    Unavailable,
    Failed,
}

#[derive(Default)]
struct Report {
    saved: Vec<String>,
    denied: usize,
    unavailable: usize,
    failed: Vec<String>,
}

impl Report {
    fn record(&mut self, name: &str, outcome: Outcome) {
        match outcome {
            Outcome::Saved => self.saved.push(name.to_string()),
            Outcome::Denied => self.denied += 1,
            Outcome::Unavailable => self.unavailable += 1,
            Outcome::Failed => self.failed.push(name.to_string()),
        }
    }

    fn render(&self, private: bool) -> String {
        let (saved, denied, unavailable, failed) = (
            self.saved.len(),
            self.denied,
            self.unavailable,
            self.failed.len(),
        );
        let mut text = summon_i18n::format!("group_cd.summary");
        if private {
            for (list, label) in [
                (&self.saved, summon_i18n::text!("group_cd.saved")),
                (&self.failed, summon_i18n::text!("group_cd.failed")),
            ] {
                if !list.is_empty() {
                    let names = list
                        .iter()
                        .map(|name| summon_core::feishu::escape_lark_md(name))
                        .collect::<Vec<_>>()
                        .join(", ");
                    text.push_str(&format!("\n{label} {names}"));
                }
            }
        }
        text
    }
}

fn run(core: &Core, fc: &FeishuClient, batch: &Batch) -> String {
    let req = &batch.request;
    // 私信按钮可能来自旧卡，按目标群复核操作者现在仍是群成员。
    if !batch.current_source()
        || fc.prove_bot_in_chat(&req.chat).is_err()
        || (matches!(req.reply, Reply::Private)
            && fc.prove_user_in_chat(&req.chat, &req.user).is_err())
    {
        return summon_i18n::text!("group_cd.denied").into();
    }
    let mut targets = core.local_agent_identities();
    if !targets.iter().any(|t| {
        t.agent.name == batch.source.name && t.delivery_scope == batch.epoch.storage_scope().key
    }) {
        return summon_i18n::text!("group_cd.unavailable").into();
    }
    targets.sort_by_key(|t| (t.agent.name != batch.source.name, t.agent.name.clone()));
    let mut report = Report::default();
    for target in targets {
        let name = &target.agent.name;
        if target.agent.is_steward() || !target.agent.is_routable() {
            continue;
        }
        let open = if name == &batch.source.name {
            req.user.clone()
        } else {
            match target.client.bot_in_chat(&req.chat) {
                Ok(false) => continue,
                Err(_) => {
                    report.record(name, Outcome::Unavailable);
                    continue;
                }
                Ok(true) => {}
            }
            // open_id 仅在单个应用内有效。能用 union_id 判权时无需额外的通讯录查询。
            if req.allowed(&target.agent, "") {
                String::new()
            } else {
                match target.client.resolve_open_id_by_union(&req.union) {
                    Ok(id) => id,
                    Err(_) => {
                        report.record(name, Outcome::Unavailable);
                        continue;
                    }
                }
            }
        };
        let (tx, rx) = channel();
        let change = Change {
            batch: batch.clone(),
            name: name.clone(),
            scope: target.delivery_scope,
            open,
            deadline: Instant::now() + Duration::from_secs(10),
            reply: tx,
        };
        let result = if core.dispatch_to(name, DispatchMsg::GroupWorkdir(Box::new(change))) {
            rx.recv_timeout(Duration::from_secs(10))
                .unwrap_or(Outcome::Unavailable)
        } else {
            Outcome::Unavailable
        };
        report.record(name, result);
    }
    report.render(matches!(req.reply, Reply::Private))
}

pub(crate) struct Change {
    batch: Batch,
    name: String,
    scope: String,
    open: String,
    deadline: Instant,
    reply: Sender<Outcome>,
}

impl Change {
    pub(super) fn apply(
        self,
        agent: &Agent,
        epoch: &FeishuEpochIdentity,
        chats: &HashMap<String, ChatHandle>,
        bridge: &crate::bridge::store::BridgeStore,
        wal: &InboxWal,
        blocked: bool,
    ) {
        let result = self.commit(agent, epoch, chats, bridge, wal, blocked);
        let _ = self.reply.send(result);
    }

    fn commit(
        &self,
        agent: &Agent,
        epoch: &FeishuEpochIdentity,
        chats: &HashMap<String, ChatHandle>,
        bridge: &crate::bridge::store::BridgeStore,
        wal: &InboxWal,
        blocked: bool,
    ) -> Outcome {
        let req = &self.batch.request;
        let scope = &epoch.storage_scope().key;
        let Some(current) = agent.reread() else {
            return Outcome::Unavailable;
        };
        if blocked
            || &self.scope != scope
            || scope.is_empty()
            || self.name != agent.name
            || current.name != agent.name
            || !epoch.matches_current(&current)
            || !wal.agent_enabled(&current.name).unwrap_or(false)
            || !wal.agent_enabled(&self.batch.source.name).unwrap_or(false)
            || !self.batch.current_source()
            || !req.allowed(&current, &self.open)
        {
            return Outcome::Denied;
        }
        let key = summon_core::bridge::ScopedChatKey::new(scope.as_str(), &current.name, &req.chat);
        if !matches!(bridge_slot_message(bridge, &key), Ok(None))
            || crate::remote::inbound::remote_bound(&current, &req.chat)
        {
            return Outcome::Unavailable;
        }
        let live = chats.get(&req.chat);
        let session = live
            .map(|h| h.tmux_name.clone())
            .unwrap_or_else(|| chat_session_name(&current, &req.kind, &req.chat));
        if live.is_some_and(|h| h.chat_type != req.kind)
            || read_chat_meta(&current, &session).is_some_and(|m| {
                m.chat_id.as_deref() != Some(&req.chat) || m.chat_type.as_deref() != Some(&req.kind)
            })
        {
            return Outcome::Denied;
        }
        if Instant::now() >= self.deadline {
            return Outcome::Unavailable;
        }
        if directory(&req.path).as_ref() != Some(&req.path)
            || write_chat_cwd_checked(&current, &session, &req.path).is_err()
            || read_chat_cwd(&current, &session).as_ref() != Some(&req.path)
        {
            return Outcome::Failed;
        }
        crate::session::resume_store::update_cwd(&current, &session, &req.path);
        if let Some(handle) = live {
            let _ = handle.tx.send(ThreadMsg::GroupWorkdir(req.path.clone()));
        }
        Outcome::Saved
    }
}

#[cfg(test)]
mod tests;
