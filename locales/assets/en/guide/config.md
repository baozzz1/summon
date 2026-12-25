# Configuration

Configuration is scoped by file; activation depends on the field:

- Global: `~/.summon/config.yaml`, affecting all agents. Specify overrides only;
  omitted fields inherit built-in defaults.
- Agent: `~/.summon/agents/<alias>/agent.yaml`, affecting that agent only.

Before suggesting a setting, check its current value and override source. After an
authorized edit, verify according to the activation rules below.

## Language

Top-level `language` is machine-wide: `auto` (default), `zh-CN`, or `en`. Use the Language menu in the dashboard’s upper-right corner to change it.
It applies to Dashboard, CLI, built-in Feishu messages, and Menu Bar on this machine,
and hot-switches without daemon restart.
Auto reads `.lang` from `lark-cli config show`; if absent, unreadable, or unavailable,
it uses the operating system's first preferred language. Chinese selects Simplified
Chinese; other supported/unknown preferences fall back to English. Explicit language
wins. User messages, names, custom prompts, and external tool output are not translated.

## Main agent

Top-level `primary_agent` names the agent whose CLI, model and account run the analysis on the
dashboard's Insights page. Empty (default) means automatic: the agent with the most tokens in the
last 30 days, or, before there is any usage, the earliest configured agent (by when its agent
directory was created). A named agent that is missing, disabled or not routable also falls back to
automatic. Only the Insights analysis uses it; a main agent on cursor (one-shot runs cannot reliably
disable hooks) or agy (no reliable read-only, tool-free one-shot mode) cannot run the
analysis. Changes take effect immediately.

## Layers and activation

Messaging precedence: built-in → global → agent → chat. Only the layered switches
listed below support chat overrides; other fields are not `/set` keys.

| Setting | When it applies |
|---|---|
| Language | Immediately on reload; no daemon restart |
| Message display / layered switches | Snapshot next turn; running turn keeps its settings |
| Models, directory, environment, CLI path, permission policy | Next startup/reconnect; dedicated command receipts take precedence |
| agent.reactions, agent.feed, opening primer | Next primer injection; Claude/Codex startup/resume, Cursor / agy new session |
| cross_chat.groups | summon chats read / grep gate applies immediately; the primer's cross-chat index updates on the next primer injection, as above |
| codex_platform_tools | New native session; /quit and resume do not refresh tools |
| preview_server / web_terminal listener settings | Daemon restart |
| sentinel | Next poll |

`/set` shows effective values/sources. Use `/set <key> on|off|inherit` to set chat
preferences or restore inheritance. Groups require @ unless mentionless is enabled.

| /set key | messaging YAML field | Default |
|---|---|---|
| cot.visible | cot_visible | true |
| cot.thinking | hide_thinking (inverse) | shown; hide_thinking: false |
| cot.tools | cot_tool_details | false |
| timer.idle_retire_reset | timer_idle_retire_reset | false |
| badge.cli | badge_cli | true |
| badge.model | badge_model | true |
| badge.effort | badge_effort | true |
| badge.ctx | badge_ctx | true |
| agent.reactions | agent_reactions | true |
| agent.feed | agent_feed | true |
| cross_chat.groups | cross_chat_in_groups | true |

For example, `/set cot.tools off` hides tools only here; agent-wide uses
`messaging.cot_tool_details: false` in agent.yaml.

## Document comments

`messaging.document_comments_enabled` (default false), shown as
`document_comments.enabled` in setting lists, supports global/agent configuration,
not chat overrides. It applies when configuration is read. Disabled notifications
are acknowledged without creating tasks.

The `document_comments.non_owner` setting uses the YAML field `messaging.document_comments_non_owner_enabled` and defaults to `false`. It supports global and per-bot overrides on the Document comments page, including restoring inheritance, with no chat override. The document-comments master switch must also be enabled; owner comments follow their existing rules. Non-owner comments are limited to documents owned by the bot or created by it and transferred to the owner. Replies require owner approval and are published as the bot; this switch does not grant owner user access to other documents. When disabled, new comments are closed and existing tasks recheck the switch before reading, drafting, and publishing.

The additional `messaging.document_comments_owner_mentions_enabled` switch, shown as `document_comments.owner_mentions` in setting lists, defaults to `false`, supports global and per-agent overrides, and has no chat override. The Document comments page labels it “Allow owner mentions in other documents”. Both this switch and the document-comments master switch must be enabled. Only comments authored by the configured owner that explicitly mention this bot can use owner document access.

The bot-ownership path takes priority. When user access is needed, the daemon uses a lark-cli profile for the same app, logged in as the configured owner with document and comment read permissions. It verifies the app and user before and after each read and limits reads to the current document and comment thread; on-demand body reading supports docx. Missing login or permission fails the task without logging in or granting the bot access automatically.

The owner still approves the frozen draft in Feishu, and the bot publishes it. Missing bot comment permission fails publication; user identity is never used to publish. Disabling the additional switch cancels drafts using owner access and prevents publication. Bot-owned tasks continue to follow the master switch. Tasks with prepared context keep their frozen read channel when the additional switch is enabled.


`messaging.document_comment_timeout_secs` defaults to 300 positive seconds. Agent
settings override global; changes apply to the next draft. The dashboard Document
comments page supports scope selection, enabling, timeout, and restoring inheritance.

Drafts start with document link, comment quote, and thread. A read-only tool bound to
the document fetches relevant docx sections, at most 2000 characters per call.

View/stop tasks in Menu Bar Document comments (unfinished only), the dashboard, or
`summon comments list` followed by `summon comments stop <full-id> --agent <alias>`.
Stopping reaps this draft process and persists its terminal state. Complete drafts
are published only after owner approval on a Feishu card.

Each comment uses a temporary process. Failure, timeout, cancellation, or restart
interruption terminates the task without automatic retry. Failure/timeout/restart
attempt one owner failure notice; verified documents include title, comment, and
original link. Manual stops, disabling cancellations, or undetermined owners produce
no notice. Documents that meet neither the bot-ownership rules nor the owner-mention
authorization only record task state. Disabling the master switch cancels running drafts
and blocks publishing, retaining unstarted tasks/frozen drafts; new notifications
while disabled end immediately. Drafting requires a backend with a restricted read-only
one-shot mode (Claude / Codex / Traex); Cursor and agy do not support document comment drafting.

## Idle and retirement

- `messaging.idle_ttl_secs`: 3300 (55 minutes) before reminder card. Increase when
  reminders are intrusive; API-billed agents may use 31536000 (one year). **0 means
  immediate reminders, not disabled** (idle > ttl).
- `messaging.idle_retire_secs`: 86400 (one day); **0 disables**. Exit idle sessions
  while preserving resume context for next message.
- `messaging.timer_idle_retire_secs`: 3300 (55 minutes); **0 disables**. Scheduled
  tail turns exit silently after this idle duration without reminder cards.
- `messaging.timer_idle_retire_reset`: false. If true, scheduled retirement closes
  automatic resume; next trigger starts fresh, with /resume restoring the last session.
- `messaging.idle_scan_secs`: 60 seconds. Exited/archived sessions receive no reminders.

## During turns

- `headless_stall_secs`: 1800 positive seconds for true silence in Codex/Cursor/agy headless turns.
  Global/agent changes apply next turn. With tools, subagents, or fresh engine
  heartbeat, the limit is at least 30 minutes and never below the configured value.
  Heartbeat freshness is independently 240 seconds; waiting for humans pauses decisions.
- `steer_transcript` / `steer_rpc`: true. New messages steer the CLI instead of waiting
  for turn end, potentially combining answers. Progress marks actual consumption.
  Each route is independently disableable. `steer_cli_session` separately controls
  headless CLI Session (Cursor CLI / agy) interrupt/resume steering (true); Cursor ACP does not support it.
  While Claude's main agent is done and only background tasks remain, new queued
  messages run as independent turns with new requester permissions/credentials.
  Background subagents retain original permissions; later main output joins the then
  active reply or is mirrored if no turn runs. With session_mirror off, new work waits
  for backgrounds. While main is active, only the same requester may steer; others queue.
- `hide_thinking`: false. Hides readable reasoning, useful for models exposing thinking.
- `cot_visible`: true. When off, retain status/animation/pause and final reply only.
- `cot_tool_details`: false. Enable for commands/arguments/results. When off, only
  thinking remains; short tool descriptions still appear as thinking text. With
  hide_thinking on and tool details off, status, spoken progress, boundaries, and
  interruption notes remain; CoT itself stays enabled.
- `tool_trail`: true. Force the short tool trajectory even when thinking is visible.
- `background_continuation_max_secs`: 3600; **0 disables**. Maximum wait for background
  commands/subagents before forced settlement. Increase if tasks routinely exceed an hour.

All fields above belong under messaging.

## Models

Backend catalogs drive panel candidates: Codex/Traex model/list, Cursor
availableModels / cursor-agent models, and agy `agy models`. New upstream entries appear without configuration edits. Feishu
/model accepts catalog IDs (Claude also accepts built-in aliases/current model);
unmatched input leaves values unchanged and offers nearest candidates. For IDs outside
the catalog use local `summon agents model <agent> <id>`.

- `messaging.models_by_cli`: per-CLI cold-start fallback. Claude has no catalog API,
  so this is its sole candidate source.
- `messaging.default_model_by_cli`: pin onboard/bind defaults to avoid upstream changes.
  Unpinned CLIs follow backend-reported defaults.
- Agent top-level `model` / `effort`: bot defaults. Per-chat `/model` and `/effort`
  override them in state/threads/<tag>/model and effort; inherit restores defaults.
  Cursor parameterized ACP defaults use state/cursor-parameters.json; chat files store
  only changed axes. With capture: cli, a background one-shot ACP probe supplies the
  parameter catalog (state/cursor-cli-parameter-catalog.json) and each turn passes the
  model with every axis as --model 'base[k=v,...]', refusing the turn if that is invalid. A model id that is in the catalog with no parameters
  chosen gets the catalog defaults, or starts bare if they cannot be composed;
  before any probe succeeds the panel lists flat models. Claude /model and /effort also update local user settings
  (~/.claude/settings.json model and modelSettings.<model>.effortLevel), affecting later
  unparameterized Claude launches. Summon explicitly passes configured values.
- `reasoning_summary`: Codex none / concise / auto / detailed.
- `messaging.efforts`: candidates intersected with backend support; models is a legacy
  flat fallback, with models_by_cli preferred.

## Working directory

Local bots using the generated `~/.summon/agents/<alias>/workspace` default share
`~/.summon/workspaces/<group-tag>` within one installation. The directory is created
when the new group first starts. Sessions and identities stay separate. A directory
is not an access boundary. Use separate worktrees for concurrent code changes.

The first upgrade records existing groups per bot. They retain their directories
across restarts, resume and `/reset`. A bot with no history in the group uses the
group workspace. To align bots, use `/cd --all <existing-directory>` in the group
or the private directory picker. Files stay in place. Direct chats, remote tools
and custom `runtime.working_dir` paths keep their existing directory selection rules.
Use `runtime.chat_working_dirs` for per-group projects.

With `runtime.headless: false`, Codex and Traex use `lsof` in both direct and
group chats. Summon records an ID only when the tmux pane process has exactly
one session file open for writing. If `lsof` is missing, only a child process
holds the file, or ownership cannot be verified, the next cold start may begin
a new conversation.

/pwd is a read-only comparison: .cwd (/cd) → chat_working_dirs → group or agent default determines
next startup. Running sessions also read the real Claude pane or RPC pool cwd. Drift
is reported without substituting configuration or starting/restarting a session.
Next cold start/reconnect converges. Group queries need operate permission; full
paths go privately to the operator, never to the group.

## Per-chat configuration

Use exact chat IDs from `summon chat-id --turn-id <current credential>` in that chat.

- runtime.chat_working_dirs: directories as above.
- feishu.chat_reply_without_mention: boolean map, absent/false disables. true enables
  unmentioned ordinary messages, attachments, and commands in one-human/one-bot groups.
  Hot-reloads next inbound; conversation/command permissions remain. Example:

  ```yaml
  feishu:
    chat_reply_without_mention:
      oc_example: true
  ```

  Use @CurrentBot /mentionless on, off, or permissions; see mentionless guide.
  Requires im:message.group_msg, chat info, and im:chat.members:read or compatible scope.
  Every message checks counts and unique sender. Query failure or config changes
  during verification reject silently. [Design](../../../../docs/spec/2026-10-20-chat-mentionless-design.md).
- feishu.chat_operators: unioned with operators only in that chat. Cross-chat effects
  (model/effort, shared Cursor parameters/Fast, Bridge/recall) require agent operators.
  Use this for chat-local operation access rather than granting agent-wide access.
  It does not grant talk permission (allowed_users does). **It is not a sandbox**:
  chat operators can /stop, pass slash commands, use terminal, and request writes on
  the machine, potentially adding themselves to operators. Grant only to trusted users.
- ~/.summon/agents/<alias>/chats/<chat_id>/CLAUDE.md: chat-specific standing requirements
  after global/agent requirements, applied next cold start. Put chat-only constraints
  here rather than agent CLAUDE.md or SOUL.md, which affect every chat.

## Advanced

- messaging.system_prompt: custom base primer; built-in system_prompt_core is immutable.
- messaging.slash_blacklist: per-backend slash command blocklist.
- runtime.env: subprocess environment (endpoints/proxies etc.), passed unchanged.
  Configure credentials using the CLI's own authentication; never put secrets in examples/replies.
- claude.status_line_in_managed_sessions: false. Enable if your statusLine also reports
  to a statistics platform; otherwise it only duplicates badge information in the pane.
  Quota/context collection works independently in either mode.
- cursor.quota: personal quota badge. Cursor does not push quota; summon queries
  cursor.com at turn start only for sessions with quota display on. Same credentials
  share results and interval_secs (600). Default credentials: cursor-agent login
  (macOS keychain; Linux ~/.config/cursor/auth.json). token_command may supply an access
  token using only basic environment such as PATH/HOME. Agents with cli_cmd/env must
  provide runtime.cursor_quota_token_command in their own environment (non-cursor agents
  routing to Cursor models via a proxy can also set it to show Cursor billing-cycle
  `quota N%` instead of `7d`), otherwise account identity cannot be proven and no query
  runs. Invalid credentials hide the badge; enabled: false disables machine-wide.

## Other messaging settings

| Field | Default / purpose |
|---|---|
| completion_summary_card | true; separate completion summary |
| session_mirror | true; mirror Claude terminal replies to Feishu |
| mask_email | true; after moderation rejects email, retry once with username initial only (p***@example.com); untouched otherwise. Off sends explanation; hot reload |
| progress_max_steps | 3; 0 treated as 1 |
| badge_cli | true; show CLI type badge |
| badge_model | true; show model badge |
| badge_effort | true; show effort badge |
| badge_ctx | true; show context usage badge (display only; context warnings still fire) |
| agent_reactions | true; inject semantic reaction conventions, independent of system status reactions |
| agent_feed | true; inject feed summary; off previews start of body |
| cross_chat_in_groups | true; whether a group chat may read this agent's other conversations: when off, group primers omit the cross-chat index and summon chats read / grep is refused in groups (listing still works); direct chats ignore it. To keep other conversations out of groups, use /set cross_chat.groups off per group or cross_chat_in_groups: false |
| document_comments_enabled | false; global/agent comments draft and approval |
| document_comments_non_owner_enabled | false; respond to non-owner document comments, global/agent |
| document_comments_owner_mentions_enabled | false; allow owner document access for explicit mentions, global/agent |
| document_comment_timeout_secs | 300 positive seconds; global/agent |
| codex_platform_tools | true; native preview/react/send_image; new session required |
| reactions / reaction_meanings | safe set and meanings from installed version; reaction_meanings merges per key (omitted keys inherit built-ins; empty string clears a key); reactions guide |
| default_reaction / working_reaction / done_reaction / interrupted_reaction | OK / OnIt / DONE / SILENT |
| prompt_template | localized source/text template with source, who, text, chat placeholders |
| session_exited | per-reason text overrides |

Session exit keys: manual_kill, manual_kill_reset, panel_clean, panel_reset, idle_retired,
agent_archived, group_disbanded, bot_removed, shutdown_interrupt. Override only needed
keys. agent_archived describes agent-initiated exit; next ordinary message resumes.

system_prompt_core and system_prompt_reactions are built-in. interrupt_enabled,
interrupt_transcript, and interrupt_prefix are obsolete; users interrupt with /stop or pause.

## Agent identity and environment

Top-level agent.yaml: name (stable alias), display, status (active), role (agent/steward),
model, effort, reasoning_summary, aliases (user ID → nickname), feishu, runtime, messaging.
See manage for setup.

Feishu app_id_env/app_secret_env name credential variables; scope identifies app storage.
allowed_users governs talk (empty allows); operators governs operations (empty falls
back to talk); chat_operators adds local permissions. With both operation lists empty,
group operations are rejected except chat-scoped operations allowed to the discovered
app owner. A nonempty list disables this owner fallback.

| runtime field | Purpose / default |
|---|---|
| cli / cli_cmd | backend (`claude` / `codex` / `cursor` / `traex` / `agy`; `antigravity` is an alias for `agy`) / executable override; prefer onboard |
| capture | Cursor cli/exec selects CLI Session, otherwise ACP; new Cursor agents from onboard / bind / `agents add` get `cli`. SID namespaces differ |
| working_dir / chat_working_dirs | default/chat directory; /cd overrides |
| resume | inherits global resume_sessions unless explicitly set |
| model_context_window | Codex/Traex token window; otherwise CLI default |
| codex_sandbox / codex_approval_policy | override global Codex policy |
| codex_skip_git_repo_check | false; Codex exec non-Git exception |
| env | subprocess environment |
| requires | required service names from global `services`; probed (and started on demand) before each turn, fail-closed when unhealthy |
| cursor_quota_token_command | agent quota credential command |
| execution.target / execution.working_dir | remote tools target / absolute remote directory |
| tmux_name / seed | session name / initial input; usually omit |
| rpc_model | Cursor ACP parameter migration; maintain through session controls |
| headless | Defaults: Claude Transcript, Codex/Traex RPC, agy headless CLI Session (default `--dangerously-skip-permissions`, resumes via `--conversation`). Explicit `false` selects Transcript. |

Global codex.sandbox defaults to danger-full-access, also read-only/workspace-write.
approval_policy defaults to never, also untrusted/on-request. Interactive requests go
to authorized Feishu operators. Policy applies on next startup/resume.

## Run a command before a message reaches the model (`hooks.before_prompt`)

Top level of agent.yaml, per agent, identical for every backend. Takes effect from the next message, including one added to a running turn.

```yaml
hooks:
  before_prompt:
    - command: ./hooks/check.sh
      matcher: 'ticket #\d+'
      timeout: 60
      on_failure: block
      status_message: Working on it
```

| Field | Purpose / default |
|---|---|
| command | Required. Run by `/bin/sh -c` in the agent directory |
| matcher | Regular expression; runs only when the text or the quoted message matches. Omit to run for every message. An unreadable quote counts as a match. `\w`, `\d` and `(?i)` are ASCII only |
| timeout | 1 to 1800 seconds, default 60 |
| on_failure | `block` (default): the message is not passed to the model and the user is told why. `allow`: continue as if this hook did not exist |
| status_message | Sent to the chat when the command runs longer than 3 seconds; omit to send nothing |

The command reads one JSON object from stdin: `hook_event_name`, `agent`, `chat_id`, `chat_type`,
`message_id`, `sender` (`name` / `open_id` / `is_bot`), `origin` (`human` / `bot` / `schedule` / `event` /
`sentinel` / `slash` / `internal`), `prompt`, `quote` (`message_id` / `text` / `attachments`; `null` when
nothing is quoted, `text` is `null` when the quoted text could not be read) and `attachments` (local paths).

It must exit with code 0 and write one JSON object to stdout:

- `{"decision":"allow"}`: continue unchanged.
- `{"decision":"replace","prompt":"..."}`: `prompt` replaces the text, quote and attachments. It is plain text and never parsed as a command.
- `{"decision":"reply","text":"..."}`: send `text` to the chat without using the model. `@name` in it does not become a mention.

Rules:

- Hooks run in the order written; each sees the content the previous one left. `reply` or a block stops the chain.
- A timeout, nonzero exit, invalid output or output over 1 MiB is a failure and follows `on_failure`.
- Everything passed to the model is covered: messages, scheduled tasks, event follow-ups, `/goal <objective>`.
  Commands handled by summon, such as `/reset` and `/stop`, are not. Neither are answers to `summon ask` and
  menus, document comments, the note after `/introduce`, or text typed directly in the terminal.
- Hooks cannot run in a group that remote-controls a cmux session. This counts as a failure: a message matching a
  hook with `on_failure: block` is not sent to cmux, and the user is told why.
- Later messages in the same chat wait. `/stop`, `/new <content>`, ending the session or recalling the message ends
  the command and its child processes at once. Bare `/new` and `/reset` wait for it to finish.
- A message sent during a running turn that matches a hook is not merged into that turn; it runs as the next one.
- A daemon restart can run the command again for the same message; deduplicate by `message_id`.
- The command receives only system variables such as `PATH`, `HOME` and proxies, and no Feishu credentials.
- A misspelled field or invalid value prevents the whole agent.yaml from loading: the agent refuses new messages with
  a notice until the file is fixed (no daemon restart needed), and refused messages must be resent. If the daemon
  restarts before the fix, the agent stays offline. Check with `summon doctor`.
- Editable only on this machine; a dashboard signed in through Feishu cannot change it.
- stderr goes to `~/.summon/state/<alias>/hooks/<chat>.stderr`, overwritten on each run; exceeding 64 MiB counts as a failure. The decision type and duration are in the daemon log.

## Machine services and connections

Top-level global config.yaml, outside messaging:

| Field | Default / purpose |
|---|---|
| language | auto; zh-CN/en override; hot switch |
| agents_dir | ~/.summon/agents; startup definitions |
| resume_sessions | true; runtime.resume may override |
| poll_ms / debounce_ms | 400 / 1200 ms |
| default_domain | feishu.cn API domain |
| sidecar_bin | sidecar executable |
| tools | absolute external paths, ~/ supported; empty uses daemon PATH |
| menubar.terminal | command argv for agents open; automatic by default |
| menubar.show_counts | true; working/waiting counts beside icon |
| macos.agent_privacy_identity | true; macOS only. Privacy access (speech recognition, microphone, folders) requested by agent CLIs and their tools belongs to each CLI; false shares summon's grants. Next agent launch; see `summon guide troubleshooting` |
| remotes | empty; fleet machines with name, ssh_host, summon_bin |
| execution_targets | empty; remote targets with provider: claude-code |
| services | empty; shared local prerequisite services (see below) |

Tools: tmux, lark_cli, claude, codex, traex, cursor_agent, agy, git, ssh, npx, pkill, open,
xdg_open, launchctl, systemctl, loginctl, pbcopy, osascript. tools takes precedence over
legacy tmux_bin and sentinel.lark_cli_path.

preview_server: enabled true, bind 127.0.0.1, port 7765, public_base_url empty,
token_ttl_secs 3600, max_file_mb 10. Set a browser-accessible public URL for remote
hosts; empty probes local routable addresses, and failure issues no links.
web_terminal: enabled true, port 7766, shares preview_server.bind. These services read
configuration at daemon startup.

Sentinel is opt-in: enabled false. Read summon sentinel --help first. Other defaults:
dry_run false, interval_secs 60, fast_interval_secs 5, fast_top_k 20, slow_batch_size 2,
top_k 50, max_age_secs 300, per_hour 6. Default join/create triggers are the existing
Chinese phrases; invite_verbs is /invite. Configure trigger strings in join_verbs /
create_verbs. blocklist excludes chats; aliases adds names; owner_open_id binds requester;
lark_profile selects login identity. Deployment/user authorization still bounds capabilities.

Prerequisite services `services`: declare machine-shared local services (such as local proxies, bridges, or MCP servers) independently of any single agent CLI. Each key is a service name (1-48 chars in `[A-Za-z0-9_-]`):
- `healthcheck` (required, choose exactly one of `http`, `tcp`, or `command`): `http` (expects 2xx, no redirects, loopback bypasses proxy), `tcp` (`host:port` or `[ipv6]:port`), or `command` (direct argv list, no shell, exit 0 = healthy); plus `timeout_secs` (per-probe timeout, default 2, range 1..=30) and `ready_timeout_secs` (fallback startup readiness timeout, default 15, range 1..=120).
- `command` (optional argv list, no shell): fallback startup command when the probe fails; omit for probe-only services managed externally by launchd/systemd. Supports `working_dir` (`~/` supported), `env` (expanded from global `.env` and process env only, never per-agent `.env`), and `survive_daemon_restart` (default `true`; set `false` to stop summon-started fallback processes on graceful daemon shutdown).
- `agent_env` (optional map): injected into agents that list the service in `runtime.requires`, with lower precedence than the agent's own `runtime.env`; cannot override runtime-owned `SUMMON_*` keys. Supports `${VAR}` references (resolved from agent `.env` -> global `.env` -> process env).

Already-healthy services are never restarted. If `command` is a one-shot launcher (such as `launchctl kickstart` or `systemctl --user start`), set `oneshot: true` (default `false`) so summon requires both exit code 0 and a healthy probe, skips writing a managed lease, and treats the resulting service as externally managed; externally managed services are never stopped by `summon services stop` or daemon shutdown. Changes to `healthcheck`, `command`, or `runtime.requires` take effect on the next turn; `agent_env` is recomputed whenever an agent CLI process launches, so long-lived tmux sessions pick up `agent_env` changes on a fresh or restarted session.

Automatic upgrades `upgrade`: `auto: false` (off by default), `check_interval_hours: 6`, `min_age_hours: 2`
(a release must be this old before it is adopted), `idle_minutes: 10` (the machine must be idle this long before
the swap), `range: minor` (`patch` follows only patch releases of the same x.y; major versions are never
followed automatically). New versions come only from GitHub Releases: `channel` unset or `github` both mean
it, and a leftover `npm` is treated as `github` (doctor suggests removing it). `from` is a rehearsal Release
source and only accepts an absolute local directory or plain `http://` on a loopback address, holding
`manifest.json` and the platform packages directly.
After a swap the new version is watched for 10 minutes; if it fails to start or quickly crashes, the previous
install is restored and that version is no longer adopted automatically. Progress goes to
`~/.summon/run/upgrade.log`; check status with `summon doctor`.

## Edit safely

1. Confirm the field in this guide.
2. Edit global config.yaml or the relevant agent.yaml.
3. Wait for next turn/reconnect or restart only as required, then verify actual behavior.
4. Run summon doctor. Preserve prior values and restore affected fields on failure.
   If ~/.summon is a Git repository, inspect git -C ~/.summon diff.

Menu Bar Settings and the daemon row write the same machine fields through summon menubar set
and validate readback: sentinel, upgrade.auto, document_comments_enabled,
cot_visible/hide_thinking/cot_tool_details/badge_effort, idle_ttl_secs/idle_retire_secs,
show_counts, and autostart. summon menubar settings lists
values and agent overrides.
