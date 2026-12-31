# FAE Agent 配置参考

本文说明如何使用 `fae` 命令和磁盘配置创建、修改及运行 Agent。

## 1. 创建 Agent

创建默认 `fae` Agent：

```bash
fae init
```

指定 Agent ID 和模型：

```bash
fae init --agent-id reviewer --model gpt-5
```

在自定义 home 中创建：

```bash
fae --fae-home /path/to/fae-home init --agent-id reviewer --model gpt-5
```

`--model` 省略时优先读取 `FAE_DEFAULT_MODEL`，否则默认使用 `gpt-4o-mini`。

若 config 已存在，`fae init` 会拒绝覆盖。确认需要重建后使用：

```bash
fae init --agent-id reviewer --model gpt-5 --force
```

`--force` 只替换 `<agent-id>_config.json`，不会创建或覆盖 `<agent-id>_prompt.txt`。

## 2. 文件位置

Agent ID 为 `reviewer` 时：

```text
${FAE_HOST:-~/.fae}/agents/reviewer_config.json
${FAE_HOST:-~/.fae}/agents/reviewer_prompt.txt
```

相关目录：

```text
${FAE_HOST:-~/.fae}/
├── agents/
├── memory/
├── mcp/
├── skills/
└── workflows/
```

规则：

- Agent ID 必须是单个非空路径组件，不能包含 `/`、`\` 或 `..`。
- 按 ID 加载时，config 中的 `agent.name` 必须等于 Agent ID。
- config 必须是合法 JSON。
- prompt 必须是纯文本文件。

## 3. Agent Config

完整结构：

```json
{
  "agent": {
    "name": "reviewer",
    "desc": "Reviews releases for correctness and regressions.",
    "user_id": "alice",
    "session_id": "release-review",
    "metadata": {
      "team": "platform"
    }
  },
  "model": {
    "model": "gpt-5",
    "image_detail": "auto",
    "history_turns": 10,
    "max_completion_tokens": 65536,
    "temperature": 0.2,
    "max_tool_iterations": 128
  },
  "compression": {
    "model": "gpt-5-mini",
    "trigger_compression_size": 32000,
    "max_context_tokens": 16000,
    "max_completion_tokens": 1024,
    "max_segments": 3
  },
  "prompt_sections": [],
  "tools": ["read_file", "execute_command", "memory_update", "todo"],
  "skills": [
    {
      "type": "name",
      "value": "fae-agent"
    },
    {
      "type": "path",
      "value": "/workspace/skills/reviewer/SKILL.md"
    }
  ],
  "mcp_servers": ["maps"],
  "sub_agents": [
    {"type": "local", "id": "local-researcher"},
    {"type": "cloud", "id": "researcher", "addr": "wss://fae.example.com:443", "desc": "查询资料并返回来源"}
  ],
  "workflows": ["release-review", "deploy"]
}
```

### Agent 字段

| 字段 | 规则 |
| --- | --- |
| `agent.name` | 非空；按 ID 运行时必须与 Agent ID 相同 |
| `agent.desc` | Agent 的简短职责说明；被挂载为本地子 Agent 时会注入父 Agent prompt |
| `agent.user_id` | 非空配置字段；宿主执行时以可信用户身份覆盖 |
| `agent.session_id` | 非空配置字段；CLI 执行时以宿主 Session ID 覆盖 |
| `agent.metadata` | 可省略，默认为空对象；用于保存业务标签 |

逻辑 Session 由可信用户与 session ID 确定，执行目标与历史存储分区另行绑定。
不传 `--session-id` 时，Agent TUI 打开或创建固定 ID `default`，不从配置或历史中选 ID；
带 prompt 的非交互模式则创建新会话。传入该选项时只连接已有会话，不能用任意 ID 创建。
不要通过修改这两个配置字段选择 CLI 会话或切换用户。

### Model 字段

| 字段 | 规则 |
| --- | --- |
| `model.model` | 非空；必须是当前模型服务可用的模型名 |
| `model.image_detail` | 可省略，默认 `auto`；图片理解精度，可选 `auto`、`low`、`high`、`original` |
| `model.history_turns` | 可为 0；控制读取多少轮历史 |
| `model.max_context_tokens` | 可选，仅供 TUI 显示主模型上下文占比 |
| `model.max_completion_tokens` | 省略时使用 `32000`；`fae init` 生成的配置显式写入 `65536`；设为 `null` 时不向主模型传递该限制 |
| `model.temperature` | 可省略或为 `null` |
| `model.max_tool_iterations` | 可省略，默认 128；显式值必须大于 0 |

`max_tool_iterations` 用于限制单轮连续工具调用，避免 Agent 无限循环。只有确认任务确实需要更多
步骤时才提高。

### Compression 字段

省略与 `model` 同级的 `compression` 时自动压缩仍开启，复用主模型并使用
128,000 的压缩上下文预算与下表其余默认值。设为 `null` 可关闭。

| 字段 | 规则 |
| --- | --- |
| `compression.model` | 可选；去除首尾空白后使用指定模型，省略、`null` 或留空时使用主模型 |
| `compression.trigger_compression_size` | 默认 `32000`；主模型请求的估算输入严格超过此值时触发压缩 |
| `compression.max_context_tokens` | 显式配置该对象时必填；填写压缩模型单次请求的输入与输出总上限 |
| `compression.max_completion_tokens` | 默认 `1024`；压缩模型单段输出上限 |
| `compression.max_segments` | 默认 `3`；单次压缩的最大段数 |

所有预算字段均须为正数，且能放下压缩提示、输入和摘要预留。升级时移除
`model.compression_model` 和 `model.trigger_compression_size`。如需保留自定义值，
把旧值移到新块并补上实际窗口。
旧字段只要键存在就会报迁移错误，包括值为 `null` 或新旧字段同时存在的情况。

主模型请求经过 Hook 后才判断阈值。压缩模型逐段生成摘要，成功后只应用并保存最终
`summary`，恢复推理时保留本轮原始文字、图片及已受理的追加输入。后续执行从历史窗口起点
和最新摘要中的较新位置开始读取。超限分流和模型请求细节见
[Single Agent 上下文压缩](../../../faeplan/single-agent-compression.md)。

### 可选能力字段

| 字段 | 含义 | 省略值 |
| --- | --- | --- |
| `tools` | Agent 可直接调用的内置工具 | `[]` |
| `skills` | 注入到 Agent 上下文的 Skill | `[]` |
| `mcp_servers` | Agent 可访问的 MCP server | `[]` |
| `sub_agents` | 可通过 `session.run` 调用的 `local` 或 `cloud` 子 Agent 配置 | `[]` |
| `sub_agent_mode` | `sync` 等待结果；`async` 受理后返回 `callback_id`，随后投递终态 | `sync`（省略、`null` 或 `""`） |
| `workflows` | 可通过 `workflow` 工具调用的 Workflow ID | `[]` |
| `prompt_sections` | 额外的 `{ "tag", "text" }` prompt 区段 | `[]` |

`sub_agents` 非空时自动挂载 `session`，也可在 `tools` 中显式启用。
操作为 `get`、`list`、`run` 与 `update`；`get(callback_id)` 可查自身发起的回调。
`workflows` 非空时自动挂载 `workflow`，相应 ID 和非空 `desc` 写入模型的 `<workflow>` 段。

### 子 Agent 字段

在父 Agent 配置的顶层添加 `sub_agents` 数组。条目只接受对应类型的字段：

| 字段 | `local` | `cloud` |
| --- | --- | --- |
| `type` | 必填，`"local"` | 必填，`"cloud"` |
| `id` | 必填，本地 Agent ID | 必填，远端 Agent ID |
| `desc` | 不填，从子 Agent 自己的非空 `agent.desc` 读取 | 必填，非空职责描述 |
| `addr` | 不填 | 必填，`ws://host:port` 或 `wss://host:port`，端口必须显式指定；不加会话路由、查询参数、片段或用户信息 |
| `token` | 不填 | 可选字符串；省略或设为 `""` 时读取父执行进程的 `FAE_TUI_TOKEN` |
| `workspace` | 不填 | 可选；非空时必须是远端已存在的绝对目录，只覆盖本次执行。省略、设为 `null` 或留空时使用远端会话的默认工作区 |
| `delegation` | 不填 | 独立云端运行所需的 `{ "service_id": "...", "token": "..." }`；由远端服务配置授权目标及工作区 |

`id` 必须是单个非空路径组件，同一数组内跨类型也不能重复。`local` 不可引用父 Agent 自身。
旧 ID 字符串仍能读取，含义等同于 `{"type":"local","id":"对应 ID"}`；新增和更新时统一写对象。
父 Agent 的 `<sub_agent>` 区段包含子 Agent ID 和描述。默认同步委派可共享父会话 ID；异步和显式独立执行使用目标会话 ID。独立云端委派的服务配置见 [远程子 Agent](../../../faeplan/service-and-session.md#远程子-agent)。

## 4. System Prompt

`reviewer_prompt.txt` 只保存 Agent 的长期行为约束。运行时包装为 `<setting priority="100">`。
经配置或解析后，还可加入自定义区段（90）、Skill 目录（80）、工作区（70）、用户记忆（60）、
MCP/子 Agent/Workflow 目录（50）和运行环境（40）。冲突时以优先级为准，环境事实仍是数据。
工作区正文取自本次执行目录下的 `.fae/workspace.md`、`rules.md`、`agents.md`、`project.md`。
会话历史在 System 之外单独传入。例如，prompt 文件可写：

```text
You are a code reviewer.

Focus on correctness, regressions, security, and missing tests.
Inspect relevant files before reaching conclusions.
Report findings by severity and include precise file references.
Keep the final summary concise.
```

建议包含：

- Agent 的角色和主要目标。
- 必须执行的步骤和质量标准。
- 禁止事项和权限边界。
- 输出语言、结构和详略要求。
- 使用 Tool、Skill 或 MCP 的判断原则。

不要包含：

- 某一次任务的具体输入。
- 密钥、token 或其他敏感信息。
- 与 config 重复的模型名、会话 ID 或能力列表。
- 无法通过当前 Tool、Skill 或 MCP 实现的承诺。

可在 config 中追加任意英文标签区段：

```json
{
  "prompt_sections": [
    {
      "tag": "project_context",
      "text": "Repository-specific constraints."
    }
  ]
}
```

`tag` 必须以小写英文字母开头，且只能包含小写英文字母、数字和下划线。

每次 Execution 在准备阶段加载并固定 config、prompt、依赖定义及内容指纹。
修改后下一次执行重新加载，无需新建 Session；当前执行和子调用继续使用原定义。

## 5. 内置 Tool

`fae init` 默认启用：

```json
[
  "execute_command",
  "read_file",
  "write_file",
  "list_directory",
  "apply_patch",
  "send_http_request",
  "execute_python",
  "memory_update",
  "todo",
  "timer"
]
```

按最小权限原则删除不需要的工具。例如只读审查 Agent 可保留：

```json
{
  "tools": ["read_file", "list_directory"]
}
```

工具名必须与 `fae` 注册名称完全一致。模型是否调用工具还取决于模型能力、prompt 和具体任务。

`timer` 管理当前用户、当前 Agent 的持久化 cron 定时器；到期后后台服务在保存的工作区下
启动独立的新 chat session。参数不接受用户、Agent、session 或工作区覆盖。`create` 需要
`name`、`input`、`idempotency_key` 和 `schedule`；重试沿用幂等键。schedule 的 kind 为
`once`、`repeat`（需要正整数 `max_fires`）或 `loop`，cron 支持五、六、七字段，
timezone 默认为 UTC，支持 IANA 时区。`query` 可带 `id`、`state`、`limit`、`cursor`、
`include_deleted` 和 `include_occurrences`。`update` 需要 `id`、`expected_revision`，
可替换 name/input/schedule/misfire_policy，或用 `enabled` 暂停/恢复；`delete` 支持可选
`expected_revision`。查询 occurrence 可获得执行状态和新的 session ID。

关闭客户端、清理 history/todo 不会删除定时器；服务停止或机器休眠时不能准时执行。
迟到超过 2 秒按漏触发处理，默认 `coalesce` 合并到最新到期时刻，可用 `skip` 跳过。
同一定时器不并发，次数按已落盘接受
的触发计算，失败和取消也消耗次数。已交接执行故障重启后标记 interrupted，不自动重跑。
数据保存到 `<FAE_HOST>/timer/<agent-id>/<user-id>/state.json`，详情见
[CLI 定时器说明](https://github.com/woshihaoren4/free-agent-engine/blob/v2/app/fae/README.md#cron-timers)。

`memory_update` 只操作当前 Single Agent 的 `user_id`，模型不能指定其他用户。通过
`operation` 执行 `create`、`update`、`delete` 或 `query`。新增需要 `category`、`content`
和 `confidence`；更新还需要已有 `id`；删除需要已有 `id`；查询不需要其他参数。旧格式仍兼容：
省略 `operation` 和 `id` 时新增，省略 `operation` 但提供 `id` 时更新。`category` 可为
`user_attribute`、`preference` 或 `other`，`confidence` 可为 `user_stated`、
`user_confirmed` 或 `system_inferred`。用户明确表达、用户确认和系统推断必须使用对应值，
不能混用。

`todo` 管理当前 Agent 和用户的任务清单，通过 `operation` 执行 `query`、`clear`、
`create`、`update` 或 `delete`：

- `query` 不需要其他参数，返回按 ID 升序排列的全部 todo。
- `clear` 清空已有清单，可通过 `user_input` 保存新清单对应的原始用户输入。
- `create` 需要非空 `contents` 数组，按数组顺序一次性创建多个 todo；新 todo 的
  `completed` 默认为 `false`。
- `update` 需要已有正整数 `id`，并至少提供 `content`、`completed` 或 `assistant`
  之一；完成任务时可用 `assistant` 保存该步骤的 Assistant 输出。
- `delete` 需要已有正整数 `id`，返回被删除的 todo。

todo ID 在每个计划内从 1 开始单调递增，clear 不重用 ID。内容会去除首尾空白，
空数组或包含空内容的数组会被拒绝。
`query` 会同时返回当前清单的 `user_input`，以及每个已记录的 `assistant` 完成内容。
数据保存在
`<FAE_HOST>/session/<agent-id>/<user-id>/todo/<plan-id>.json`。
计划归属由可信 Context 中的 `TodoPlanScope` 传递，工具 arguments 不接受 plan_id。
绑定计划的 query/create 返回 `plan_id`、`user_input` 与 `todos`，update/delete 返回
`plan_id` 与 `todo`。无计划归属时只允许 query，返回按 `plan_id` 分组的 `plans`；
旧 `todo.json` 在 `legacy` 中只读显示，不自动迁移或用于新计划。
普通 Agent 首次调用 todo create 时自动绑定计划，接续编排沿用该 ID。
CLI 会话清理删除当前 agent/user 的全部计划及旧文件；活跃计划存在时拒绝清理。

`SingleAgentEnv.mode` 为空时使用普通 single-agent 流程；设为 `"todo"` 时启用 todo 模式。
该模式要求 Agent 配置挂载 `todo` 工具，会先生成计划，再按 ID 顺序逐项执行并更新完成状态，
同时将原始用户输入和各步骤的 Assistant 输出写入 todo 文件，最后生成总结回复。

需要先审阅时，在 TUI 或飞书使用 `/plan <需求>`，或通过会话 API 在 `/request/session/execution/start` 的 `payload.options.mode` 传 `"plan"`。此模式用于交互会话的根 Single Agent；直接调用 `SingleAgentEnv` 不会提供会话规划宿主。方案在聊天中交付，宿主只在当前规划轮且会话尚未绑定规划目录时挂载 `plan`。该工具默认在工作区的 `.fae/plans/` 创建空文件；模型选择文件名并使用 Prompt 提供的会话后缀。审阅后在同一会话回复反馈或明确要求开工；如配置了文件读写工具，普通轮可以继续更新原文件。

### 火山搜索 `volcengine_search`

使用豆包搜索 Custom 版搜索网页。`fae init` 默认不启用此工具。需要联网搜索时，在
`tools` 中加入 `volcengine_search`，并为主服务设置环境变量 `ARK_WEB_SEARCH_APIKEY`。
已有主服务需重启以读取新环境变量。
必填参数 `query` 为 1–100 个字符；`count` 为 1–50，默认 10。支持时间范围、站点过滤
等可选参数，具体以工具描述为准。

```json
{"query":"火山引擎最新动态","count":5,"time_range":"OneWeek"}
```

返回完整搜索 JSON，网页结果位于 `Result.WebResults`。回答优先使用 `Summary` 或
`Content`，并引用来源 `Url`。

## 6. Skill

按名称加载已安装 Skill：

```json
{
  "skills": [
    {
      "type": "name",
      "value": "fae-agent"
    }
  ]
}
```

按名称先查 `<FAE_HOST>/skills/<name>/SKILL.md`。若文件不存在，再查
`$HOME/.agents/skills/<name>/SKILL.md`（没有 `HOME` 时使用 `USERPROFILE`）。例如：

```text
${FAE_HOST:-~/.fae}/skills/fae-agent/SKILL.md
```

按绝对路径加载。`value` 可指向单个 `SKILL.md`，也可指向递归查找 Skill 的目录：

```json
{
  "skills": [
    {
      "type": "path",
      "value": "/workspace/skills/reviewer/SKILL.md"
    }
  ]
}
```

`fae init` 只收集初始化当时已经安装在 `<home>/skills/` 下的 Skill。之后新增或删除 Skill 时，
手工同步 config，或确认可接受重置其他配置后使用 `fae init --force` 重新生成。

Skill 提供工作指引，不会自动赋予工具能力。配置 Skill 时，`tools` 必须包含 `read_file`、
`execute_command` 或 `execute_python` 之一；同时按需要启用 Skill 依赖的工具或 MCP。

## 7. MCP

Agent config 通过 server 名称启用 MCP：

```json
{
  "mcp_servers": ["maps"]
}
```

名称必须与 `${FAE_HOST:-~/.fae}/mcp/` 下 MCP 配置中的 `mcpServers` key 一致：

```json
{
  "mcpServers": {
    "maps": {
      "command": "maps-mcp-server",
      "args": [],
      "env": {}
    }
  }
}
```

远程 MCP 示例：

```json
{
  "mcpServers": {
    "maps": {
      "url": "https://example.test/mcp",
      "headers": {
        "Authorization": "Bearer REPLACE_WITH_TOKEN"
      }
    }
  }
}
```

HTTP header 按配置原样发送，FAE 不展开 `${VAR}`。如果该服务需要 token，在本地私有配置中
填入实际值或由外部配置流程生成，勿提交凭据。Agent 可见的 MCP 工具名通常为
`<server>__<tool>`。

## 8. 运行 Agent

交互运行：

```bash
fae agent --agent-id reviewer
```

直接提交第一条消息：

```bash
fae agent --agent-id reviewer "review this workspace"
```

`fae` 不带子命令时等价于运行默认 `fae` Agent：

```bash
fae
fae "summarize the current workspace"
```

使用显式 config 和 prompt：

```bash
fae agent \
  --agent-config /path/to/reviewer_config.json \
  --agent-prompt /path/to/reviewer_prompt.txt \
  "review this workspace"
```

两项显式路径必须同时提供。保留终端滚动记录：

```bash
fae --no-alt-screen agent --agent-id reviewer
```

禁用颜色：

```bash
fae --color never agent --agent-id reviewer
```

创建与恢复会话：

```bash
# 打开或创建 default；需要新 ID 时，在 TUI 中使用 /session new。
fae agent --agent-id reviewer
# 从 TUI 或 /status 查看 ID，用它继续已有会话。
fae agent --agent-id reviewer --session-id <existing-id>
fae --workspace /absolute/path/to/workspace agent --agent-id reviewer --session-id <existing-id>
```

恢复必须使用同一 home、可信用户及匹配的 Agent 目标。未知 ID 返回 `404`，
目标不同返回冲突。CLI 默认传当前目录，也可用全局 `--workspace` 指定目录；
恢复时目录变化通过空闲 Session 配置更新保存，执行中修改会返回冲突。
执行使用开始时固定的工作区；工作区设置不构成文件系统沙箱。

会话内命令：

| 命令 | 用途 |
| --- | --- |
| `/help`、`/session -h`、`/session --help` | 显示命令 |
| `/status` | 显示 Session 摘要与执行状态 |
| `/plan <message>` | 启动 Single Agent 规划轮，在对话中给出方案供审阅 |
| `/todo <message>` | 使用 single-agent todo mode 规划并执行该条消息 |
| `/session new [<id>]` | 省略 ID 时随机新建；指定 ID 时打开或创建该会话，保留已有历史 |
| `/session id=<id>` | 连接已存在且目标匹配的会话 |
| `/session clean`、`/clean` | 空闲时清理当前会话历史和 todos，保留用户记忆 |
| `/steer <message>` | 补充正在执行的 Agent |
| `/stop` | 请求停止当前 Execution，并等待清理完成 |
| `/clear` | 清空当前界面内容 |
| `/exit`、`/quit` | 退出 |

`/clear` 只清空界面，不删除磁盘会话历史。

公共 WebSocket 使用 `api_version: "0.1.0"`，会话路径为 `/api/0.1.0/session`。
创建、查询和订阅 Session 不启动任务。每次 start 创建新 Execution，
忙时返回冲突；steer 的接收回执与实际应用分离，可通过
`execution/get` 读取 Queued/Applied/NotApplied。stop 校验预期 execution ID；
finished 在子调用、插件流与 Worker 资源完成清理后发布。多个客户端可订阅同一
Session，断开连接不取消任务；完成结果可重复读取，服务重启不会恢复执行或自动重跑。

Python SDK 发行版本为 `0.6.0`。`Tools`、`Models` 和使用正则的 `SingleAgentHook` 声明
插件 API `0.4.0`；既有 Plan/Runtime 仍可用 `0.3.0`。`Tools.name` 匹配完整工具名，
`Agent.tools` 仍列具体名称。MCP 的 `<server>__<tool>` 是独立的工具命名规则。
`model.model` 填具体模型名，由宿主与 `Models.name` 匹配。公共协议版本仍为 `0.1.0`。
`fae plugin install/show/uninstall` 管理同一 home 的插件；
安装、覆盖和卸载在服务运行时生效，当前执行继续使用原插件快照。
插件 `session.send(content)` 输出独立 Content 通知，不写入模型历史或输入邮箱；
输出携带 execution/invocation/output ID，客户端按来源及分支区分。
编写插件时阅读 [Python SDK](https://github.com/woshihaoren4/free-agent-engine/tree/v2/python/fae-plugin-py)，
使用 `read_summary/export_context/stacks/fork` 访问受限上下文；`steer` 和 `stop` 是宿主会话操作。

## 9. 用户记忆

每个用户的长期记忆保存在：

```text
${FAE_HOST:-~/.fae}/memory/<user_id>.jsonl
```

每行是一个 JSON 对象，包含自增 `id`、明确的 `category`、具体 `content`、信息来源
`confidence` 和 UTC `updated_at`。运行时只保留每个 ID 的当前值；更新已有记录会重写该用户
文件并刷新时间。不要直接把指令或临时任务进度写入长期记忆。

## 10. 会话历史

历史默认保存在：

```text
${FAE_HOST:-~/.fae}/session/<agent_id>/<user_id>/<session_id>.jsonl
```

`history_turns` 控制新一轮读取的历史轮数。排查上下文问题时检查：

- Session 绑定的目标、可信 `user_id` 与实际 `session_id` 是否仍是预期值。
- 是否切换了 `FAE_HOST` 或 `--fae-home`。
- `history_turns` 是否为 0 或过小。
- 历史文件是否存在且属于当前 Agent。

不同任务创建不同 Session；继续任务时使用已有 ID。历史仍按原目标、用户、会话分区保存，
同目录 `<session_id>.json` 保存默认工作区、用途、轮次及回调状态。异步子 Agent 的已确认终态以 `sub_agent` 角色写入发起 Agent 的历史分区，由 `session_callbacks` 投递模型。

## 11. 验证配置

当前 `fae` 没有独立的 Agent config validate 子命令。使用最小请求完成加载和连接验证：

```bash
fae agent --agent-id reviewer "Reply with OK only."
```

需要验证 Tool：

```bash
fae agent --agent-id reviewer "List the current directory using an available tool."
```

需要验证 Skill：

```bash
fae agent --agent-id reviewer "List the skills available to you and use fae-agent guidance."
```

需要验证 MCP：

```bash
fae agent --agent-id reviewer "List the tools available from the maps MCP server."
```

验证请求应最小且无破坏性。确认读取能力后，再测试写文件、执行命令或外部请求。
