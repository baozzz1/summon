# Troubleshooting

Symptoms, checks, and fixes in common order. Start with actions users can run themselves.

## Bot does not reply in Feishu

1. App published? Open Platform → app → Version Management & Release must have a
   published version, or the bot cannot be found or receive messages.
2. Event subscriptions correct? Use **Long connection** and add `im.message.receive_v1`.
   This is a common omission.
3. Daemon running? `summon daemon status`, then `summon daemon start` if absent.
4. Access lists? agent.yaml allowed_users/operators may block the user. Group operations
   fail closed; with both empty, group-scoped operations separately allow the app owner.
   Add new users to the appropriate list.
5. Run `summon doctor`, then look for the chat's inbound records in `~/.summon/run/daemon.log`.

## Card stays in progress

A common cause is a background Bash task whose completion notification was not recognized.
Claude notification formats have changed; older summon versions may wait indefinitely.
Upgrade ({{upgrade_fix}}). Temporarily finish the turn explicitly or have the user
send `/stop`, then restart the request.

## “Only authorized users may operate”

The operation (exit, quota display, model etc.) needs operate permission.
Add the user's union_id (preferred across apps) or open_id to agent.yaml operators;
saving applies immediately. Onboard captures IDs during verification, or uses app owner when skipped.

For chat-only access use `feishu.chat_operators.<chat_id>`. Cross-chat effects such as
model defaults still require operators. Chat operators are not a sandbox boundary;
grant only to people trusted with this machine (see config).

## “This message was not passed to the model”

agent.yaml sets `hooks.before_prompt`; the command failed and `on_failure` is `block`.

1. Read the reason in the notice: timeout, exit code, invalid decision and so on.
2. Read the chat's `.stderr` file under `~/.summon/state/<alias>/hooks/` for the command's latest error output.
3. Fix it and have the user send the message again. The protocol is under `hooks.before_prompt` in `summon guide config`.

## Configuration has no effect

- Agent overrides take priority over global config.yaml.
- Misspelled fields may be silently ignored; check `summon guide config`.
- system_prompt_core is built-in; only system_prompt is overridable.
- Language is machine-wide, with immediate hot switching; auto uses `lark-cli config show`
  `.lang`, then the OS's first preferred language when absent/unavailable.

## macOS privacy prompts

When agent CLIs started by summon, or the tools they run, request privacy access such as speech
recognition, microphone, or Desktop/Documents/external volumes, macOS attributes the request to the
agent CLI: the prompt names the executable (`claude`, `codex`, `cursor-agent`, `agy`, ...) and the grant
appears under that entry in System Settings > Privacy & Security, not under summon
(`macos.agent_privacy_identity`, on by default).

- Grants previously given to summon (for example external volume access) do not carry over. Each CLI
  asks again the first time it needs the access.
- After a CLI upgrade that changes its path or signature, macOS may ask again.
- A CLI run by an interpreter such as node is shown as the executable actually running (for example `node`).
- To keep all agents on summon's grants, set `agent_privacy_identity: false` under `macos:` in
  `~/.summon/config.yaml`. It applies to the next agent launch; running sessions keep the old
  behavior until they exit.

## Session exited by itself

- idle_retire_secs (on by default, 86400s / 1 day): exit and resume next message, with a group receipt.
- timer_idle_retire_secs (on by default, 55 minutes): silent exit after a scheduled tail turn.
- Agent called summon session end: normal completion exits and adds a note/archive button to its reply.

Disable the relevant setting by setting it to 0 (idle_retire_secs also accepts explicit null).
Claude and Codex/Cursor/agy share these rules.

## Agent interrupted

/stop, daemon restart, or Interrupt stops the turn. Headless Codex/Cursor/agy soft-interrupts
only the turn (RPC preserves the resident session process; CLI Session stops the turn subprocess) and resumes context on the next message. Claude tmux session remains.
Do not resend the previous reply after interruption; read the user's new message first.

## Task failed

Provider/execution failure sends a separate notice with its specific error text.
For `Selected model is at capacity. Please try a different model.`, choose another
available model with /model and restart. The notice does not switch or retry automatically.
Quota exhaustion and stream interruption use their own recovery cards. User interruptions
and graceful restart reattachments do not send generic failure cards. After a hard
crash, use recovery card choices; inspect daemon status and logs.
Claude API errors reach the chat whether they land before or after the turn ends: a stream
interruption (`API Error: The response stopped arriving…` and similar) sends the stream
interruption card with a Continue button and keeps the partial reply already sent. If the
session is not at an empty prompt when Continue is tapped, nothing is sent and the chat gets
a reply saying why: while a turn is still running, tap it again afterwards or send "Continue"
in the chat to queue it; on a menu, a panel, unsent text, or an unrecognized screen, sort
it out with `summon agents attach` first. Other errors send a failure notice with the original text.
Errors that appear after the turn has ended are sent by the session mirror
(`messaging.session_mirror`); with the mirror off, only errors read during the turn are sent.
A subagent's API error sends a separate "Subagent hit an API error" notice naming the subagent,
the error category, and the original text. It does not end the main agent's turn and has no
Continue button. It is sent during the turn, after the turn ends, and for turns started from the
terminal, regardless of the mirror setting. Errors written before the daemon started are not sent.

## Give material to a maintainer

Ask the user to send /summon-export in the affected session. The private diagnostics
archive has no conversation content and can be forwarded. If content is needed,
/summon-export full provides a local download card; the user reviews before sharing.
Agents may export current session with `summon session export --turn-id <current credential>`
and give the user the archive's absolute path.

## General health check

`summon doctor` checks tmux, CLI dependencies, credentials, and session state, and
suggests concrete fixes. Start there when uncertain.
