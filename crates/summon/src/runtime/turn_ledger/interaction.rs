//! 最终回复之后用户的跟进：多久读到，读后多久再发消息。
//!
//! 盘上只追加事实：用户消息在飞书上的创建时刻，最终回复在飞书上的创建时刻和发起人的已读时刻，
//! 以及哪段时间的消息可能没记到。判定在读取洞察时现算，晚到的事实写进来，下次读取就改正。
//! 用来计算的时刻都取飞书服务端时间。后台线程只负责查回执，不占用消息派发线程。
use super::{append, read_range, read_rows, Parsed, Row};
use crate::frontend::client::FeishuClient;
use crate::observe::log::log;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use summon_core::turn_ledger::{FollowUp, TurnEnd, TurnOrigin, TurnRecord};

const IDLE: i64 = summon_core::insights::LONG_GAP_SECS as i64 * 1000;
const MAX_AGE: i64 = 7 * 24 * 60 * 60 * 1000;
/// 入站闸放行的最大延迟：消息创建后这么久才到 dispatcher 仍会被处理。
const LATE: i64 = summon_core::inbound::DEFAULT_MAX_AGE_MS;
const SCAN_EVERY: Duration = Duration::from_secs(30);
/// 还没写进盘的盲区最多分开记这么多条。
const PENDING: usize = 64;
/// 后台线程每次醒来都更新这个文件的修改时间。读取时据此判断数据记到了哪一刻，重启后据此补记
/// 停机期间的盲区。
const HEARTBEAT: &str = "alive";

#[derive(Clone, Serialize, Deserialize)]
struct Event {
    agent: String,
    at_ms: i64,
    kind: Kind,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    /// 同一应用、会话、发起人的一条消息，`at_ms` 是它在飞书上的创建时刻。不保存用户 ID 和消息内容。
    Input(String),
    /// 最终回复在飞书上的创建时刻和发起人的已读时刻，没读是 `None`。`at_ms` 是这一轮结束的时刻。
    Read {
        reply: String,
        sent_ms: i64,
        read_ms: Option<i64>,
    },
    /// 查不到发送或已读时刻：这一轮记不可用。`at_ms` 是这一轮结束的时刻。
    Unreadable { reply: String },
    /// 创建时刻在 `[from, to]` 里的消息可能没记到。停机、睡眠时不带 `key`，影响这个 agent 的
    /// 所有会话；dispatcher 收到了却没有记下的消息带上它的输入键，只影响那个会话和发起人。
    /// `at_ms` 等于 `to`。
    Blind {
        from: i64,
        to: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<String>,
    },
}

fn key(scope: &str, chat: &str, sender: &str) -> String {
    format!("{:x}", md5::compute(format!("{scope}\0{chat}\0{sender}")))
}

fn heartbeat(run: &Path, agent: &str) -> PathBuf {
    run.join("interactions").join(agent).join(HEARTBEAT)
}

fn modified_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let since = modified.duration_since(SystemTime::UNIX_EPOCH).ok()?;
    Some(since.as_millis() as i64)
}

impl Row for Event {
    fn agent(&self) -> &str {
        &self.agent
    }
    fn at_ms(&self) -> i64 {
        self.at_ms
    }
    fn parse(text: &str) -> Vec<Self> {
        text.lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
    fn cache() -> &'static Mutex<HashMap<PathBuf, Parsed<Self>>> {
        static CACHE: LazyLock<Mutex<HashMap<PathBuf, Parsed<Event>>>> =
            LazyLock::new(|| Mutex::new(HashMap::new()));
        &CACHE
    }
}

/// 按盘上的事实现算每一轮的跟进。还不能下结论的轮留空，洞察里算等待中。
pub(crate) fn attach(run: &Path, rows: &mut [TurnRecord], now: i64) {
    // 最终回复在轮开始之后发出，之后的消息和盲区都要读到。
    let Some(first) = rows
        .iter()
        .filter(|r| r.timing.reply_message_id.is_some())
        .map(|r| r.started_at_ms)
        .min()
    else {
        return;
    };
    // 消息最多晚 LATE 才到，只看那之前创建的。后台线程停着(daemon 没开、机器刚醒)时，只认到它
    // 最后一次醒着的时刻为止，之后的盲区要等它下次醒来才补记。后台线程先写盲区、后写心跳，所以
    // 先读心跳、再读事件：读到的心跳之前写下的盲区都在读到的事件里。没有心跳的 agent 后台线程
    // 从没跑过，也就没有回执，不会下结论。
    let mut horizons = HashMap::new();
    for r in rows.iter().filter(|r| r.timing.reply_message_id.is_some()) {
        horizons.entry(r.agent.clone()).or_insert_with(|| {
            modified_ms(&heartbeat(run, &r.agent)).map_or(now, |alive| alive.min(now)) - LATE
        });
    }
    let events: Vec<Event> = read_rows(&run.join("interactions"), None, first, now + 1);
    let facts = Facts::new(&events);
    for r in rows.iter_mut() {
        let Some(&horizon) = horizons.get(&r.agent) else {
            continue;
        };
        if r.timing.reply_message_id.is_none() {
            continue;
        }
        r.timing.follow_up = facts
            .follow_up(r, horizon)
            .or_else(|| (now - r.ended_at_ms >= MAX_AGE).then_some(FollowUp::Unavailable));
    }
}

/// 最终回复的发送和已读时刻，查询失败是 `None`。
type Receipt = Option<(i64, Option<i64>)>;

#[derive(Default)]
struct Facts<'a> {
    /// (agent, 输入键) → 消息创建时刻，从早到晚。
    inputs: HashMap<(&'a str, &'a str), Vec<i64>>,
    /// (agent, 回复) → 回执。
    receipts: HashMap<(&'a str, &'a str), Receipt>,
    /// agent → 盲区和它限定的输入键。
    blind: HashMap<&'a str, Vec<Blind<'a>>>,
}

type Blind<'a> = (i64, i64, Option<&'a str>);

impl<'a> Facts<'a> {
    fn new(events: &'a [Event]) -> Self {
        let mut facts = Self::default();
        for e in events {
            let agent = e.agent.as_str();
            match &e.kind {
                Kind::Input(key) => facts
                    .inputs
                    .entry((agent, key.as_str()))
                    .or_default()
                    .push(e.at_ms),
                Kind::Read {
                    reply,
                    sent_ms,
                    read_ms,
                } => {
                    facts
                        .receipts
                        .insert((agent, reply.as_str()), Some((*sent_ms, *read_ms)));
                }
                Kind::Unreadable { reply } => {
                    facts.receipts.insert((agent, reply.as_str()), None);
                }
                Kind::Blind { from, to, key } => {
                    let span = (*from, *to, key.as_deref());
                    facts.blind.entry(agent).or_default().push(span);
                }
            }
        }
        for times in facts.inputs.values_mut() {
            times.sort_unstable();
        }
        facts
    }

    /// `horizon` 之前创建的消息都已经到了，据此下的结论不会再变；只有飞书晚于 LATE 才送到、
    /// 被记成盲区的消息，会把结论改成不可用。
    fn follow_up(&self, r: &TurnRecord, horizon: i64) -> Option<FollowUp> {
        let t = &r.timing;
        let agent = r.agent.as_str();
        let Some((sent, read)) = *self
            .receipts
            .get(&(agent, t.reply_message_id.as_deref()?))?
        else {
            return Some(FollowUp::Unavailable);
        };
        let key = key(
            t.delivery_scope.as_deref()?,
            &r.chat_id,
            r.requester.as_deref()?,
        );
        let next = self.inputs.get(&(agent, key.as_str())).and_then(|times| {
            let i = times.partition_point(|at| *at < sent);
            times.get(i).copied().filter(|at| *at <= horizon)
        });
        let outcome = classify(sent, read, next, horizon)?;
        // 结论只取决于 [sent, until) 里最早的那条消息。这段时间有消息可能没记到，结论就不可靠。
        let until = read
            .filter(|read| (sent..sent + IDLE).contains(read))
            .map_or(sent + IDLE, |read| read + IDLE);
        let until = next.map_or(until, |t| t.min(until));
        let blind = self.blind.get(agent).is_some_and(|spans| {
            spans.iter().any(|&(from, to, only)| {
                from < until && to >= sent && only.is_none_or(|only| only == key)
            })
        });
        Some(if blind {
            FollowUp::Unavailable
        } else {
            outcome
        })
    }
}

/// 读、回各有独立的 15 分钟。缺回执或时间倒序时不能推断用户已读。`now` 之前的时间段才算已经
/// 过完：窗口到没到期都按它判断。
fn classify(sent: i64, read: Option<i64>, next: Option<i64>, now: i64) -> Option<FollowUp> {
    if read.is_some_and(|read| read < sent) {
        return Some(FollowUp::Unavailable);
    }
    // 先看等已读的那 15 分钟里发生了什么：还没读就又发了消息，回执和跟进对不上。
    if next.is_some_and(|t| t - sent < IDLE && read.is_none_or(|read| t < read)) {
        return Some(FollowUp::Unavailable);
    }
    let Some(read) = read.filter(|read| read - sent < IDLE) else {
        return (now - sent >= IDLE).then_some(FollowUp::UnreadIdle);
    };
    if let Some(t) = next.filter(|t| t - read < IDLE) {
        return Some(FollowUp::Replied {
            read_ms: read - sent,
            respond_ms: t - read,
        });
    }
    (now - read >= IDLE).then_some(FollowUp::ReadIdle)
}

pub(crate) struct Tracker {
    agent: String,
    scope: String,
    dir: PathBuf,
    /// dispatcher 收到却没记下的消息，把创建时刻和输入键交给后台线程补记盲区。dispatcher 退出、
    /// 这一端被丢掉时，线程随之结束。
    missed: Option<mpsc::Sender<Missed>>,
}

impl Tracker {
    pub(crate) fn start(
        agent: String,
        agent_dir: &Path,
        scope: String,
        fc: Arc<FeishuClient>,
    ) -> Self {
        let (tx, rx) = mpsc::channel();
        let run = crate::runtime::paths::run_dir();
        let worker = (!cfg!(test)).then(|| {
            let mut scan = Scan::new(
                &run,
                &agent,
                &scope,
                crate::runtime::agent_retirement::epoch(agent_dir),
            );
            std::thread::Builder::new()
                .name("reply-timing".into())
                .spawn(move || {
                    let now = || chrono::Utc::now().timestamp_millis();
                    loop {
                        let running = scan.tick(now(), Instant::now(), &rx, |mid, requester| {
                            Ok((
                                fc.message_create_ms(mid)?,
                                fc.requester_read_ms(mid, requester)?,
                            ))
                        });
                        if !running {
                            return scan.stop(now(), Instant::now());
                        }
                        let due = Instant::now() + SCAN_EVERY;
                        loop {
                            match rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
                                Ok((ms, key)) => scan.push_blind(ms, ms, Some(key)),
                                Err(mpsc::RecvTimeoutError::Timeout) => break,
                                Err(mpsc::RecvTimeoutError::Disconnected) => {
                                    return scan.stop(now(), Instant::now());
                                }
                            }
                        }
                    }
                })
        });
        Self {
            agent,
            scope,
            dir: run.join("interactions"),
            missed: worker.and_then(Result::ok).map(|_| tx),
        }
    }

    /// 在 dispatcher 线程里直接写盘，不排在回执查询后面。
    pub(crate) fn input(&self, chat: &str, requester: &str, ms: i64) {
        if self.missed.is_none() || ms <= 0 || requester.is_empty() {
            return;
        }
        let event = Event {
            agent: self.agent.clone(),
            at_ms: ms,
            kind: Kind::Input(key(&self.scope, chat, requester)),
        };
        if append(&self.dir, &event).is_err() {
            self.missed(chat, requester, ms);
        }
    }

    /// dispatcher 收到了、却没能当作跟进记下的消息：写盘失败、超时丢弃、停用时拒收、身份没验证。
    pub(crate) fn missed(&self, chat: &str, sender: &str, ms: i64) {
        if let Some(missed) = self.missed.as_ref().filter(|_| ms > 0) {
            let _ = missed.send((ms, key(&self.scope, chat, sender)));
        }
    }
}

/// dispatcher 漏记的一条消息：创建时刻和输入键。
type Missed = (i64, String);

/// 一次写盘的结果。
enum Write {
    Done,
    Failed,
    /// agent 停用中：先不写，留到启用以后。
    Paused,
    /// agent 已经清理：线程退出。
    Retired,
}

/// 后台线程的状态。
struct Scan {
    run: PathBuf,
    agent: String,
    scope: String,
    /// 清理 agent 时会等正在进行的那次写盘，清理以后不再写。
    epoch: Arc<RwLock<bool>>,
    /// 还没写进盘的盲区。全部写进去之前不更新心跳：读取时不会越过它们下结论，进程这时退出，
    /// 重启后补记的盲区也会盖住它们。
    blind: Vec<(i64, i64, Option<String>)>,
    /// 上一次醒来时的墙上时刻和单调时刻。
    awake: Option<(i64, Instant)>,
}

impl Scan {
    fn new(run: &Path, agent: &str, scope: &str, epoch: Arc<RwLock<bool>>) -> Self {
        Self {
            run: run.to_path_buf(),
            agent: agent.to_string(),
            scope: scope.to_string(),
            epoch,
            blind: Vec::new(),
            awake: None,
        }
    }

    fn dir(&self) -> PathBuf {
        self.run.join("interactions")
    }

    /// 醒来一次：补记盲区、更新心跳，再查到期的回执。返回 false 时线程退出。
    fn tick(
        &mut self,
        now: i64,
        mono: Instant,
        rx: &mpsc::Receiver<Missed>,
        lookup: impl FnMut(&str, &str) -> anyhow::Result<(i64, Option<i64>)>,
    ) -> bool {
        self.wake(now, mono);
        let open = self.drain(rx);
        match self.flush(now) {
            Write::Retired => false,
            Write::Paused => open,
            Write::Done | Write::Failed => open && self.receipts(now, rx, lookup),
        }
    }

    /// 线程退出前把这次醒来以来的盲区写下。
    fn stop(&mut self, now: i64, mono: Instant) {
        self.wake(now, mono);
        self.flush(now);
    }

    /// 补记没在收消息的那段时间：第一次醒来时是上一代停下以来，之后是两次醒来之间进程睡着的时间
    /// (睡眠时墙上时钟照走，单调时钟不走)。停下前 LATE 以内创建的消息可能还在路上，一并算进去。
    /// 盲区到现在为止。停机期间本机时钟回拨过时心跳会晚于现在，推不出停机从哪一刻开始，只记
    /// 现在之前 LATE 这一段：和入站检查一样，假设本机时钟与飞书同步。
    fn wake(&mut self, now: i64, mono: Instant) {
        let since = match self.awake.replace((now, mono)) {
            None => modified_ms(&heartbeat(&self.run, &self.agent)),
            Some((wall, at)) => {
                let busy = mono.saturating_duration_since(at).as_millis() as i64;
                (now - wall - busy > SCAN_EVERY.as_millis() as i64).then_some(wall)
            }
        };
        if let Some(since) = since {
            self.push_blind(since.min(now) - LATE, now, None);
        }
    }

    /// 收下 dispatcher 送来的漏记时刻。dispatcher 已退出时返回 false。
    fn drain(&mut self, rx: &mpsc::Receiver<Missed>) -> bool {
        loop {
            match rx.try_recv() {
                Ok((ms, key)) => self.push_blind(ms, ms, Some(key)),
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(mpsc::TryRecvError::Disconnected) => return false,
            }
        }
    }

    /// 停用期间不写：清理前要先停用，备份和清理都会核对这些文件有没有变。写完之前一直持有
    /// 可用性锁，停用要等这次写完。清理以后也不写。清理锁只试着拿：清理正在等它时先不写，
    /// 不在持有可用性锁时等清理锁。
    fn write(&self, op: impl FnOnce() -> std::io::Result<()>) -> Write {
        let Ok(gate) = crate::runtime::agent_availability::AgentAvailability::lock(
            &self.run.join("inbox"),
            &self.agent,
        ) else {
            return Write::Paused;
        };
        if !matches!(gate.enabled(), Ok(true)) {
            return Write::Paused;
        }
        let retired = match self.epoch.try_read() {
            Ok(retired) => retired,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return Write::Paused,
        };
        if *retired {
            return Write::Retired;
        }
        match op() {
            Ok(()) => Write::Done,
            Err(_) => Write::Failed,
        }
    }

    /// 积压超过 `PENDING` 条(停用期间不停收到消息)以后，同一个会话和发起人的盲区合成一段，
    /// 不再越积越多；合成的那段会把中间的时间一起算进去。
    fn push_blind(&mut self, from: i64, to: i64, key: Option<String>) {
        if self.blind.len() >= PENDING {
            if let Some(span) = self.blind.iter_mut().find(|(_, _, k)| *k == key) {
                span.0 = span.0.min(from);
                span.1 = span.1.max(to);
                return;
            }
        }
        self.blind.push((from, to, key));
    }

    fn append(&self, event: &Event) -> Write {
        let dir = self.dir();
        self.write(|| append(&dir, event).map_err(std::io::Error::other))
    }

    /// 写盲区和心跳。
    fn flush(&mut self, now: i64) -> Write {
        let mut pending = Vec::new();
        let mut spans = std::mem::take(&mut self.blind).into_iter();
        while let Some((from, to, key)) = spans.next() {
            let event = Event {
                agent: self.agent.clone(),
                at_ms: to,
                kind: Kind::Blind {
                    from,
                    to,
                    key: key.clone(),
                },
            };
            match self.append(&event) {
                Write::Done => {}
                Write::Failed => pending.push((from, to, key)),
                stopped @ (Write::Paused | Write::Retired) => {
                    pending.push((from, to, key));
                    pending.extend(spans);
                    self.blind = pending;
                    return stopped;
                }
            }
        }
        self.blind = pending;
        if !self.blind.is_empty() {
            return Write::Failed;
        }
        let path = heartbeat(&self.run, &self.agent);
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(now.max(0) as u64);
        self.write(|| {
            std::fs::create_dir_all(self.dir().join(&self.agent))?;
            std::fs::File::create(&path)?.set_modified(at)
        })
    }

    /// 轮结束 15 分钟、再过 LATE 以后查一次。飞书给的是已读发生的时刻，晚查不影响结果；
    /// 按飞书的发送时刻还没满 15 分钟时不算数，下次再查。查询期间不持有任何锁，每次查询前看
    /// dispatcher 是否已退出，并先写下这期间送来的盲区。
    fn receipts(
        &mut self,
        now: i64,
        rx: &mpsc::Receiver<Missed>,
        mut lookup: impl FnMut(&str, &str) -> anyhow::Result<(i64, Option<i64>)>,
    ) -> bool {
        let done: HashSet<String> =
            read_rows::<Event>(&self.dir(), Some(&self.agent), now - MAX_AGE, now + 1)
                .into_iter()
                .filter_map(|e| match e.kind {
                    Kind::Read { reply, .. } | Kind::Unreadable { reply } => Some(reply),
                    _ => None,
                })
                .collect();
        let rows = read_range(
            &self.run.join("turns"),
            Some(&self.agent),
            now - MAX_AGE,
            now + 1,
        );
        for r in rows {
            let t = r.timing;
            let (Some(mid), Some(requester)) = (t.reply_message_id, r.requester) else {
                continue;
            };
            if r.agent != self.agent
                || r.origin != TurnOrigin::Human
                || r.end != TurnEnd::Done
                || t.delivery_scope.as_deref() != Some(self.scope.as_str())
                || done.contains(&mid)
                || now - r.ended_at_ms < IDLE + LATE
            {
                continue;
            }
            if !self.drain(rx) {
                return false;
            }
            if !self.blind.is_empty() {
                match self.flush(now) {
                    Write::Retired => return false,
                    Write::Paused => return true,
                    Write::Done | Write::Failed => {}
                }
            }
            let kind = match lookup(&mid, &requester) {
                Ok((sent_ms, None)) if now - sent_ms < IDLE => continue,
                Ok((sent_ms, read_ms)) => Kind::Read {
                    reply: mid,
                    sent_ms,
                    read_ms,
                },
                Err(error) => {
                    let agent = &self.agent;
                    log(&summon_i18n::format!("interaction.read_failed"));
                    Kind::Unreadable { reply: mid }
                }
            };
            let event = Event {
                agent: self.agent.clone(),
                at_ms: r.ended_at_ms,
                kind,
            };
            // 写失败的下次再查。
            match self.append(&event) {
                Write::Retired => return false,
                Write::Paused => return true,
                Write::Done | Write::Failed => {}
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::super::{assemble, tests::basics};
    use super::*;
    use FollowUp::*;

    #[test]
    fn independent_idle_windows_exclude_both_durations() {
        let s = 1_000;
        let r = s + IDLE - 1;
        let now = s + 3 * IDLE;
        assert_eq!(classify(s, None, None, s + IDLE - 1), None);
        assert_eq!(classify(s, None, None, s + IDLE), Some(UnreadIdle));
        assert_eq!(
            classify(s, Some(s + IDLE), Some(s + IDLE + 1), now),
            Some(UnreadIdle)
        );
        assert_eq!(classify(s, Some(r), None, r + IDLE - 1), None);
        assert_eq!(classify(s, Some(r), None, r + IDLE), Some(ReadIdle));
        assert_eq!(classify(s, Some(r), Some(r + IDLE), now), Some(ReadIdle));
        assert_eq!(
            classify(s, Some(r), Some(r + IDLE - 1), now),
            Some(Replied {
                read_ms: IDLE - 1,
                respond_ms: IDLE - 1
            })
        );
        assert_eq!(classify(s, Some(s - 1), None, now), Some(Unavailable));
        assert_eq!(classify(s, None, Some(s + 50), now), Some(Unavailable));
        assert_eq!(
            classify(s, Some(s + 40), Some(s + 20), now),
            Some(Unavailable)
        );
        // 第 1 分钟就又发了消息，第 16 分钟才有已读：回执和跟进对不上，不能算未读空闲。
        let minute = 60_000;
        assert_eq!(
            classify(s, Some(s + 16 * minute), Some(s + minute), now),
            Some(Unavailable)
        );
        // 15 分钟里既没读也没发消息，之后的先发后读不改变未读空闲。
        assert_eq!(
            classify(s, Some(s + 17 * minute), Some(s + 16 * minute), now),
            Some(UnreadIdle)
        );
    }

    const MINUTE: i64 = 60_000;

    /// 飞书在 `sent` 创建、10 毫秒后结束的一轮回复。
    fn save_turn(run: &Path, sent: i64, mid: &str) -> TurnRecord {
        let mut r = assemble(
            basics("sample", "g1", TurnEnd::Done),
            Default::default(),
            sent + 10,
        );
        r.started_at_ms = sent - 20_000;
        r.timing.reply_message_id = Some(mid.to_string());
        r.timing.delivery_scope = Some("app".into());
        append(&run.join("turns"), &r).unwrap();
        r
    }

    fn event(run: &Path, at_ms: i64, kind: Kind) {
        let row = Event {
            agent: "sample".into(),
            at_ms,
            kind,
        };
        append(&run.join("interactions"), &row).unwrap();
    }

    fn input(run: &Path, r: &TurnRecord, at_ms: i64) {
        let owner = r.requester.as_deref().unwrap();
        event(run, at_ms, Kind::Input(key("app", &r.chat_id, owner)));
    }

    fn receipt(run: &Path, r: &TurnRecord, sent_ms: i64, read_ms: Option<i64>) {
        let reply = r.timing.reply_message_id.clone().unwrap();
        event(
            run,
            r.ended_at_ms,
            Kind::Read {
                reply,
                sent_ms,
                read_ms,
            },
        );
    }

    /// 后台线程最后一次醒着是在 `at`。
    fn beat(run: &Path, at: i64) {
        let path = heartbeat(run, "sample");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let at = SystemTime::UNIX_EPOCH + Duration::from_millis(at as u64);
        std::fs::File::create(path)
            .unwrap()
            .set_modified(at)
            .unwrap();
    }

    fn scan(run: &Path, scope: &str) -> (Scan, mpsc::Sender<Missed>, mpsc::Receiver<Missed>) {
        let (tx, rx) = mpsc::channel();
        (Scan::new(run, "sample", scope, Default::default()), tx, rx)
    }

    fn follow_up(run: &Path, r: &TurnRecord, now: i64) -> Option<FollowUp> {
        let mut rows = [r.clone()];
        attach(run, &mut rows, now);
        rows[0].timing.follow_up
    }

    fn blinds(run: &Path) -> Vec<(i64, i64)> {
        let s = 1_790_000_000_000;
        read_rows::<Event>(&run.join("interactions"), None, s - MAX_AGE, s + MAX_AGE)
            .into_iter()
            .filter_map(|e| match e.kind {
                Kind::Blind { from, to, .. } => Some((from, to)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn paired_by_sender_and_app_across_months_and_queried_once() {
        use chrono::{Local, TimeZone};
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = Local
            .with_ymd_and_hms(2026, 10, 31, 23, 59, 59)
            .unwrap()
            .timestamp_millis();
        let row = save_turn(run, s, "om_sent");
        let owner = row.requester.as_deref().unwrap();
        for (scope, chat, sender, delay) in [
            ("app", row.chat_id.as_str(), owner, -3),
            ("other", &row.chat_id, owner, 500),
            ("app", "other", owner, 500),
            ("app", &row.chat_id, "other", 500),
            ("app", &row.chat_id, owner, 5000),
            ("app", &row.chat_id, owner, 3000),
        ] {
            event(run, s + delay, Kind::Input(key(scope, chat, sender)));
        }
        let due = row.ended_at_ms + IDLE + LATE;
        let (mut app, _tx, rx) = scan(run, "app");
        assert!(app.tick(due - 1, Instant::now(), &rx, |_, _| panic!("early query")));
        assert!(app.tick(due, Instant::now(), &rx, |mid, who| {
            assert_eq!(mid, "om_sent");
            assert_eq!(owner, who);
            Ok((s, Some(s + 200)))
        }));
        assert!(app.tick(due + 1, Instant::now(), &rx, |_, _| panic!("duplicate")));
        let (mut other, _tx, rx) = scan(run, "other");
        assert!(other.tick(due + 2, Instant::now(), &rx, |_, _| panic!("wrong scope")));
        let mut records = read_range(&run.join("turns"), None, s - 1, s + 100);
        attach(run, &mut records, due + 2);
        assert_eq!(
            records[0].timing.follow_up,
            Some(Replied {
                read_ms: 200,
                respond_ms: 2800
            })
        );
        assert!(!serde_json::to_string(&records[0])
            .unwrap()
            .contains("respond_ms"));
    }

    #[test]
    fn unread_is_distinct_from_failed_query_and_read_without_response() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let records = ["om_missing", "om_read", "om_unread"].map(|mid| save_turn(run, s, mid));
        let (mut scan, _tx, rx) = scan(run, "app");
        let due = s + 10 + IDLE + LATE;
        assert!(scan.tick(due, Instant::now(), &rx, |id, _| match id {
            "om_missing" => anyhow::bail!("offline"),
            "om_read" => Ok((s, Some(s + 500))),
            _ => Ok((s, None)),
        }));
        assert_eq!(follow_up(run, &records[0], due), Some(Unavailable));
        assert_eq!(follow_up(run, &records[1], due), None);
        assert_eq!(follow_up(run, &records[2], due), Some(UnreadIdle));
        beat(run, due + 500);
        assert_eq!(follow_up(run, &records[1], due + 500), Some(ReadIdle));
    }

    /// 第 50 秒已读，第 55 秒的消息先到、第 49 秒的后到：后到的那条还在路上时不能下结论。
    #[test]
    fn a_follow_up_arriving_out_of_order_is_waited_for() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_reply");
        receipt(run, &r, s, Some(s + 50_000));
        input(run, &r, s + 55_000);
        assert_eq!(follow_up(run, &r, s + 60_000), None);
        input(run, &r, s + 49_000);
        assert_eq!(follow_up(run, &r, s + 55_000 + LATE), Some(Unavailable));
    }

    /// 耗时从飞书上的创建时刻算，和本机什么时候发请求、轮什么时候结束都无关。
    #[test]
    fn durations_start_from_the_reply_creation_time_on_feishu() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_retried");
        let created = r.ended_at_ms - 5_000;
        let read = created + IDLE - 2_000;
        input(run, &r, read + 1_000);
        let (mut scan, _tx, rx) = scan(run, "app");
        let due = r.ended_at_ms + IDLE + LATE;
        assert!(scan.tick(due, Instant::now(), &rx, |_, _| Ok((created, Some(read)))));
        let now = read + IDLE + LATE;
        beat(run, now);
        assert_eq!(
            follow_up(run, &r, now),
            Some(Replied {
                read_ms: IDLE - 2_000,
                respond_ms: 1_000
            })
        );
    }

    /// 子 agent 还在跑，轮在最终回复 20 分钟后才结束：回复后马上来的跟进也要读到。
    #[test]
    fn a_turn_ending_long_after_its_reply_still_sees_early_follow_ups() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let mut r = assemble(
            basics("sample", "g1", TurnEnd::Done),
            Default::default(),
            s + 20 * MINUTE,
        );
        r.started_at_ms = s - MINUTE;
        r.timing.reply_message_id = Some("om_early".into());
        r.timing.delivery_scope = Some("app".into());
        append(&run.join("turns"), &r).unwrap();
        receipt(run, &r, s, Some(s + 30_000));
        input(run, &r, s + MINUTE);
        let now = s + 20 * MINUTE + IDLE + LATE;
        assert_eq!(
            follow_up(run, &r, now),
            Some(Replied {
                read_ms: 30_000,
                respond_ms: 30_000
            })
        );
    }

    /// 本机时间显示该查了，按飞书的创建时刻却还没满 15 分钟：这时的未读不算数，下次再查。
    #[test]
    fn an_unread_receipt_is_kept_only_after_the_window_has_passed_on_feishu() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_late_send");
        let (mut scan, _tx, rx) = scan(run, "app");
        let due = r.ended_at_ms + IDLE + LATE;
        let created = due - IDLE + 1_000;
        let mono = Instant::now();
        let mut queries = 0;
        assert!(scan.tick(due, mono, &rx, |_, _| {
            queries += 1;
            Ok((created, None))
        }));
        assert!(
            scan.tick(due + 2_000, mono + Duration::from_secs(2), &rx, |_, _| {
                queries += 1;
                Ok((created, Some(created + IDLE - 500)))
            })
        );
        assert_eq!(queries, 2);
        let now = created + 2 * IDLE + LATE;
        beat(run, now);
        assert_eq!(follow_up(run, &r, now), Some(ReadIdle));
    }

    /// 查询期间不持有清理锁；查询期间清理了，结果不再写盘，线程退出。
    #[test]
    fn lookups_do_not_block_cleanup_and_nothing_is_written_after_it() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_reply");
        let (mut scan, _tx, rx) = scan(run, "app");
        let epoch = scan.epoch.clone();
        let due = r.ended_at_ms + IDLE + LATE;
        assert!(!scan.tick(due, Instant::now(), &rx, |_, _| {
            *epoch.try_write().expect("清理不用等查询") = true;
            Ok((s, Some(s + 500)))
        }));
        assert_eq!(follow_up(run, &r, due + IDLE), None);
    }

    /// 清理正在等清理锁时，写盘先放一放，不在持有可用性锁时干等。
    #[test]
    fn writes_step_aside_while_cleanup_waits_for_its_lock() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let (mut scan, _tx, rx) = scan(run, "app");
        let epoch = scan.epoch.clone();
        let cleanup = epoch.write().unwrap();
        assert!(scan.tick(
            1_790_000_000_000,
            Instant::now(),
            &rx,
            |_, _| unreachable!()
        ));
        assert!(!heartbeat(run, "sample").exists());
        drop(cleanup);
    }

    /// 清理前要先停用，备份和清理都核对文件没变：停用期间什么都不写，盲区留到启用以后。
    #[test]
    fn nothing_is_written_while_the_agent_is_disabled() {
        use crate::runtime::agent_availability::AgentAvailability;
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_reply");
        let set = |enabled| {
            AgentAvailability::lock(&run.join("inbox"), "sample")
                .unwrap()
                .set_enabled(enabled)
                .unwrap()
        };
        set(false);
        let files = || {
            std::fs::read_dir(run.join("interactions").join("sample"))
                .map(|dir| dir.count())
                .unwrap_or(0)
        };
        let (mut scan, tx, rx) = scan(run, "app");
        let owner = r.requester.as_deref().unwrap();
        tx.send((s + 1_000, key("app", &r.chat_id, owner))).unwrap();
        let due = r.ended_at_ms + IDLE + LATE;
        let mono = Instant::now();
        assert!(scan.tick(due, mono, &rx, |_, _| panic!("停用期间不查")));
        assert_eq!(files(), 0);
        set(true);
        assert!(scan.tick(due + 1, mono, &rx, |_, _| Ok((s, None))));
        assert!(heartbeat(run, "sample").exists());
        assert_eq!(blinds(run), [(s + 1_000, s + 1_000)]);
        beat(run, due + 1);
        assert_eq!(follow_up(run, &r, due + 1), Some(Unavailable));
    }

    /// 停用期间不停收到同一个人的消息：积压不会无限增长，合成的盲区仍覆盖每一条。
    #[test]
    fn a_long_backlog_of_missed_messages_stays_bounded() {
        let tmp = tempfile::tempdir().unwrap();
        let (mut scan, _tx, _rx) = scan(tmp.path(), "app");
        let s = 1_790_000_000_000;
        for i in 0..1_000 {
            scan.push_blind(s + i, s + i, Some(format!("k{}", i % 2)));
        }
        assert!(scan.blind.len() <= PENDING + 2);
        let (from, to) = scan
            .blind
            .iter()
            .filter(|(_, _, k)| k.as_deref() == Some("k1"))
            .fold((i64::MAX, i64::MIN), |(a, b), (f, t, _)| {
                (a.min(*f), b.max(*t))
            });
        assert_eq!((from, to), (s + 1, s + 999));
    }

    /// dispatcher 退出以后不再继续查询。
    #[test]
    fn stops_querying_once_the_dispatcher_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_reply");
        let (mut scan, tx, rx) = scan(run, "app");
        drop(tx);
        let due = r.ended_at_ms + IDLE + LATE;
        assert!(!scan.tick(due, Instant::now(), &rx, |_, _| panic!("dispatcher 已退出")));
    }

    /// 停机：上一代最后一次心跳之前 LATE 到这一代启动之间创建的消息可能没记到。结论只取决于
    /// [发送, 最早一条跟进) 里和判定窗口里的消息，和这段时间重叠的轮记不可用，不重叠的照常算。
    #[test]
    fn downtime_only_affects_turns_whose_deciding_window_overlaps_it() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let gap = 3 * IDLE;
        let replied = save_turn(run, s, "om_replied");
        let quiet = save_turn(run, s + 5 * MINUTE, "om_quiet");
        let open = save_turn(run, s + gap, "om_open");
        let down = save_turn(run, s + 2 * gap, "om_down");
        receipt(run, &replied, s, Some(s + MINUTE));
        input(run, &replied, s + 2 * MINUTE);
        for r in [&quiet, &open, &down] {
            receipt(run, r, r.ended_at_ms - 10, None);
        }
        // 上一代在 om_open 发出 20 分钟后停下：它的判定窗口 5 分钟前才结束，还在 LATE 之内。
        let (mut first, _tx, rx) = scan(run, "app");
        let stop = s + gap + 20 * MINUTE;
        assert!(first.tick(stop, Instant::now(), &rx, |_, _| unreachable!()));
        let restart = s + 3 * gap;
        let (mut second, _tx, rx) = scan(run, "app");
        assert!(second.tick(restart, Instant::now(), &rx, |_, _| unreachable!()));
        let now = restart + IDLE + LATE;
        beat(run, now);
        assert_eq!(
            follow_up(run, &replied, now),
            Some(Replied {
                read_ms: MINUTE,
                respond_ms: MINUTE
            })
        );
        assert_eq!(follow_up(run, &quiet, now), Some(UnreadIdle));
        assert_eq!(follow_up(run, &open, now), Some(Unavailable));
        assert_eq!(follow_up(run, &down, now), Some(Unavailable));
        let after = save_turn(run, restart + MINUTE, "om_after");
        receipt(run, &after, restart + MINUTE, None);
        beat(run, now + IDLE);
        assert_eq!(follow_up(run, &after, now + IDLE), Some(UnreadIdle));
    }

    /// daemon 停着时直接读盘：停机以来的盲区还没写，只能认到最后一次心跳为止。
    #[test]
    fn reading_while_the_tracker_is_down_does_not_conclude_past_its_last_heartbeat() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let r = save_turn(run, s, "om_reply");
        receipt(run, &r, s, Some(s + 14 * MINUTE));
        beat(run, s + 25 * MINUTE);
        assert_eq!(follow_up(run, &r, s + 40 * MINUTE), None);
        let (mut scan, _tx, rx) = scan(run, "app");
        assert!(scan.tick(s + 50 * MINUTE, Instant::now(), &rx, |_, _| unreachable!()));
        assert_eq!(follow_up(run, &r, s + 50 * MINUTE), Some(Unavailable));
    }

    /// 停机期间本机时钟回拨：心跳晚于启动时刻。盲区只记到现在，马上就能读到，也不会盖住
    /// 重启以后发出的回复。
    #[test]
    fn a_clock_set_back_during_downtime_still_leaves_a_blind_span() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let before = save_turn(run, s - 12 * MINUTE, "om_before");
        let after = save_turn(run, s - 4 * MINUTE, "om_after");
        for r in [&before, &after] {
            receipt(run, r, r.ended_at_ms - 10, None);
        }
        beat(run, s);
        let restart = s - 5 * MINUTE;
        let (mut scan, _tx, rx) = scan(run, "app");
        assert!(scan.tick(restart, Instant::now(), &rx, |_, _| unreachable!()));
        assert_eq!(blinds(run), [(restart - LATE, restart)]);
        let now = after.ended_at_ms + IDLE + LATE;
        beat(run, now);
        assert_eq!(follow_up(run, &before, now), Some(Unavailable));
        assert_eq!(follow_up(run, &after, now), Some(UnreadIdle));
    }

    /// 进程睡着时单调时钟不走：两次醒来之间墙上时钟多走的部分是盲区；查询本身耗时不算。
    #[test]
    fn sleep_is_a_blind_span_but_slow_queries_are_not() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let (mut scan, _tx, rx) = scan(run, "app");
        let mono = Instant::now();
        assert!(scan.tick(s, mono, &rx, |_, _| unreachable!()));
        assert!(
            heartbeat(run, "sample").exists(),
            "还没有任何记录时也要写心跳"
        );
        let busy = Duration::from_secs(10 * 60);
        assert!(scan.tick(s + 10 * MINUTE, mono + busy, &rx, |_, _| unreachable!()));
        let slept = s + 40 * MINUTE;
        assert!(scan.tick(slept, mono + busy + SCAN_EVERY, &rx, |_, _| unreachable!()));
        assert_eq!(blinds(run), [(s + 10 * MINUTE - LATE, slept)]);
    }

    /// 醒来后还没到下一次醒来就停下：这次睡眠也要记下，心跳不能越过它。
    #[test]
    fn stopping_right_after_a_sleep_still_records_it() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let (mut scan, _tx, rx) = scan(run, "app");
        let mono = Instant::now();
        assert!(scan.tick(s, mono, &rx, |_, _| unreachable!()));
        scan.stop(s + 40 * MINUTE, mono + SCAN_EVERY);
        assert_eq!(blinds(run), [(s - LATE, s + 40 * MINUTE)]);
    }

    /// dispatcher 漏记的消息只影响同一会话、同一发起人附近的轮；后一次不能把前一次冲掉。
    #[test]
    fn every_missed_input_marks_its_own_window_unavailable() {
        let tmp = tempfile::tempdir().unwrap();
        let run = tmp.path();
        let s = 1_790_000_000_000;
        let gap = 3 * IDLE;
        let records = [
            save_turn(run, s, "om_first"),
            save_turn(run, s + gap, "om_second"),
            save_turn(run, s + 2 * gap, "om_third"),
        ];
        for r in &records {
            receipt(run, r, r.ended_at_ms - 10, None);
        }
        let (mut scan, tx, rx) = scan(run, "app");
        let owner = records[0].requester.as_deref().unwrap();
        let mine = key("app", &records[0].chat_id, owner);
        tx.send((s + 1_000, mine.clone())).unwrap();
        tx.send((s + gap + 1_000, key("app", "oc_other", owner)))
            .unwrap();
        tx.send((s + 2 * gap + 1_000, mine)).unwrap();
        assert!(scan.tick(s + 3 * gap, Instant::now(), &rx, |_, _| unreachable!()));
        let now = s + 3 * gap + LATE;
        beat(run, now);
        assert_eq!(follow_up(run, &records[0], now), Some(Unavailable));
        assert_eq!(follow_up(run, &records[1], now), Some(UnreadIdle));
        assert_eq!(follow_up(run, &records[2], now), Some(Unavailable));
    }
}
