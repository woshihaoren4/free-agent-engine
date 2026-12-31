# FAE 服务、会话与协议

## 服务与客户端

`fae` 后台服务持有 Engine、Session 和 Timer 调度器。TUI 和直接 CLI 命令是 WebSocket 客户端；飞书网关是独立进程，也作为客户端提交会话操作。关闭客户端只解除连接和订阅，活动执行继续运行。

业务命令按需启动后台服务，默认监听 `127.0.0.1:6666`。`fae server start/status/show/stop` 管理服务；`stop` 等待取消与清理。端口占用直接报错。`fae restart` 在存在有效飞书配置时按网关、服务的依赖顺序停止并启动两者，并保留运行中服务的监听地址和端口。具体命令见 [CLI 文档](../../app/fae/README.md#background-service)。

`--fae-home` 或 `FAE_HOST` 选择实例目录，默认为 `~/.fae`。`server.config` 用于客户端发现运行实例；`server/` 存放服务 token、进程锁、启停锁和服务日志。服务由 CLI 按需启动，未注册为系统服务。

服务启动时读取 `FAE_SERVER_TOKEN`，未设置则随机生成。同一 token 用于普通会话和控制路由的 Bearer 鉴权，并写入 `server/server.token`（Unix 权限 `0600`），不写入 `server.config`。飞书使用独立凭证。轮换 token 时须带新值重启服务并更新客户端；重启时未设置变量则生成新值。

### 远程 TUI

```bash
# 远端
FAE_SERVER_TOKEN='<shared-token>' fae server start --address 0.0.0.0 --port 6666
# 本机
FAE_TUI_TOKEN='<shared-token>' fae agent --server ws://10.0.0.20:6666 --agent-id reviewer
```

`--server` 接受显式端口的 `ws://` 或 `wss://` 源地址，可带末尾 `/`。跨不可信网络时使用 TLS 反向代理，转发 WebSocket Upgrade 和 `Authorization`。指定 `--server` 后不发现或启动本地服务，只支持交互式 `fae agent`，不接受 `--agent-config`、`--agent-prompt` 或一次性 Prompt。

TUI 按 `--token` → `FAE_TUI_TOKEN` → `<FAE_HOME>/server/server.token` 选择第一个已提供的凭证。token 须为非空的可见 ASCII 字符序列；文件值先去除首尾空白。选中的来源无效或握手返回 `401` 时直接报错。用文件连接远端时，可以通过 `--fae-home` 指定独立目录，无需复制服务发现文件。

Agent 和 Session 均在远端查找。首次打开默认会话走 TUI 专用路由，显式 `--session-id`、会话命令和重连走公共路由。`--workspace` 指远端已有的绝对目录；未指定时复用服务保存的目录，新会话默认使用服务进程的当前目录。历史通过 `conversation/list` 分页读取，每页最多 100 条；`/clear` 只清屏并回到历史末尾。图片可用 URL 或 `data:`，不支持本机路径附件。重连沿用原地址和凭证来源（文件会重读），按原会话与游标续订；会话失效或流标识变化时需重新打开。

Agent TUI 在会话 WebSocket 地址上加 `?thinking=1&metrics=1`，并按 `0.1.0` 协议发送普通订阅请求。支持思考能力的服务用独立的流标识和游标实时投递及回放思考增量；思考块使用同一轮模型响应的 `output_id`，与正文分开。旧服务可以继续投递正文和工具事件；未启用思考能力的客户端继续使用原有游标和回放规则。历史分页只恢复用户和助手消息，思考与工具详情不写入会话历史；重连仅可补齐仍在服务回放窗口内的事件。

## 执行与存储

TUI 将委派给子 Agent 的 `session.run` 和旧 `agent` 调用显示为一级条目 `[+] Sub Agent · <agent id>`。点击可展开本次输入；同一执行树内的子工具列在该条目下，子 Agent 的回答默认折叠，可单独展开。

| 概念 | 职责 |
| --- | --- |
| Session / `ContextData` | 逻辑身份是 `(可信 user_id, session_id)`；跨执行保存会话配置和可查询视图 |
| Execution | 一次显式 `start`、`run` 或内部回调续轮；固定目标定义与指纹、workspace 和 Engine 代际，同一 Session 同时最多一个 |
| Invocation / `Ctx` | 顶层 Plan、子 Plan、Runtime 等调用构成执行树；派生调用继承可信身份和工作区，使用独立局部作用域 |
| Plan / Runtime | Plan 决定下一批任务、推进或结束；Runtime 按 ID 和任务类型执行具体操作 |

`create`、`get` 和 `subscribe` 不启动工作。`start` 校验输入并返回受理结果，业务结果通过 `execution/get` 或 `finished` 获取；忙时再次 `start` 返回冲突。Agent 接受文本或图片内容；Workflow 接受一个 JSON 内容块。Agent 运行期间可用 `steer` 明确提交补充输入，受理后状态先为 `Queued`，实际处理后变为 `Applied` 或 `NotApplied`；Workflow 不支持 `steer`。`stop` 校验预期的 `execution_id` 并传播取消，不回滚已发生的外部副作用。

新 Agent 会话未指定名称时保持为空，直到第一条非空文本查询被受理后再命名，最多相当于 30 个中文字符（英文字母按半个计算）。已确定的名称会保存，后续输入不会覆盖。旧快照若未明确保存命名状态且仍使用 Agent ID 占位，会从第一条历史查询恢复名称。

执行通常从 `Preparing` 进入 `Running`、`Finishing` 和 `Succeeded`、`Failed` 或 `Cancelled`。取消进入 `Stopping`；终态在 Plan、后代调用与资源清理后提交，未处理的输入标为 `NotApplied`，此后释放活跃槽。Workflow 节点和本地同步委派可在一次 Execution 中派生 Invocation；独立委派和 Timer 使用自己的 Execution。

`session/run` 将普通运行和补充输入的受理回执写入会话快照。服务重启后重放原请求仍返回原会话 ID 和执行 ID；新一轮运行需要新的请求 ID。

`start` 上的目标、workspace 和执行选项只覆盖本次执行。空闲时可更新默认配置、清除历史或归档；归档后仍可读和订阅。workspace 必须是有效的绝对目录，服务可复用已保存的目录，新会话无配置时回退到服务当前目录；本地 TUI 默认传入客户端当前目录。运行中的工具和本地子调用使用固定 workspace，不切换进程 cwd。

### 远程子 Agent

在父 Agent 配置顶层声明 `sub_agents`，模型通过 `session` 工具的 `run` 操作委派，传入 `agent_id` 和文本或图片内容块。模型只看到已配置的 ID 和职责描述。父配置的 `sub_agent_mode` 默认是 `sync`，设置为 `async` 后，独立执行受理即返回 `callback_id`，清理完成后按发起会话和实际 Agent 投递终态。

```json
{
  "sub_agents": [
    {"type": "local", "id": "reviewer"},
    {
      "type": "cloud",
      "id": "researcher",
      "addr": "ws://192.0.2.10:80",
      "desc": "查询资料并返回有来源的结论",
      "workspace": "/srv/research"
    }
  ]
}
```

- `local` 从子 Agent 的 `agent.desc` 取描述，不允许挂载自身；旧字符串写法仍按 `local` 读取。两种类型共用同一个 ID 列表，不能重复。
- `cloud` 的 `id` 由远端服务解析，`desc` 去除首尾空白后不能为空，`addr` 为带显式端口的 `ws://` 或 `wss://` 源地址。`token` 省略或为 `""` 时读取父进程的 `FAE_TUI_TOKEN`，不读取 token 文件或在鉴权失败后换凭证。路由和凭证不进入 Prompt，凭证在日志和错误中脱敏。
- `workspace` 省略、为 `null` 或为空时使用远端会话的默认目录；非空时必须是远端已有的绝对目录，只覆盖本次执行。远端从目标配置解析用户；父用户、工作区和历史不传输，必要上下文放入 `input`。

同步共享会话模式通过公共会话路由，用父 `session_id` [打开或创建会话](#websocket-协议-010)，再以独立 `request_id` 提交 `execution/start`。远端使用目标配置中的用户身份。客户端按 `execution_id` 用 `execution/get` 查询终态。

独立云端委派使用 `/api/0.1.0/delegation/session`，服务在握手返回 `x-fae-session-delegation: 1`。父 Agent 的云端条目配置 `"delegation":{"service_id":"parent","token":"<委派凭证>"}`。远端的 `<FAE_HOME>/server.conf` 为该服务授予目标 Agent 和工作区根目录，例如：

```json
{
  "delegation_services": {
    "parent": {
      "token": "<委派凭证>",
      "agents": {"researcher": "/srv/research"},
      "lark_apps": {"<app_id>": "<tenant_key>"}
    }
  }
}
```

远端按发起方的可信用户、渠道和目标受理。`lark_apps` 可省略，配置后按应用和租户接收飞书渠道调用。受理、查询、停止及确认使用稳定的请求 ID 与回调 ID。异步调用独立统计用量，回调恢复按原请求查证终态。

父执行取消或委派等待达到 10 分钟时，客户端最多用 5 秒尝试停止远端执行。若 `start` 回包丢失，用 `execution/get` 的 `input_request_id` 查到受理记录后再发 `execution/stop`。网络异常时只读恢复，不重发 `start`；无法确认时返回状态未知。关闭 WebSocket 不会停止远端执行。

委派连接使用 `?metrics=usage`，仅取远端终态的用量。父执行按远端地址、会话和执行 ID 合并一次；远端用量已经包含该执行的后代。已受理但无法确认终态，或旧服务无法提供用量时，父轮统计标记为不完整。

实现见[子 Agent 配置](../../crates/fae-agent/src/plan/single_agent/sub_agent.rs)、[远程委派客户端](../../crates/fae-engine/src/tools/agent/remote.rs)和[会话注册表](../../app/fae/src/server/registry.rs)。

### Single Agent Plan 模式

TUI 和飞书用 `/plan <需求>` 开启规划轮；会话 API 使用 `/request/session/execution/start`，在 `payload.options.mode` 传 `"plan"`。该模式用于交互会话的根 Single Agent，方案在对话中交付。用户可以继续反馈，或在同一会话明确要求开工；服务不匹配固定口令，也不记录审批状态或自动续跑。`/todo <需求>` 则会规划并执行。

`plan` 由宿主按需挂载，无需写入 Agent 的 `tools`。尚未绑定规划目录时，模型选择与功能相关的文件名，带上 Prompt 给出的会话后缀，并通过 `plan({"path":"..."})` 在当前工作区创建空文件，默认目录为 `.fae/plans/`。文件创建成功后，本轮不再提供工具。规划功能只在会话快照中新增 `plan_file_dir` 字段。后续普通轮可定位同一文件，并使用已有的读写工具更新方案或进展。Prompt 分段见 [Agent Prompt](prompt.md#system-内容)。

### 存储路径

| 路径（相对于 FAE home） | 内容 |
| --- | --- |
| `session/<target>/<user>/<session>.jsonl` | 会话历史；子 Agent 按实际 Agent 分区，Workflow 不自动汇总各节点历史 |
| `session/<target>/<user>/<session>.json` | 配置、用途、轮次、最近执行、委派受理及回调状态 |
| `memory/<user>.jsonl` | 用户长期记忆，与会话历史分开 |
| `requests/<hash>.json` | 宿主写入的外部请求受理事实，用于恢复时判定是否已经受理 |

## WebSocket 协议 `0.1.0`

| 路径 | 用途 |
| --- | --- |
| `/api/0.1.0/control` | 服务状态与控制、插件管理、公开 Plan/Runtime 调用、流读取与关闭 |
| `/api/0.1.0/session` | 常规会话的创建、配置、历史、执行和订阅 |
| `/api/0.1.0/tui/session` | TUI 打开默认会话 |
| `/api/0.1.0/lark/session` | 仅回环连接，使用独立网关 token 和 `x-fae-lark-principal` 绑定飞书会话身份 |

握手使用 `Authorization: Bearer <token>`，服务拒绝含 `Origin` 的连接。公共请求必须包含 `api_version`、`request_id`、`event`、`session`、`plan`、`payload`。`session` 和 `plan` 不适用时为 `null`；Runtime 调用用 `call: {"runtime_id":"…"}`。响应的 `response_id` 等于原 `request_id`，`msg` 提供说明。成功时 `code` 为 `0`，业务值直接放在 `payload`；错误时 `payload` 为 `null`。响应保留 `api_version`、`session` 和 `plan`，没有 `event`，客户端用原请求选择响应类型。

创建 Agent 会话的请求如下。会话目标放在 `plan.plan_id`，业务配置放在 `payload`，不传 `payload.target`。Workflow 目标使用 `plan_id: "workflow"` 和 `payload.workflow_id`。`execution/start` 和 `config/update` 若不覆盖目标则传 `plan: null`。

```json
{
  "api_version": "0.1.0",
  "request_id": "create-1",
  "event": "/request/session/create",
  "session": null,
  "plan": {"plan_id": "single_agent"},
  "payload": {"name": "Demo", "agent_id": "fae"}
}
```

公共会话路由的 Agent 目标可在创建请求的 `payload` 传可选 `session_id`，按该 ID 打开或创建会话，创建信封的 `session` 仍为 `null`。服务复用同一目标、用户和 ID 的活跃会话，或从同一身份的快照恢复；同一 ID 被其他目标或用户占用时返回冲突。旧服务须升级才能支持指定 ID；省略时仍由服务分配，TUI 和飞书的专用入口保持各自的会话身份规则。

对已知会话的后续操作使用响应关联的 `session.session_id`。`/request/session/list` 和 `/request/session/state` 不需要会话信封：`session` 传 `null`，请求 `payload` 分别为 `{"agent_id":"fae","limit":10}` 和 `{"agent_id":"fae","name":"default"}`。列表按最近使用时间倒序，`limit` 为 1–100；状态支持精确名称或 ID，重名时可用列表中的 ID。

握手响应头 `x-fae-session-metadata: 1` 表示支持 `session/inspect`、`session/catalog/list`、`session/run` 和 `session/desc/update`。目录按可信用户和目标查找在线、离线会话；`server.conf` 的 `admin_user_ids` 为已认证用户开放跨用户元信息查询。目录请求和 `run` 使用空会话信封；描述更新使用已打开会话的信封，`{"desc":null}` 清空描述。历史分页的 `include_sub_agent: true` 返回结构化的子 Agent 终态回执。完整字段、状态映射和工作区约束见 [Session 设计](session-design.md)。

会话 Runtime 将配置和状态快照存到 `<FAE Home>/session/<agent_id>/<user_id>/<session_id>.json`，`.jsonl` 对话历史位于同一目录。TUI 和飞书使用相同的存储和查询规则，按 Agent 和用户 ID 区分会话。新建、打开会话及执行或更新配置会记录使用时间，列表和状态查询不会改变排序。离线会话可查看最后保存的配置和执行摘要；只有历史或工作区文件的会话使用文件修改时间，未保存的状态无法查询。

下表列出公共请求前缀及其操作名；完整字段见 [协议事件](../../crates/fae-agent/src/protocol/event.rs)、[业务类型](../../crates/fae-agent/src/protocol/payload.rs) 与 [信封校验](../../crates/fae-agent/src/protocol/codec.rs)。

| 前缀 | 操作 |
| --- | --- |
| `/request/engine/` | `hello`、`status`、`initialize`、`shutdown`、`plugin/show`、`plugin/install`、`plugin/uninstall` |
| `/request/session/` | `create`、`get`、`list`、`state`、`inspect`、`catalog/list`、`run`、`desc/update`、`config/update`、`conversation/list`、`conversation/clear`、`clean`、`execution/start`、`execution/steer`、`execution/stop`、`execution/get`、`subscribe`、`unsubscribe`、`archive` |
| `/request/plan/` | `call` |
| `/request/runtime/` | `exec`、`select` |
| `/request/stream/` | `next`、`close` |

`/clean` 和 `/session clean` 调用 `session/clean`。会话空闲时，该接口删除配置快照、回调记录、历史文件和可按会话定位的 Todo 文件，关闭旧会话并清除执行回放和请求缓存。工作区中的 Plan 文件及其内容会保留。`conversation/clear` 清除当前对话历史并停用此会话已有回调的模型投递。

推送使用 `/event/session/…`。事件的 `session` 包含 `session_id`、`stream_id`、`seq`；客户端用 `execution_id`、`invocation_id`、`output_id` 和 `source` 关联输出。订阅返回 `snapshot` 和 `snapshot_seq`；同一服务实例内可提交 `stream_id`、`after_seq` 续收。回放上限为 4096 项或 16 MiB，游标越界返回 `resume_gap`。服务重启不会重跑中断的 Execution，客户端也不会自动重发未确认的写请求。

声明 `metrics=1` 或 `metrics=usage` 的连接，可以从 `/request/session/execution/get` 的终态响应中读取可选的 `payload.metrics`；`finished` 事件不变，未声明能力的客户端仍收到原有响应。`metrics.usage` 包含 `input_tokens`、`output_tokens`、供应商上报的 `total_tokens` 和 `complete`。确认没有模型调用时用量为完整零值；只收到部分用量时 `complete` 为 `false`；没有可用上报时省略 `usage`。`metrics=1` 还可返回可选的 `next_context_tokens` 和 `max_context_tokens`，见[上下文估算](prompt.md#下一轮上下文估算)。指标随服务保留的最近执行提供，不写入会话历史或快照。

主要实现见 [会话协调器](../../crates/fae-engine/src/session/coordinator.rs)、[服务会话入口](../../app/fae/src/server/session.rs)、[控制入口](../../app/fae/src/server/control.rs) 和 [回放缓存](../../app/fae/src/server/replay.rs)。
