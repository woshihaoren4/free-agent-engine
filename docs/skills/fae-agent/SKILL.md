---
name: fae-agent
description: Configures FAE agents and Feishu. Use for fae init, local or cloud sub-agents, Plan Mode (/plan), models, prompts, tools, timers, skills, MCP, sessions, or gateway setup and troubleshooting.
---

# FAE Agent

使用本 Skill 通过 `fae` 命令和配置文件创建、修改、运行或排查 FAE Agent 及飞书 Lark 网关。

## 核心原则

- 默认使用 `fae init` 创建 Agent，不编写代码。
- 使用 `<agent-id>_config.json` 管理模型、会话、工具、Skill 和 MCP。
- 用户长期记忆保存在 `<FAE_HOST>/memory/<user-id>.jsonl`，由 `memory_update` 工具维护。
- 任务清单由 `todo` 工具维护，并保存在
  `<FAE_HOST>/session/<agent-id>/<user-id>/todo/<plan-id>.json`，按外层 todo 编排计划隔离。
- 使用 `<agent-id>_prompt.txt` 管理 Agent 的角色、行为和输出要求。
- Agent 本地运行和验证使用 `fae agent`；飞书接入配置与操作使用 `fae lark`。
- 需要先审阅方案时，在 TUI 或飞书发 `/plan <需求>`；需要规划后立即执行时用 `/todo <需求>`。
  不要把 `plan` 写入 Agent 配置的 `tools`，它由规划轮自动挂载。
- 不传 `--session-id` 时，Agent TUI 打开或创建 `default` 会话，带 prompt 的非交互模式则创建新会话。
  用已有 ID 选择其他会话；config 中的 `agent.session_id` 不选择 CLI 会话。
- 每次 Execution 固定定义、工作区和插件快照；修改 config 或 prompt 后，
  下一次执行重新加载，当前执行及其子调用继续使用原快照。
- Lark 网关使用独立的 `<FAE_HOST>/lark.config`；处理网关任务时先阅读
  [references/lark-gateway.md](references/lark-gateway.md)。
- 本 Skill 只处理 Agent 与网关命令及配置，不展开底层实现。

## 标准流程

1. 确定 Agent ID、模型、职责、会话隔离要求和所需能力。
2. 使用 `fae init` 生成基础配置：

```bash
fae init --agent-id reviewer --model gpt-5
```

3. 编辑 `${FAE_HOST:-~/.fae}/agents/reviewer_config.json`，只保留 Agent 实际需要的 Tool、
   Skill 和 MCP。只有用户明确要求联网搜索时才在 `tools` 中配置 `volcengine_search`；
   如果旧版 `fae init` 生成的配置包含该工具，创建时应移除。配置 Skill 时保留
   `read_file`、`execute_command` 或 `execute_python`，用于读取 Skill 正文及其引用。
4. 创建或修改 `${FAE_HOST:-~/.fae}/agents/reviewer_prompt.txt`，写清角色、边界、工作步骤和
   输出要求。
5. 使用 `fae agent` 启动并验证：

```bash
fae agent --agent-id reviewer
fae agent --agent-id reviewer "review this workspace"
```

6. 根据实际输出调整 config 或 prompt，再次用同一命令验证。

若任务是接入或管理飞书网关，按 Lark 参考文件执行 `fae lark init`、配置凭据和 Agent、
`fae lark check`、`fae lark check --online`，再按任务要求启动及检查状态。
修改网关配置后重启网关；`fae lark stop` 只停止网关，主服务仍会运行。

自定义 home：

```bash
fae --fae-home /path/to/fae-home init --agent-id reviewer --model gpt-5
fae --fae-home /path/to/fae-home agent --agent-id reviewer
```

## 文件约定

Agent ID 为 `reviewer` 时，默认加载：

```text
${FAE_HOST:-~/.fae}/agents/reviewer_config.json
${FAE_HOST:-~/.fae}/agents/reviewer_prompt.txt
```

Agent ID 必须是单个非空路径组件。配置中的 `agent.name` 必须与 Agent ID 一致。

`fae init`：

- 创建 Agent config 及所需的 home 子目录。
- 启用默认内置工具，不包含 `volcengine_search`；`agent` 和 `workflow` 由资源列表单独挂载。
- 收集当前 `<FAE_HOST>/skills/*/SKILL.md` 对应的已安装 Skill。
- 已有 config 默认不会覆盖；使用 `--force` 才会替换。
- 不创建也不覆盖 prompt。自定义 Agent 必须准备对应的 prompt 文件。

## 最小配置

```json
{
  "agent": {
    "name": "reviewer",
    "desc": "Reviews code changes for correctness and regressions.",
    "user_id": "master",
    "session_id": "review-session",
    "metadata": {}
  },
  "model": {
    "model": "gpt-5",
    "image_detail": "auto",
    "history_turns": 10,
    "max_completion_tokens": 65536,
    "temperature": 0.2,
    "max_tool_iterations": 128
  },
  "prompt_sections": [],
  "tools": ["read_file", "memory_update", "todo"],
  "skills": [
    {
      "type": "name",
      "value": "fae-agent"
    }
  ],
  "mcp_servers": [],
  "sub_agents": [],
  "workflows": []
}
```

自动上下文压缩默认开启并复用主模型，默认压缩预算为 128,000 token。在与 `model` 同级的
`compression` 块中可指定压缩模型，并用 `max_context_tokens` 填写实际输入与输出总上限。
将整个 `compression` 设为 `null` 可关闭。升级时删除 `model` 中的旧压缩字段；
如需保留自定义模型或阈值，将它们迁移到新块。

Prompt 文件保存长期指令，运行时包装为 `<setting>`；模型请求还可包含能力目录、`<runtime>`、
`<Workspace>` 和 `<UserMemory>`。会话历史作为独立消息进入请求。需要自定义区段时，在
`prompt_sections` 中配置小写英文 `tag` 与 `text`；冲突时按区段的 `priority` 判断。

## 配置子 Agent

编辑**父 Agent** 的 `<agent-id>_config.json`，把 `sub_agents` 放在 JSON 顶层。新增或改写条目时使用带 `type` 和 `id` 的对象：

```json
{
  "sub_agents": [
    {"type": "local", "id": "local-reviewer"},
    {
      "type": "cloud",
      "id": "researcher",
      "addr": "ws://192.0.2.10:80",
      "desc": "查询资料并返回来源",
      "token": "",
      "workspace": "/srv/research"
    }
  ]
}
```

- `local` 只填写 `type` 和 `id`。该 ID 对应本地 `<FAE_HOST>/agents` 下的 Agent，子 Agent 自己的 `agent.desc` 必须非空。
- `cloud` 必填 `type`、`id`、`addr` 和非空 `desc`。`id` 是远端 Agent 的真实 ID；`addr` 使用 `ws://host:port` 或 `wss://host:port`，无需拼接会话路由。`token` 省略或设为 `""` 时，读取运行父 Agent 的进程环境变量 `FAE_TUI_TOKEN`。
- `workspace` 仅用于 `cloud`。填写时必须是远端已存在的绝对目录，只覆盖本次执行；省略、设为 `null` 或留空时使用远端会话的默认工作区。
- 同一数组中的 `id` 不可重复，本地条目不可指向父 Agent 自身。兼容旧配置中的 ID 字符串；生成或更新的条目用对象格式。无需在 `tools` 中手动添加 `agent`。

配置后运行父 Agent，给它一个需要委派给指定子 Agent 的小任务，确认收到子 Agent 的结果。字段规则见 [Agent API](references/agent-api.md#子-agent-字段)。

## 修改策略

- 改模型或上下文：编辑 `model`。
- 改 Agent 的简短职责说明：编辑 `agent.desc`。本地委派读取此字段；远程委派读取父配置中 `cloud` 条目的 `desc`。
- 改身份或输出风格：编辑 prompt，避免把行为规则散落到 config。
- 改会话隔离：创建新会话；继续已有上下文时使用 `--session-id <existing-id>`。
  用户身份由宿主认证确定，Agent config 不能覆盖它。
- 增减内置工具：修改 `tools`，使用实际注册的工具名。
- 允许 Agent 维护当前用户长期记忆：在 `tools` 中保留 `memory_update`。
- 允许 Agent 跟踪当前运行中的任务进度：在 `tools` 中保留 `todo`。
- 允许 Agent 创建 Cron 定时任务：在 `tools` 中保留 `timer`；每次触发启动新会话。
- 用户明确要求 Agent 联网搜索时：在 `tools` 中加入 `volcengine_search`，主服务需设置环境变量
  `ARK_WEB_SEARCH_APIKEY`。
- 增减 Skill：修改 `skills`，按名称或路径配置。
- 增减 MCP：修改 `mcp_servers`，名称必须与 home 下 MCP 配置一致。
- 更新飞书用户白名单：使用 `fae lark whitelist add <open_id>...`、
  `remove <open_id>...` 或 `set [open_id...]`，保存配置并立即更新运行中的网关，无需重启。
  手工修改 `user_id_whitelist` 后执行 `fae lark whitelist reload`；
  完整模式与生效范围见 [references/lark-gateway.md](references/lark-gateway.md)。
- 改飞书应用、接入 Agent、工作区或网关执行参数：编辑 `lark.config`，
  按 Lark 参考文件校验并重启网关。
- 增减子 Agent：按[配置子 Agent](#配置子-agent)修改父配置的 `sub_agents`。
- 增减 Workflow：修改 `workflows`，使用 `<FAE_HOST>/workflows` 下的 Workflow ID；对应
  workflow 必须提供非空 `desc`，其 ID 和说明会加入模型 prompt。
- `agent` 和 `workflow` 工具由对应配置自动挂载，不要写入 `tools`。
- 重新生成完整 config：

```bash
fae init --agent-id reviewer --model gpt-5 --force
```

`--force` 会重置 config 中的手工修改，但不会覆盖 prompt。使用前先确认确实需要重新生成。

## 按需阅读

- 配置字段、文件加载、命令参数和能力规则：
  [references/agent-api.md](references/agent-api.md)
- 创建、修改、复制、Skill、MCP、会话和排错配方：
  [references/recipes.md](references/recipes.md)
- 飞书应用权限、Lark 网关配置字段、启停、话题会话、白名单和排错：
  [references/lark-gateway.md](references/lark-gateway.md)

如果任务主要是创建多节点图、条件、并行、循环或父子流程，应改用 `fae-workflow` Skill。

## 排错顺序

1. 检查实际 `FAE_HOST` 或 `--fae-home`。
2. 检查 config 与 prompt 文件名是否匹配 Agent ID。
3. 检查 `agent.name`、模型名和数值字段是否合法。
4. 检查 Tool、Skill 和 MCP 名称是否真实存在。
5. 使用 `fae agent --agent-id <id> "reply with OK"` 做最小运行验证。
6. 根据错误定位配置加载、模型连接、能力路由或会话历史问题。

恢复会话时若返回 `404`，检查是否使用同一 home、用户和已存在的 session ID；
目标冲突时检查该会话是否绑定当前 Agent。执行忙时不能再 start 或修改会话配置，
应补充当前执行或等待其完成。具体命令见 Agent API 参考。

网关问题按 Lark 参考文件检查 `lark.config`、离线/在线校验、网关与主服务状态以及
`<FAE_HOST>/lark/gateway.log`。
