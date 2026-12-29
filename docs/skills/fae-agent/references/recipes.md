# FAE Agent 配置配方

以下配方只使用 `fae` 命令和 Agent 配置文件。

## 1. 创建默认 Agent

初始化：

```bash
fae init
```

确保 `~/.fae/agents/fae_prompt.txt` 存在，然后启动：

```bash
fae
```

直接提交任务：

```bash
fae "summarize the current workspace"
```

`fae init` 会创建 `fae_config.json`，但不会创建或覆盖 prompt。安装程序通常会提供默认
`fae_prompt.txt`；若不存在，需要手工创建。

## 2. 创建专用审查 Agent

生成基础配置：

```bash
fae init --agent-id reviewer --model gpt-5
```

创建 `~/.fae/agents/reviewer_prompt.txt`：

```text
You are a focused code reviewer.

Inspect relevant files before reporting findings.
Prioritize correctness, regressions, security, and missing tests.
Report findings by severity with precise file references.
Do not modify files unless the user explicitly asks for fixes.
```

将 `reviewer_config.json` 中的能力缩减为只读：

```json
{
  "tools": ["read_file", "list_directory"],
  "skills": [
    {
      "type": "name",
      "value": "fae-agent"
    }
  ],
  "mcp_servers": [],
  "sub_agents": []
}
```

运行：

```bash
fae agent --agent-id reviewer "review the current workspace"
```

## 3. 创建可修改文件的实现 Agent

初始化：

```bash
fae init --agent-id implementer --model gpt-5
```

在 `implementer_config.json` 中保留：

```json
{
  "tools": [
    "execute_command",
    "read_file",
    "write_file",
    "list_directory",
    "apply_patch"
  ]
}
```

在 `implementer_prompt.txt` 中明确：

```text
Inspect the repository before editing.
Keep changes scoped to the request.
Use existing project conventions.
Verify the result with the project's standard checks.
Never discard unrelated user changes.
```

启动：

```bash
fae agent --agent-id implementer
```

## 4. 修改模型参数

直接编辑 `<agent-id>_config.json` 的 `model`；自动压缩默认开启并使用主模型。
可用同级的 `compression` 自定义预算；示例的压缩窗口应改为部署模型的实际值：

```json
{
  "model": {
    "model": "gpt-5",
    "image_detail": "auto",
    "history_turns": 10,
    "max_completion_tokens": 8192,
    "temperature": 0.1,
    "max_tool_iterations": 12
  },
  "compression": {
    "trigger_compression_size": 64000,
    "max_context_tokens": 16000
  }
}
```

这个示例省略了 `compression.model`，因此压缩复用 `model.model`。如果升级前的配置仍有
`model.compression_model` 或 `model.trigger_compression_size`，先从 `model` 中删除旧字段，
再把需保留的值填入新块；若要关闭自动压缩，则设置 `"compression": null`。见[配置字段参考](agent-api.md#compression-字段)。

验证：

```bash
fae agent --agent-id reviewer "Reply with your role in one sentence."
```

这个短请求验证配置可以加载、主模型可用。要验证压缩，使用有足够历史的测试会话，使主模型
请求的估算输入超过阈值，再观察 TUI 是否出现 `Compressing context` 与 `Context compressed`。

若只想更换模型且接受重置整个 config，可使用：

```bash
fae init --agent-id reviewer --model gpt-5 --force
```

`--force` 会重新启用全部内置工具、重新收集已安装 Skill，并重置其他 config 字段。prompt 保持
不变。

## 5. 创建任务清单 Agent

需要 Agent 在一次运行中跟踪多步任务时，在 config 中启用 `todo`：

```json
{
  "tools": ["read_file", "execute_command", "todo"]
}
```

在 prompt 中明确任务清单的维护时机：

```text
Use the todo tool for tasks with multiple concrete steps.
Create all concise todos in one batch before execution.
Mark each todo completed immediately after the step succeeds.
Query the list before reporting final completion.
```

`todo` 数据按外层 todo 编排的 `plan_id` 保存在
`<FAE_HOST>/session/<agent-id>/<user-id>/todo/<plan-id>.json`。子步骤沿用同一归属；
并发计划各自维护任务。通过
`SingleAgentEnv::with_mode("todo")` 可以启用自动 todo 模式：先规划，再逐项执行，最后总结。
todo 模式要求 Agent 配置的 `tools` 包含 `todo`。

## 6. 添加或删除 Skill

使用仓库提供的 `fae-agent`、`fae-workflow` Skill 时，保留完整目录及 `references/`。
仓库安装脚本会复制这些文件。手工部署可以将目录复制到 `<FAE_HOST>/skills/`，再按名称配置；
也可直接在配置中使用仓库内 `SKILL.md` 的绝对路径。已有 Agent 需手动更新 `skills`。

按名称添加：

```json
{
  "skills": [
    {
      "type": "name",
      "value": "fae-agent"
    },
    {
      "type": "name",
      "value": "fae-workflow"
    }
  ]
}
```

按路径添加：

```json
{
  "skills": [
    {
      "type": "path",
      "value": "/workspace/docs/skills/domain-review/SKILL.md"
    }
  ]
}
```

保留 `read_file`、`execute_command` 或 `execute_python` 之一供 Agent 读取 Skill。
修改后验证正文和引用都能读取：

```bash
fae agent --agent-id reviewer "Read the fae-agent skill and its Lark gateway reference; report the command that checks credentials."
```

若按名称加载失败，先确认 `${FAE_HOST:-~/.fae}/skills/<skill-name>/SKILL.md`；
此文件不存在时还会检查 `$HOME/.agents/skills/<skill-name>/SKILL.md`。删除 Skill 时同时删除
config 中对应项。

## 7. 添加 MCP

先在 `${FAE_HOST:-~/.fae}/mcp/` 下准备包含 `mcpServers` 的 MCP 配置，再把 server 名加入
Agent config：

```json
{
  "mcp_servers": ["maps", "issue-tracker"]
}
```

启动并验证：

```bash
fae agent --agent-id reviewer "List the MCP tools available to you."
```

若启动失败，检查 Agent config 中的名称是否与 MCP 配置的 `mcpServers` key 完全一致。

## 8. 为不同任务隔离会话

为不同职责分别准备 Agent 配置（以下仅展示 `agent` 区段）：

```json
{
  "agent": {
    "name": "assistant",
    "desc": "Handles general daily tasks.",
    "user_id": "master",
    "session_id": "daily",
    "metadata": {}
  }
}
```

发布审查 Agent：

```json
{
  "agent": {
    "name": "release-reviewer",
    "desc": "Reviews releases for correctness and regressions.",
    "user_id": "master",
    "session_id": "release-review",
    "metadata": {}
  }
}
```

Agent TUI 不传 session ID 时固定打开或创建 `default`，不会按任务生成新 ID。
在 TUI 内用 `/session new` 为新任务创建独立会话；如果 `default` 已被另一个 Agent 占用，
请用 `--session-id` 连接目标 Agent 的已有会话，或用独立的 `--fae-home` 打开另一个 TUI。

配置里的 `session_id` 不选择 CLI 会话，`user_id` 也不能覆盖宿主身份。
在 TUI 用 `/status` 取得实际 ID，再恢复同一任务：

```bash
fae agent --agent-id assistant --session-id <existing-daily-id>
fae agent --agent-id release-reviewer --session-id <existing-review-id>
```

未知 ID 返回 `404`，不能通过此参数创建指定 ID；Agent 目标不匹配会冲突。
在空闲 TUI 用 `/session new` 随机新建会话，或用 `/session new review-42` 打开或创建指定 ID（保留已有历史）。
用 `/session id=<id>` 只切换已有会话。
需要无历史上下文时，将 `history_turns` 设为 `0`。

## 9. 使用自定义 FAE Home

创建隔离 Agent：

```bash
fae --fae-home /tmp/fae-review init --agent-id reviewer --model gpt-5
```

在 `/tmp/fae-review/agents/` 下准备 `reviewer_prompt.txt` 并修改 config，然后运行：

```bash
fae --fae-home /tmp/fae-review agent --agent-id reviewer
```

`--fae-home` 同时影响 Agent、Skill、MCP 和 session 的加载位置。创建和运行必须使用同一目录。

## 10. 使用显式 Config 和 Prompt

不按 Agent ID 加载时，同时传入两个文件：

```bash
fae agent \
  --agent-config /workspace/config/reviewer.json \
  --agent-prompt /workspace/config/reviewer.txt \
  "review this workspace"
```

适合临时实验或配置文件不在 FAE home 的场景。只传其中一个参数会被拒绝。

## 11. 调整 Prompt

当 Agent 能运行但行为不符合预期时，优先调整 prompt：

- 回答过长：规定输出结构和最大条目数。
- 未检查文件：要求先读取证据，再给结论。
- 随意修改：要求仅在用户明确授权后编辑。
- 不使用工具：说明哪些场景必须调用哪个能力。
- 输出不稳定：规定固定标题、字段或排序。

每次只改一个行为约束，并用相同请求复测：

```bash
fae agent --agent-id reviewer "review the current workspace"
```

不要通过堆叠重复、冲突或空泛的规则修正 prompt。

## 12. 最小验证顺序

先验证配置和模型：

```bash
fae agent --agent-id reviewer "Reply with OK only."
```

再验证只读工具：

```bash
fae agent --agent-id reviewer "List the current directory using a tool."
```

再验证 Skill：

```bash
fae agent --agent-id reviewer "List the skills available to you."
```

最后验证 MCP：

```bash
fae agent --agent-id reviewer "List the MCP tools available to you."
```

逐层验证能快速区分 config、模型、Tool、Skill 和 MCP 问题。

## 13. 排错清单

### 找不到 Config 或 Prompt

- 检查 `FAE_HOST` 或 `--fae-home`。
- 检查文件名是否为 `<agent-id>_config.json` 和 `<agent-id>_prompt.txt`。
- 检查两个文件是否都位于 `<home>/agents/`。
- 显式路径模式下，检查两个参数是否同时提供。

### Config 解析失败

- 检查 JSON 逗号、引号和括号。
- 检查是否保留 `agent` 和 `model` 两个完整对象。
- 检查 `skills` 是否使用 `{"type","value"}`，而不是纯字符串。
- 检查 `agent.name` 是否与运行时 Agent ID 相同。
- 检查 `model.max_tool_iterations` 是否大于 0。开启自动压缩时，检查 `compression`
  的预算字段是否为正数，且实际窗口能放下提示和摘要预留。

### 模型不可用

- 检查 `model.model` 是否是当前服务支持的名称。
- 检查模型服务所需环境变量和凭据。
- 使用最小请求排除 prompt 或工具调用影响。

### 压缩时提示内容过大

- 本轮输入过大时，拆分输入后重试。
- 读取文件或查询产生过大工具结果时，缩小范围、分页读取或换一个工具。
- 检查 `compression.max_context_tokens` 是否与实际使用的压缩模型一致。
  `model.max_context_tokens` 只用于显示主模型的上下文占比。

### Tool 不可用或未被调用

- 检查工具是否出现在 `tools`。
- 检查工具名是否拼写正确。
- 检查模型是否支持工具调用。
- 在 prompt 中明确该任务何时必须使用工具。
- 检查是否达到 `max_tool_iterations`。

### Skill 不可用

- 名称模式下检查 `<home>/skills/<name>/SKILL.md`。
- 路径模式下检查路径是否指向 `SKILL.md` 或 Skill 目录。
- 检查 Skill 依赖的 Tool 或 MCP 是否也已配置。

### MCP 不可用

- 检查 `mcp_servers` 名称和 MCP 配置 key。
- 检查本地命令或远程 URL 是否可用。
- 检查认证配置，但不要在日志或共享文件中暴露 token。

### 历史不符合预期

- 用 `/status` 检查实际用户、Session ID 和目标；config 中的用户与会话字段会被宿主覆盖。
- 检查是否省略了 `--session-id`：Agent TUI 使用 `default`，非交互模式创建新会话；恢复其他会话须传已有 ID。
- 检查 `history_turns` 是否为 0 或过小。
- 检查运行时是否使用了不同的 `--fae-home`。
- `/clear` 只清空界面，不会删除持久化历史。
