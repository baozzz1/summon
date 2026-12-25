# RFC：`before_prompt` hook

状态：随实现一起提交，待评审。

## 要解决的问题

用户现在没有办法在消息交给模型之前插入自己的处理。想改写一段内容、直接答掉某类消息，或在条件不满足时不让消息进模型，都只能改 summon 本身。

CLI 自带的 hook 补不上这个位置。以 Claude Code 的 `UserPromptSubmit` 为例：它能拦截和追加内容，但不能替换用户输入，超时或出错时默认放行；而且每个 CLI 的机制不同，换一个 backend 就要重做。

summon 是所有消息的必经之处，适合提供一个与 backend 无关的 hook。

## 目标

- 消息交给模型之前，运行用户在本机配置的命令。
- 命令可以放行、替换内容，或直接回复而不经过模型。
- Claude、Codex、Cursor 等所有 backend 行为一致。
- 默认按失败关闭处理：命令出错时，消息不进模型。
- 不配置时，行为与现在完全相同。

## 接口

### 配置

写在 `agent.yaml`，按 agent 生效：

```yaml
hooks:
  before_prompt:
    - command: ./hooks/check.sh
      matcher: '工单 #\d+'
      timeout: 60
      on_failure: block
      status_message: 正在处理，请稍候
```

| 字段 | 含义 |
| --- | --- |
| `command` | 必填。由 `/bin/sh -c` 执行，工作目录是该 agent 的目录 |
| `matcher` | 正则。正文或引用的消息命中才运行；省略则每条都运行 |
| `timeout` | 秒，1 到 1800，默认 60 |
| `on_failure` | `block`（默认）或 `allow` |
| `status_message` | 运行超过 3 秒时发到会话里的提示；省略则不发 |

写错字段名、正则无效、取值越界都算配置错误，整份 `agent.yaml` 不会加载：运行中的会话沿用上一份有效配置，重启后这个 agent 不会上线。不能悄悄忽略，否则用户会以为 hook 在跑，而消息已经直接进了模型。

配置只能在本机改，因为能改它就等于能在这台机器上执行任意命令。飞书的 `/set` 没有这一项；从飞书登录的控制台在原文模式里也不能改，与现有的只读项同一套检查。

### 输入

命令从 stdin 读到一个 JSON 对象：

```json
{
  "hook_event_name": "before_prompt",
  "agent": "arcadia",
  "chat_id": "oc_x",
  "chat_type": "group",
  "message_id": "om_x",
  "sender": {"name": "张三", "open_id": "ou_x", "is_bot": false},
  "origin": "human",
  "prompt": "处理工单 #42",
  "quote": {"message_id": "om_y", "text": "被引用的正文", "attachments": []},
  "attachments": ["/绝对路径/1-a.txt"]
}
```

- `origin`：`human`、`bot`、`schedule`、`event`、`sentinel`、`slash`、`internal`。
- `quote`：没有引用时为 `null`。`quote.text` 为 `null` 表示有引用但正文没取到。
- `attachments`：已下载到本机的文件路径。下载失败的不列出，模型同样看不到。
- 字段以后只增不改。

### 输出

命令以退出码 0 结束，并在 stdout 写一个 JSON 对象，三选一：

```json
{"decision": "allow"}
{"decision": "replace", "prompt": "新的正文"}
{"decision": "reply", "text": "直接发回会话的内容"}
```

- `replace` 同时换掉正文、引用和附件，模型只看到 `prompt`。它只当普通文本，以 `/` 或 `!` 开头也不会被当成命令。
- `reply` 不经过模型，结束这条消息的处理。

以下都算失败，按 `on_failure` 处理：起不来、超时、非 0 退出、被信号终止、输出不是上面三种之一、`prompt` 或 `text` 为空、输出超过 1 MiB。`block` 会把失败类别告诉用户；命令的输出不会发进会话。

### 多条 hook

按书写顺序逐条运行。前一条 `replace` 的内容就是后一条看到的正文，`matcher` 也按当时的内容判断。遇到 `reply` 或 `block` 即停止。

## 覆盖范围

判断标准是「这段文字会不会交给模型」：

- 经过：普通消息、定时任务、事件续接、`/goal <目标>` 这类会开一轮的命令、`/compact <说明>`、`!` 直通、未知的 CLI 命令、运行中追加的消息。
- 不经过：`/reset`、`/stop` 等由 summon 自己处理的命令；会被拒绝或静默丢弃的消息。

以下入口本次不覆盖：

- 对 `summon ask`、选择菜单的回答。
- 飞书文档评论的起草。
- 直接在终端里输入的内容。
- 本机命令行发起的注入。

## 行为细节

**执行时机。** hook 在消息标记为「已开跑」之前运行。已开跑的消息在重启后不会自动重来，只会留一张恢复卡；hook 可能跑很久，放在标记之后，期间重启就要用户手动恢复。代价是同一条消息的 hook 可能运行不止一次，命令应按 `message_id` 去重。

**等待期间。** 同一会话的后续消息排队，其他会话不受影响。`/stop`、`/new`、退出会话、撤回消息都会立即结束 hook 及其子进程：先发 SIGTERM，2 秒后 SIGKILL。

**运行中追加的消息。** summon 默认把同一个人追加的消息并进正在跑的那一轮。命中 hook 的消息改为排到下一轮，没有命中的照旧并入。

**重启后的重投。** Claude 会话接管失败时，summon 会重投原文。上一次的裁决没有保存，直接重投会绕过 hook，所以命中 hook 的消息改发恢复卡，由用户确认后重新走一遍。

**引用 hook 的回复。** 引用 agent 自己的消息时，summon 只给一个简短指代，因为内容已经在模型的上下文里。hook 直接发出的回复不满足这个前提，引用时给全文。每个 agent 记住最近 200 条。发送失败后由补发队列送达的那条不在其中，引用时仍只有指代。

**运行环境。** 命令只拿到系统基线环境变量（`PATH`、`HOME`、代理等），不含飞书凭据和 `SUMMON_*`。

**诊断。** daemon 日志只记录是哪条 hook、裁决种类和用时。命令的 stderr 写到 agent 状态目录的 `hooks/<会话>.stderr`，仅本人可读，每次运行覆盖。

## 考虑过的其他做法

- **复用各 CLI 的 hook。** 能力不一致，且缺少替换和默认拦截。
- **沿用 `UserPromptSubmit` 这个名字。** 两者的约定不同：这里能替换、逐条执行、失败默认拦截。同名会让人误以为可以直接搬用。
- **做成常驻服务或插件接口。** 需要额外定义生命周期和协议版本。命令加 JSON 已经够用，也容易在本机单独测试。
- **放在 dispatcher。** dispatcher 负责所有会话的派发，在那里等待一个命令会卡住其他会话。

## 兼容性

`hooks` 是新增的可选字段。旧版本 summon 会忽略它，因此降级后 hook 不会运行。
