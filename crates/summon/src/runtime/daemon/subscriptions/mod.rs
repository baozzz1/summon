//! 一次性订阅。只让已授权的固定任务进入会话，外部来源只提供发生时间。
mod probe;
#[cfg(test)]
mod tests;
use super::{agent_owner, delegate, log, Agent, DispatchMsg, DrainAgents};
use crate::runtime::{
    core::Core,
    current_turn_store::CurrentTurnContext,
    fsio::atomic_write_mode,
    inbox_wal::{InboxWal, ScheduledAppend},
    paths::run_dir,
};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    fs,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    thread,
    time::Duration,
};
use summon_core::{
    subscription::{decide, timeout_ms, Decision, Observation, Outcome},
    ScheduleContext, ScheduleOutput,
};

#[derive(clap::Subcommand)]
pub(crate) enum Action {
    #[command(about=summon_i18n::text!("events.add"))]
    Add {
        #[arg(long,help=summon_i18n::text!("events.help.source"))]
        source: String,
        #[arg(long,help=summon_i18n::text!("events.help.key"))]
        key: String,
        #[arg(long,help=summon_i18n::text!("events.help.timeout"))]
        timeout: String,
        #[arg(long,help=summon_i18n::text!("events.help.interval"),default_value_t=300,value_parser=clap::value_parser!(u32).range(10..=86400))]
        interval: u32,
        #[arg(long,help=summon_i18n::text!("events.help.content"))]
        content: String,
        #[arg(long,help=summon_i18n::text!("events.help.on_timeout"))]
        on_timeout: Option<String>,
    },
    #[command(about=summon_i18n::text!("events.list"))]
    Ls,
    #[command(about=summon_i18n::text!("events.history"))]
    History {
        #[arg(long,help=summon_i18n::text!("events.help.source"))]
        source: String,
    },
    #[command(about=summon_i18n::text!("events.cancel"))]
    Cancel {
        #[arg(long,help=summon_i18n::text!("events.help.id"))]
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Target {
    agent: String,
    scope: String,
    chat: String,
    chat_type: String,
    owner: String,
    open_id: String,
    union_id: String,
}

impl Target {
    fn bind(agent: &Agent, turn: &CurrentTurnContext) -> Result<Self> {
        let target = Self {
            agent: agent.name.clone(),
            scope: turn.delivery_scope.clone(),
            chat: turn.chat_id.clone(),
            chat_type: turn.chat_type.clone(),
            owner: agent_owner(agent).context(summon_i18n::text!("events.denied"))?,
            open_id: turn.requester_open_id.clone(),
            union_id: turn.requester_union_id.clone(),
        };
        ensure!(
            target.permits(agent, &turn.delivery_scope),
            summon_i18n::text!("events.denied")
        );
        Ok(target)
    }

    // union_id 可能随联系人查询的可用性变化。它参与权限复验，不能用来区分订阅归属。
    fn same_destination(&self, other: &Self) -> bool {
        self.agent == other.agent
            && self.scope == other.scope
            && self.chat == other.chat
            && self.chat_type == other.chat_type
            && self.owner == other.owner
            && self.open_id == other.open_id
    }

    fn permits(&self, agent: &Agent, scope: &str) -> bool {
        !scope.is_empty()
            && self.scope == scope
            && agent.is_routable()
            && agent.name == self.agent
            && !self.chat.is_empty()
            && matches!(self.chat_type.as_str(), "group" | "p2p")
            && !self.owner.is_empty()
            && !self.open_id.is_empty()
            && agent_owner(agent).as_ref() == Some(&self.owner)
            && super::owner_id_matches(&self.owner, &self.open_id, &self.union_id)
            && agent.can_operate(
                &self.open_id,
                &self.union_id,
                self.chat_type == "group",
                super::OperateScope::Chat(&self.chat),
            )
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Waiting,
    Ready { decision: Decision, prompt: String },
    Accepted { decision: Decision, prompt: String },
    Cancelled,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    id: String,
    target: Target,
    source: String,
    key: String,
    digest: String,
    content: String,
    on_timeout: Option<String>,
    created_ms: i64,
    deadline_ms: i64,
    interval_ms: i64,
    next_ms: i64,
    errors: u64,
    state: State,
}

fn valid_name(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn now() -> i64 {
    chrono::Utc::now().timestamp_millis()
}
fn source_path(agent: &Agent, source: &str) -> PathBuf {
    agent.dir.join("event-sources").join(source)
}

impl Record {
    fn observe(&mut self, started: i64, end: i64, obs: Observation) {
        if self.state != State::Waiting {
            return;
        }
        if matches!(obs, Observation::Unknown)
            || matches!(obs,Observation::Occurred(t) if t<self.created_ms || t>end)
        {
            self.errors = self.errors.saturating_add(1);
        }
        if let Some(decision) = decide(self.created_ms, self.deadline_ms, started, end, obs) {
            let (reason, instructions) = match decision.outcome {
                Outcome::Matched => (summon_i18n::text!("events.matched"), self.content.as_str()),
                outcome => {
                    let reason = match outcome {
                        Outcome::Late => summon_i18n::text!("events.late"),
                        Outcome::TimedOut => summon_i18n::text!("events.elapsed"),
                        _ => summon_i18n::text!("events.unverified"),
                    };
                    (
                        reason,
                        self.on_timeout
                            .as_deref()
                            .unwrap_or(summon_i18n::text!("events.report")),
                    )
                }
            };
            let detail = json!({"id":self.id,"source":self.source,"key":self.key,"deadline_ms":self.deadline_ms,"decision":decision});
            let prompt = format!("{reason}\n{detail}\n{instructions}");
            self.state = State::Ready { decision, prompt };
            self.next_ms = end;
        } else {
            self.next_ms = end.saturating_add(self.interval_ms).min(self.deadline_ms);
        }
    }
    fn summary(&self) -> Value {
        let (state, decision) = match &self.state {
            State::Waiting => ("waiting", None),
            State::Cancelled => ("cancelled", None),
            State::Ready { decision, .. } => ("ready", Some(decision)),
            State::Accepted { decision, .. } => ("accepted", Some(decision)),
        };
        json!({"id":self.id,"source":self.source,"key":self.key,"state":state,"decision":decision,
            "created_ms":self.created_ms,"deadline_ms":self.deadline_ms,
            "deadline":chrono::DateTime::from_timestamp_millis(self.deadline_ms).map(|t|t.to_rfc3339()),
            "interval_seconds":self.interval_ms/1000,"probe_errors":self.errors})
    }
}

struct Store(PathBuf);

impl Store {
    fn live() -> Self {
        Self(run_dir().join("subscriptions"))
    }
    fn lock(&self) -> Result<fs::File> {
        fs::create_dir_all(&self.0)?;
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.0.join(".lock"))?;
        f.lock()?;
        Ok(f)
    }
    fn read(&self, id: &str) -> Result<Record> {
        ensure!(
            valid_name(id) && id.starts_with("evt-"),
            summon_i18n::text!("events.invalid")
        );
        let path = self.0.join(format!("{id}.json"));
        let bytes = match fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                fs::read(path.with_extension("done"))?
            }
            other => other?,
        };
        let r: Record = serde_json::from_slice(&bytes)?;
        ensure!(
            r.id == id
                && valid_name(&r.source)
                && valid_name(&r.key)
                && r.created_ms < r.deadline_ms
                && (10_000..=86_400_000).contains(&r.interval_ms),
            summon_i18n::text!("events.invalid")
        );
        Ok(r)
    }
    fn scan(&self, all: bool) -> Result<Vec<Record>> {
        let mut records = Vec::new();
        if !self.0.try_exists()? {
            return Ok(records);
        }
        for entry in fs::read_dir(&self.0)? {
            let name = entry?.file_name();
            let Some(id) = name.to_str().and_then(|s| {
                s.strip_suffix(".json")
                    .or_else(|| if all { s.strip_suffix(".done") } else { None })
            }) else {
                continue;
            };
            match self.read(id) {
                Ok(r) => records.push(r),
                Err(_) => log(summon_i18n::text!("events.corrupt")),
            }
        }
        Ok(records)
    }
    fn save(&self, r: &Record) -> Result<()> {
        let path = self.0.join(format!("{}.json", r.id));
        atomic_write_mode(&path, &serde_json::to_vec(r)?, 0o600)?;
        if matches!(r.state, State::Accepted { .. } | State::Cancelled) {
            fs::rename(&path, path.with_extension("done"))?;
        }
        Ok(())
    }
    fn add(&self, r: &Record) -> Result<()> {
        let _lock = self.lock()?;
        ensure!(
            !self
                .scan(false)?
                .iter()
                .any(|old| old.target.same_destination(&r.target)
                    && old.source == r.source
                    && old.key == r.key
                    && matches!(old.state, State::Waiting | State::Ready { .. })),
            summon_i18n::text!("events.duplicate")
        );
        self.save(r)
    }
    fn cancel(&self, target: &Target, id: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut r = self.read(id)?;
        ensure!(
            r.target.same_destination(target) && r.state == State::Waiting,
            summon_i18n::text!("events.denied")
        );
        r.state = State::Cancelled;
        self.save(&r)?;
        Ok(r.summary())
    }
}

fn history(records: &[Record], source: &str) -> Value {
    let mut durations = Vec::new();
    let mut expired = 0;
    let mut unknown = 0;
    for r in records
        .iter()
        .filter(|r| r.source == source)
        .filter(|r| matches!(r.state, State::Ready { .. } | State::Accepted { .. }))
        .take(30)
    {
        if let State::Ready { decision, .. } | State::Accepted { decision, .. } = &r.state {
            match decision.outcome {
                Outcome::Matched => {
                    if let Some(t) = decision.occurred_ms {
                        durations.push(t - r.created_ms)
                    }
                }
                Outcome::TimedOut | Outcome::Late => expired += 1,
                Outcome::Unverified => unknown += 1,
            }
        }
    }
    durations.sort_unstable();
    json!({"source":source,"matched":durations.len(),"expired":expired,"unverified":unknown,
        "p90_ms":durations.get((durations.len()*9).div_ceil(10).saturating_sub(1)),"matched_ms":durations})
}

pub(crate) fn command(agent: &Agent, turn: &CurrentTurnContext, action: Action) -> Result<()> {
    execute(&Store::live(), agent, turn, action)
}
fn authorize(agent: &Agent, turn: &CurrentTurnContext) -> Result<Target> {
    delegate::authorize(agent, turn)?;
    ensure!(
        turn.thread_id.as_deref().is_none_or(str::is_empty) && turn.chat_type != "topic_group",
        summon_i18n::text!("events.thread")
    );
    ensure!(
        turn.message_id.starts_with("om_") && !turn.reattached && agent.name == turn.agent_alias,
        summon_i18n::text!("events.denied")
    );
    Target::bind(agent, turn)
}
fn execute(store: &Store, agent: &Agent, turn: &CurrentTurnContext, action: Action) -> Result<()> {
    let target = authorize(agent, turn)?;
    let result = match action {
        Action::Add {
            source,
            key,
            timeout,
            interval,
            content,
            on_timeout,
        } => {
            let created_ms = now();
            let deadline_ms = timeout_ms(&timeout)
                .and_then(|n| created_ms.checked_add(n))
                .filter(|n| chrono::DateTime::from_timestamp_millis(*n).is_some())
                .context(summon_i18n::text!("events.invalid"))?;
            let valid = |s: &str| !s.trim().is_empty() && s.len() <= 16_000;
            ensure!(
                valid_name(&source)
                    && valid_name(&key)
                    && valid(&content)
                    && on_timeout.as_deref().is_none_or(valid),
                summon_i18n::text!("events.invalid")
            );
            let digest = probe::fingerprint(&source_path(agent, &source))
                .context(summon_i18n::text!("events.source"))?;
            let r = Record {
                id: format!("evt-{}", uuid::Uuid::new_v4()),
                target,
                source,
                key,
                digest,
                content,
                on_timeout,
                created_ms,
                deadline_ms,
                interval_ms: i64::from(interval) * 1000,
                next_ms: created_ms,
                errors: 0,
                state: State::Waiting,
            };
            store.add(&r)?;
            r.summary()
        }
        Action::Cancel { id } => store.cancel(&target, &id)?,
        cmd => {
            let mut records = store.scan(true)?;
            records.retain(|r| r.target.same_destination(&target));
            records.sort_by_key(|r| std::cmp::Reverse(r.created_ms));
            if let Action::History { source } = cmd {
                history(&records, &source)
            } else {
                Value::Array(records.iter().map(Record::summary).collect())
            }
        }
    };
    println!("{result}");
    Ok(())
}

// 复用定时入站的持久载荷和开跑认领。事件身份取自独立的、只由 daemon 生成的命名空间。
pub(super) fn is_event(id: &str) -> bool {
    id.starts_with("evt-")
}

/// 尚未确认投递的订阅需要跨越 WAL 的常规保留期去重。只有终态已归档才可回收。
pub(crate) fn may_expire(run: &std::path::Path, id: &str) -> bool {
    !is_event(id)
        || run
            .join("subscriptions")
            .join(format!("{id}.done"))
            .is_file()
}

pub(super) fn verify(
    agent: &Agent,
    scope: &str,
    chat: &str,
    chat_type: &str,
    id: &str,
    prompt: Option<&str>,
) -> Result<(String, String)> {
    verify_in(&Store::live(), agent, scope, chat, chat_type, id, prompt)
}

fn verify_in(
    store: &Store,
    agent: &Agent,
    scope: &str,
    chat: &str,
    chat_type: &str,
    id: &str,
    prompt: Option<&str>,
) -> Result<(String, String)> {
    let current = agent
        .reread()
        .context(summon_i18n::text!("events.denied"))?;
    let r = store.read(id)?;
    ensure!(
        r.target.permits(&current, scope)
            && r.target.chat == chat
            && r.target.chat_type == chat_type
            && super::feishu_delivery_scope(&current) == scope
            && matches!(&r.state,
        State::Ready{prompt:p,..}|State::Accepted{prompt:p,..} if prompt.is_none_or(|text|text==p)),
        summon_i18n::text!("events.denied")
    );
    Ok((r.target.open_id, r.target.union_id))
}

fn deliver(
    wal: &InboxWal,
    r: &Record,
    prompt: &str,
    dispatch: impl FnOnce(DispatchMsg) -> bool,
) -> Result<bool> {
    let t = &r.target;
    let output = ScheduleOutput::Result;
    let context = ScheduleContext::Resume;
    let result = wal.append_scheduled(
        &t.agent,
        &t.scope,
        &t.chat,
        &t.chat_type,
        prompt,
        output,
        context,
        &r.id,
        now(),
    )?;
    if result == ScheduledAppend::Inserted
        && !dispatch(DispatchMsg::ScheduledFire {
            chat_id: t.chat.clone(),
            chat_type: t.chat_type.clone(),
            prompt: prompt.into(),
            fire_id: r.id.clone(),
            output,
            context,
        })
    {
        wal.discard_unrouted_scheduled(&t.agent, &r.id)?;
        return Ok(false);
    }
    Ok(true)
}

impl Store {
    fn settle(
        &self,
        expected: &Record,
        observation: Option<(i64, i64, Observation)>,
        send: impl FnOnce(&Record, &str) -> Result<bool>,
    ) -> Result<()> {
        // 探针在锁外运行。取消与裁决在同一把锁内比较完整快照。
        let _lock = self.lock()?;
        let mut r = self.read(&expected.id)?;
        if &r != expected {
            return Ok(());
        }
        if let Some((start, end, obs)) = observation {
            r.observe(start, end, obs);
            self.save(&r)?;
        }
        if let State::Ready { decision, prompt } = &r.state {
            if send(&r, prompt)? {
                r.state = State::Accepted {
                    decision: *decision,
                    prompt: prompt.clone(),
                };
            } else {
                r.next_ms = now() + 10_000;
            }
            self.save(&r)?;
        }
        Ok(())
    }
}

fn tick(
    store: &Store,
    wal: &InboxWal,
    agents: &DrainAgents,
    core: &Core,
    stop: &AtomicBool,
) -> Result<()> {
    let at = now();
    let mut due = store.scan(false)?;
    due.retain(|r| r.next_ms <= at && matches!(r.state, State::Waiting | State::Ready { .. }));
    due.sort_by_key(|r| r.next_ms);
    for r in due {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let Some(handle) = agents
            .read()
            .ok()
            .and_then(|map| map.get(&r.target.agent).cloned())
        else {
            continue;
        };
        let valid = || -> Result<bool> {
            let Some(current) = handle.agent.reread() else {
                return Ok(false);
            };
            Ok(handle.still_matches(&current)
                && r.target.permits(&current, handle.delivery_scope())
                && wal.agent_enabled(&r.target.agent)?)
        };
        if !valid().unwrap_or(false) {
            continue;
        }
        let observation = if r.state == State::Waiting {
            let start = now();
            let obs = probe::query(
                &source_path(&handle.agent, &r.source),
                &r.digest,
                &r.key,
                stop,
                Duration::from_secs(10),
            );
            Some((start, now(), obs))
        } else {
            None
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if store
            .settle(&r, observation, |record, prompt| {
                if !valid()? {
                    return Ok(false);
                }
                deliver(wal, record, prompt, |msg| {
                    core.dispatch_to(&r.target.agent, msg)
                })
            })
            .is_err()
        {
            log(summon_i18n::text!("events.retry"))
        }
    }
    Ok(())
}

pub(super) fn spawn(
    core: Arc<Core>,
    agents: DrainAgents,
    stop: Arc<AtomicBool>,
) -> thread::JoinHandle<()> {
    thread::spawn(move || {
        let store = Store::live();
        let wal = InboxWal::new(run_dir().join("inbox"));
        while !stop.load(Ordering::Relaxed) {
            if tick(&store, &wal, &agents, &core, &stop).is_err() {
                log(summon_i18n::text!("events.retry"))
            }
            thread::sleep(Duration::from_secs(1));
        }
    })
}
