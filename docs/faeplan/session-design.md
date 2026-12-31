# Session 重设计

Session 跨多轮输入保存归属、标题、用途描述、默认环境和执行摘要。用户提交第一条输入后，会话从 `new` 进入 `running`；Agent 完成执行并释放资源后，会话进入 `waiting`，下一条输入可启动新的 Execution。TUI、飞书、SDK 和 Agent 工具通过 Session Runtime 查询与管理同一份数据。

本文是设计提案。当前行为见 [FAE 服务、会话与协议](service-and-session.md)。

## 现状与职责

| 当前组件 | 职责 | 本次调整 |
| --- | --- | --- |
| `SessionCoordinator` / `SessionHandle` | 管理单会话的配置、活跃 Execution、输入和清理 | 提供一致的会话状态与元信息快照，集中提交会话变更 |
| `SessionRuntime`（`session_default`） | 在 `TaskType::Session` 上处理对话历史；提供快照和目录查询方法 | 增加类型化的管理与查询入口，在 Runtime 内合并在线视图和磁盘快照 |
| 服务 `Registry` / `Actor` | 解析身份、保留在线会话、受理执行、路由订阅；查询入口另行叠加在线状态 | 作为 Runtime 的宿主适配，复用会话打开、执行受理、容量控制和事件投递 |
| 客户端与 Agent 工具 | TUI 和飞书已有列表、状态及会话命令；`agent` 工具负责委派 | 现有命令接入统一查询，子 Agent 调用并入 `session.run` |

Session 保存跨轮数据；Execution 表示一次受理的根执行；Invocation 表示该执行内的根 Plan、子 Agent、Workflow 节点或 Runtime 调用。Session 的等待状态表示能接收下一轮输入；Execution 即使处于自己的 `waiting` 阶段，也仍占用会话的活跃槽。

## 会话状态

沿用 `SessionLifecycle::Open/Archived`。查询时由归档标记、已受理轮次和协调器的活跃执行派生 `SessionStatus`。

| 状态 | 判定 | 可发生的转换 |
| --- | --- | --- |
| `new` | 会话开放，已确认受理过 0 轮，当前空闲 | 首次受理输入 → `running`；归档 → `archived` |
| `running` | 已受理一轮，活跃槽仍由该 Execution 持有 | 执行成功、失败或取消，并完成清理 → `waiting` |
| `waiting` | 会话开放且空闲，已受理过输入，或旧记录的轮次未知 | 再次受理输入 → `running`；归档 → `archived` |
| `archived` | 会话已归档 | 可查询、读取历史和订阅；执行启动返回冲突 |

- `run` 先验证输入、目标和本轮环境，再受理执行。已受理的 `preparing`、`running`、`waiting`、`stopping`、`finishing` 均展示为会话 `running`，查询同时返回实际的执行阶段。校验失败、容量不足或忙时收到普通 `run`，保留原状态。
- `run` 指定 `steer: true` 时，将输入交给指定会话的活跃 Agent 执行。补充输入和 `stop(execution_id)` 均校验活跃执行 ID，避免晚到的请求影响下一轮。成功受理停止请求时，仍要等待根执行、后代调用及资源清理完成。
- 空闲时可更新默认配置或归档。客户端断开后活跃执行继续运行；空闲 Actor 回收后，重新打开从快照恢复原会话状态。清空历史保留会话身份、标题、用途描述和累计轮次；现有 `clean` 删除会话数据，后续按原入口重建时从 `new` 开始。
- 服务重启后，磁盘中的非终态摘要表示上次本地执行中断。若查不到对应的活跃 Execution，会话呈现 `waiting`，最近执行呈现 `failed`，原因码为 `service_interrupted`；首次持有该会话写入权时将该结果写回。执行本身由用户重新提交；已登记的异步调用按[回调恢复规则](#终态登记与恢复)查证结果。

## 元信息

新增 `SessionMetadata` 作为管理查询的返回类型。查询时从快照中的 `SessionConfig`、`UserInfo` 和补充元信息投影出下表字段。

| 字段 | 含义与来源 |
| --- | --- |
| `session_id`、`owner`、`user_info` | 会话 ID、创建时解析的归属目标和可信用户（`user_id`、可选显示名）。Agent 会话的 `owner` 包含 `agent_id`；Workflow 和插件 Plan 使用各自带类型的 ID |
| `target` | 当前默认执行目标的类型和 ID。沿用现有配置更新与执行覆盖规则，创建归属保持固定 |
| `name` | 对话标题，对应现有 `SessionConfig.name`。显式创建标题或手动改名后按该标题保存；否则由第一条受理的非空文本输入生成，继续使用 60 个显示列的截断规则 |
| `desc` | 可选文本，描述这个会话用来做什么，供 Agent 理解持续任务的目标与范围。例如「跟踪发布前的检查项、验证结果和待处理问题」。缺省为 `null`，可通过 `update` 单独设置或清空 |
| `status`、`active_execution`、`latest_execution`、`online` | 会话状态、活跃执行摘要、最近一次已受理执行的摘要、是否已加载在线可用的 Handle。执行摘要包含 ID、阶段和时间，可带终态原因码 |
| `turn_count` | `{ "accepted": 0, "exact": true }`。每次成功受理带初始输入的根执行加一，包括最终失败或取消的轮次；补充输入、模型调用、本地同步委派、Workflow 节点和回调续轮沿用原计数。独立子执行和 Timer 启动的根执行计入各自所在会话 |
| `created_at`、`updated_at`、`last_used_at` | 创建时间、配置或执行摘要变更时间、最近使用时间（打开、受理输入、执行结束或管理写操作）。查询和订阅保留原时间 |
| `environment` | 创建来源（`tui`、`lark`、`sdk`、`timer`、`session_tool` 或 `unknown`）、默认 workspace 和允许的默认执行选项；有活跃执行时可附本轮 workspace。来源由宿主根据可信入口记录 |

默认配置沿用 `options`、`channels` 和 `plan_file_dir`。管理查询仅返回上表所列元信息和执行摘要；对话正文由 `conversation/list` 分页读取。身份、轮次、状态和来源由宿主维护；授权的 Agent 可单独更新标题和用途描述。

### Agent 如何使用用途描述

每次受理根 Single Agent Execution 时，从会话取已提交的 `desc`，随执行上下文传给 Prompt 构建器。设置过描述时，现有 `runtime` 段落以 JSON 字符串加入 `session_desc`，供 Agent 理解简短的后续输入（如「继续检查」）对应的任务，并据此选择相关操作。用途描述遵循现有 Prompt 优先级和工具权限。运行中更新描述后，管理查询立即返回新值，下一次受理的根执行使用新值。

### 存储与提交

- 保留 `<FAE_HOME>/session/<target>/<user_id>/<session_id>.json` 快照与同目录 `.jsonl` 历史。目录使用创建时的归属目标；在线注册和路由沿用可信用户、会话 ID 及已有入口的冲突约束。已使用的历史分区继续由 `history_targets` 记录。
- 在快照顶层追加可选的 `desc`、`turn_count`、`origin`、`latest_error_code` 和 `latest_input_request_id`，保留现有 `summary` 结构。读取时兼容只含 workspace 的配置、仅有历史的记录以及旧快照。旧记录缺少描述时按 `null` 处理。旧快照有最近执行摘要时从至少 1 轮起算，其余从至少 0 轮起算，均标记 `exact: false`，随后累加新受理轮次。保留已有标题；仅对待命名旧记录尝试从历史恢复。读取兼容视图时保持文件原样。
- 原子替换快照。创建、改名、更新描述、归档及配置更新先持久化，再提交在线变更、发布事件和返回成功。每个会话通过同一 Actor 或其在线打开互斥串行化写入；纯查询可直接读快照，在线时用协调器的完整已提交元信息覆盖磁盘值。
- 启动时先预留活跃槽、准备执行，随后一次写入轮次、执行 ID、初始输入请求 ID（如有）、`preparing` 摘要及自动标题，再发布状态并启动 Plan。准备阶段的预留仅用于并发控制；存储失败时释放预留并返回 `storage_failed`。沿用请求去重，同一已受理请求在现有去重范围内返回原执行 ID。飞书保留持久受理记录；写回执前服务中断时，用已校验的原请求 ID 和会话快照确认已受理事实。Timer 沿用已有触发记录和中断恢复规则。
- 终态在清理完成后提交，持久化成功后可从离线会话读回。若保存失败，Actor 保留待写摘要和在线查询能力，在回收或后续写操作前重试。补写仍失败时保留 Actor，写操作返回 `storage_failed`。重启按磁盘可证实的执行事实恢复。

## Session Runtime

沿用 Runtime ID `session_default` 和 `TaskType::Session`。现有 `SessionRequest` / `SessionQuery` 继续服务 Agent 历史读写。新增 Rust 方法 `SessionRuntime::manage(access, request)`，使用类型化的 `SessionManagementRequest` / `SessionManagementResponse`。请求枚举携带操作参数；`access` 由宿主按已认证入口或可信执行上下文构造，作为独立参数传入。

| 操作 | 输入与结果 |
| --- | --- |
| `get` | 按精确 ID 或精确名称查询，返回 `SessionMetadata`。名称重合时返回 `session_binding_conflict`，引导按 ID 查询。已有 `/session state` 保留先匹配 ID、再匹配名称的规则。授权的 Agent 工具调用可指定 `callback_id` 查询所属回调 |
| `list` | 在已授权的目标和用户分区查询，可按 `user_id`、`status`、时间范围和正则过滤。默认 10 条，每页 1–100 条；按 `last_used_at` 倒序、`session_id` 升序、`user_id` 升序返回 `items` 与 `next_cursor`。每项含所属用户的 `user_info.user_id` 和 `desc`，描述未设置时为 `null` |
| `create` / `open` | 创建空会话和初始快照；按原入口规则打开已有会话或按指定 ID 打开或创建，返回元信息。目录查询直接读取在线与离线数据 |
| `update` / `rename` / `archive` | 更新现有默认配置、标题和描述或归档。开放会话在运行中可修改标题和描述；默认配置更新和归档要求空闲。`update` 同时修改多个字段时统一校验并一次提交，返回更新后的 `SessionMetadata`。按数据权限查询归档会话 |
| `update_desc` | 按 `session_id` 更新开放会话的用途描述，支持运行中调用。必填的 `desc` 接受非空文本或 `null`（清空），返回更新后的 `SessionMetadata` |
| `run` | 运行 Agent 会话：按调用来源选择已有会话、新会话或子 Agent 委派，也可补充活跃执行的输入。参数和回执见下文 |
| `stop` / `execution_get` | 复用取消和执行查询，分别返回取消回执和执行视图。业务结果从 `execution_get` 或 `finished` 获取 |
| `history` / `clear_history` / `clean` | 复用现有分页、清空历史和清理会话语义。历史包含 [子 Agent 回执](#会话历史中的子-agent-回执)；清理沿用已有的活跃执行校验及资源范围 |

### 列表筛选

`list.time` 接受 `{ "from": "...", "to": "..." }`，按 `last_used_at` 筛选。两个时间均为 RFC 3339，下界含端点、上界排除端点，省略一端表示该方向无界。`list.regex` 使用 Rust `regex` 语法，对「`name` + 换行 + `desc`」拼接的文本做匹配，缺少描述时用空字符串。时间范围无效或正则编译失败时返回 `invalid_message`。状态、时间和正则条件可以叠加，全部匹配的记录进入分页；游标绑定这些条件。

### 用户范围与管理员

`get` 和 `list` 接受可选的 `user_id` 查询条件。宿主先验证调用者，再确定可读的用户分区：

| 调用者 | 省略 `user_id` | 指定 `user_id` |
| --- | --- | --- |
| 普通用户 | 查询自己的会话 | 传自己的 ID 时查询自己的会话；传其他用户 ID 时返回 `forbidden` |
| 管理员 | 查询所选归属目标下的所有用户 | 只查询指定用户 |

服务启动时从 `<FAE_HOME>/server.conf` 读取管理员列表 `admin_user_ids`。文件或字段缺省时管理员列表为空。管理员名单在重启后仍保留；现有运行时发现文件 `server.config` 由服务启停流程维护。

```json
{
  "admin_user_ids": ["ou_session_admin"]
}
```

管理员身份由宿主在鉴权时确定，根据可信的调用者 ID 匹配名单，例如经过网关认证的飞书发送者或宿主已认证的用户。查询参数 `user_id` 只用于筛选；服务共享 Bearer 凭证代表实例固定的服务身份，只能自查。宿主将鉴权来源和读取范围一并绑定到执行上下文，工具查询沿用这份授权。管理权限只扩展 `get`、`list` 的会话元信息读取范围；运行、更新、历史正文及文件访问仍按调用者原有的权限校验。应用、租户等入口准入规则仍适用。

Runtime 在读快照和查在线会话前校验用户范围，再按完整会话键合并两类数据，最后执行匹配、筛选和分页。管理员跨用户检索时，若 ID 或名称重合，`get` 返回 `session_binding_conflict` 并提示用 `user_id` 和 `session_id` 定位。分页游标绑定调用者、归属目标、用户范围、过滤条件及末项排序键，每页重新校验权限并按查询时的目录状态计算。纯查询可返回未打开或无订阅者的会话，无需占用执行容量。

每个 Engine 保留自己的历史任务事件通道，通过弱引用共享 Registry 的会话管理接口。Runtime 通过宿主定位 Actor，Actor 执行单会话操作，Coordinator 提交状态。Actor 处理客户端请求时直接复用该提交路径，工具通过宿主向目标 Actor 投递命令。外部执行结果走查询与订阅；同步工具调用在受理提交后等待终态，等待发生在工具任务中，Actor 继续处理其他请求和执行事件。未绑定服务宿主的嵌入式 Runtime 可继续处理历史任务和既有的同步委派；目录管理和独立会话执行返回 `session_management_unavailable`。

### 运行会话：`run`

`SessionRuntime::run(access, request)` 是 Agent 会话的执行入口，管理请求的 `run` 操作、WebSocket、Agent 工具及子 Agent 委派共用它。Runtime 按可信调用来源确定准入方式；Agent 调用的业务模式由[发起方的配置](#子-agent-运行模式)决定。

| 参数 | 约定 |
| --- | --- |
| `session_id` | 可选。独立执行省略时分配新 ID 并创建会话；提供时在调用者自己的授权分区查找并打开。找不到时返回 `session_not_found`。同步委派可沿用[当前子 Agent 调用的会话绑定](#子-agent-运行模式) |
| `agent_id` | 可选。新建时必填且不能为空；已有会话可从其归属解析 Agent，传入时须匹配归属。若 ID 对应多个授权会话，提示提供 `agent_id` 消除歧义 |
| `input` | 必填，复用现有 `Content` 数组。支持文字块（`type: "text"`）和图片资源块（`type: "resource"`，`media_type` 以 `image/` 开头），可单独或混合提交，至少要有非空文字或一张有效图片 |
| `steer` | 可选布尔值，默认 `false`。普通 `run` 受理新一轮，已有活跃执行时返回 `session_busy`。为 `true` 时必须提供现有 `session_id`，并匹配正处于 `running` 或 `waiting` 阶段的 Agent 执行。缺少会话 ID 返回 `invalid_message`，会话空闲时返回 `round_not_active` |
| `name`、`desc` | 可选非空文本。新建时写入初始标题与用途；运行已有会话时只更新显式传入的值。省略字段时保留已有值；新会话省略标题则沿用首条文本命名规则。清空描述可用 `update`，传入 `desc: null` |
| `workspace` | 可选，指定服务端已存在的绝对目录，仅覆盖本次新执行。省略时优先用会话保存的默认工作区，无保存值时从调用者继承；新会话将继承值作为默认工作区。补充输入沿用活跃执行固定的工作区；显式传入时须与其一致 |

`run` 的 `user_info` 和 `environment` 由宿主从调用者的可信上下文继承，包括用户身份、频道来源、渠道绑定和授权工作区范围。对于尚无会话的请求，由认证入口建立该上下文。选择 `agent_id` 只决定执行目标；请求参数中出现 `user_id`、`user_info` 或 `environment` 时返回 `invalid_message`。宿主先规范化有效工作区路径，再用调用者已有的目录授权校验；无效路径或超出授权范围时拒绝受理。工具发起的执行也使用原调用者授权，工具发起标记单独记录。

外部客户端的普通 `run` 在受理后返回 `session_id`、`execution_id`、`accepted: true` 和 `steered: false`。独立根执行累计轮次加一。补充输入在两种 Agent 模式下都立即返回原执行 ID 和 `steered: true`，处理结果沿用 `Queued → Applied/NotApplied`。一次补充输入沿用目标执行已有的结果通道。

请求经输入校验、身份校验和准入后再提交元信息与受理结果。新建并运行时，同一次快照写入保存初始元信息和首轮受理事实，提交后发布新会话。普通 `run` 随请求设置的 `desc` 当轮即进入 Agent 上下文；补充输入同时更新的 `desc` 在下一轮进入上下文。按原请求去重后返回相同的会话与执行 ID。

例如，以下 `run` 参数会创建会话，在已授权的工作区提交文字和图片：

```json
{
  "agent_id": "fae",
  "name": "发布前检查",
  "desc": "跟踪发布前的检查项、验证结果和待处理问题。",
  "workspace": "/srv/workspaces/release",
  "input": [
    {"type": "text", "text": "检查这张发布截图，记录待处理问题。"},
    {"type": "resource", "resource": {"uri": "https://example.com/release.png", "media_type": "image/png"}}
  ]
}
```

向已有的活跃会话补充输入时可省略 Agent ID：

```json
{
  "session_id": "release-review",
  "steer": true,
  "input": [{"type": "text", "text": "也检查截图里的版本号。"}]
}
```

### WebSocket 与客户端

保留 `0.1.0` 信封和既有事件的请求、响应结构。`session/get`、`session/state`、`session/list` 复用统一查询，从内部快照中取出原有的配置、上下文摘要或列表字段。新增以下目录事件，两个请求均使用 `session: null`、`plan: null`。宿主根据认证身份和 `payload.owner` 解析授权分区，例如 Agent 的 `{"type":"agent","agent_id":"fae"}`。

| 事件 | `payload` | 成功响应的 `payload` |
| --- | --- | --- |
| `/request/session/inspect` | `owner`，以及 `session_id` 或 `name`（二选一）；可选 `user_id` | `SessionMetadata` |
| `/request/session/catalog/list` | `owner`，可选 `user_id`、`status`、`time`、`regex`、`limit`、`cursor` | `{ "items": [...], "next_cursor": null }`，各项包含用户 ID 和 `desc`，有后续页时返回游标 |

例如，管理员可用 `{"owner":{"type":"agent","agent_id":"fae"},"user_id":"ou_member","limit":10}` 查询该 Agent 下指定用户的会话。

`/request/session/run` 使用 `session: null`、`plan: null`，会话 ID 和可选 Agent ID 均位于 `payload`。既有 `execution/start` 和 `execution/steer` 继续接受原请求结构并复用执行受理逻辑，Workflow 的 JSON 输入和已有执行选项沿用原协议。飞书的会话身份仍由网关建立话题绑定。

对已打开且有权管理的会话，`/request/session/desc/update` 使用现有会话信封中的 `session.session_id`、`plan: null`，请求 `payload` 为 `{"desc":"发布前检查的持续跟踪记录"}`，成功时返回 `SessionMetadata`。传入 `{"desc":null}` 可清空。

服务用 WebSocket 握手响应头 `x-fae-session-metadata: 1` 声明新增的 Session 事件。TUI 和飞书据此使用新事件显示状态、用途描述、轮次和环境，旧服务继续使用原查询；不精确轮次显示为「至少 N 轮」。列表继续显示名称、ID 和最近使用时间，订阅与重连继续使用原事件及游标。管理接口沿用会话路由认证，控制路由的 Runtime 公开权限保持现有规则。

## Agent 工具 `session`

将 `session` 注册为内置工具，在 `tools` 中加入 `"session"` 或配置了 `sub_agents` 时挂载，并按调用者能力生成工具定义。模型只看到下表四个操作，旧 `agent` 调用若需兼容，在入口将字符串输入转为文本块并交给同一个 `run` 分发器。显式 Plan 规划轮沿用专用工具规则。

| `operation` | 参数及行为 |
| --- | --- |
| `get` | 返回完整的 `SessionMetadata`，包括会话状态、归属、标题、描述、轮次、环境，以及活跃和最近执行的 ID、阶段和时间。可选 `session_id`、`user_id`；省略会话 ID 时查询当前会话，查询其他用户的会话时须给出其会话 ID。调用方可用 `callback_id` 查询自己发起的异步调用及其保留结果 |
| `list` | 可选 `user_id`、`status`、`time`、`regex`、`limit`、`cursor`；按用户授权范围返回分页结果，每项含用户 ID 和 `desc`。[时间和正则匹配规则](#列表筛选) |
| `run` | 共用 Runtime 的参数。可运行自己归属的会话，也可调用 `sub_agents` 中的目标；支持新建、运行已有会话和补充输入。使用普通对话模式与已授权的工作区，工具返回值由 `sub_agent_mode` 决定 |
| `update` | 可选 `session_id`，省略时更新当前会话。至少提供一项修改：`name`、`desc` 或 `archive: true`。标题与描述可单独或一起更新，显式传 `desc: null` 清空描述；空闲会话可归档。成功后返回更新的 `SessionMetadata` |

工具从根 Execution 的可信绑定取得用户与频道，从当前 Invocation 取得实际发起 Agent 及其配置。根 Agent 可管理自己归属的会话；委派的子 Agent 可使用自己的委派授权或查询自己发起的回调。子 Agent 和 Workflow 节点借父绑定管理会话时返回 `forbidden`。目标在授权分区内解析；越界 ID 按 `session_not_found` 处理。飞书调用须校验应用、租户和聊天身份；直接运行飞书对话及新建话题仍由网关负责，配置内的子 Agent 走内部委派路径。管理员的元信息查询按上文用户范围执行。

独立执行共享宿主的准入限制。宿主在本地及支持此契约的云端记录执行来源 `session.run` 和调用链，禁止该来源及其后代再通过工具派生独立执行；既有同执行树同步委派仍按 `sub_agents` 和祖先校验。普通 `run` 遇到活跃的目标会话返回 `session_busy`，包括发起方自己的活跃会话。停止执行复用 `execution/stop`。

示例：列出指定月份内用过的、标题或用途与发布检查相关的等待中会话。

```json
{
  "operation": "list",
  "status": "waiting",
  "time": {"from": "2026-12-01T00:00:00Z", "to": "2027-01-01T00:00:00Z"},
  "regex": "发布|回归",
  "limit": 10
}
```

Agent 也可以在当前会话运行时同时更新标题和用途：

```json
{
  "operation": "update",
  "name": "发布前检查",
  "desc": "跟踪发布前的检查项、验证结果和待处理问题。"
}
```

## 子 Agent 运行模式

Single Agent 配置顶层增加 `sub_agent_mode`，解析为 Rust 枚举 `Sync | Async`。省略、`null`、空字符串和 `"sync"` 均使用同步模式，新建配置默认同步；`"async"` 开启异步模式，其余取值在配置加载时报错。由发起工具调用的实际 Agent 决定模式，构建模板时固定；模型无需传入模式，目标 Agent 的配置决定它自己发起调用时的行为。WebSocket、飞书和 SDK 提交用户输入仍使用原有的受理回执。

以下为父 Agent 的配置片段：

```json
{
  "sub_agents": [{"type": "local", "id": "reviewer"}],
  "sub_agent_mode": "async"
}
```

| Agent 发起的调用 | `sync` | `async` |
| --- | --- | --- |
| 直接委派已配置的子 Agent | 本地沿用 `fork_call`，共享父 Session ID 和 Execution，历史按实际子 Agent 分区；云端沿用远端受理后查询终态。工具返回结果或错误，父 Agent 随后继续 | 使用独立子 Session / Execution。没有指定目标会话时分配新 ID；受理后工具立即返回执行标识和回调 ID |
| 运行指定的独立会话，或显式指定独立新会话的标题、描述或工作区 | 由宿主受理目标会话，等待其清理完成并返回结果或错误 | 由宿主受理目标会话后立即返回，后续交付回调 |
| `steer: true` | 返回补充输入回执 | 返回补充输入回执 |

同步调用已配置的子 Agent，且省略 `session_id` 或传入发起会话 ID，同时省略 `name`、`desc` 和 `workspace` 时，沿用既有委派。其余普通 `run` 使用独立会话：省略 ID 时创建，指定 ID 时该会话须归属于解析出的目标 Agent。同执行树委派使用当前工作区；独立会话按 `run` 规则解析和校验工作区。同步的远端等待、取消与用量回收保持现有语义；同步等待独立会话时，父轮取消也向本次子执行传播，按执行 ID 校验。

异步云端委派复用远端受理与 `execution/get` 链路。远端须声明支持异步委派，并启用对发起服务的受限信任。发起宿主通过已认证的服务通道传递由执行上下文提取的用户、渠道范围和祖先链；远端验证服务凭证的委派授权、目标 Agent 和本地工作区约束，再在该用户分区受理。共享客户端 Bearer 凭证和模型参数本身均无委派用户的权限。云端已有的同步委派适配路径继续使用配置的远端服务身份；同步调用独立云端会话也使用受限委派身份。远端能力或委派认证不足时在发起前返回对应错误。

本地和云端委派均接收 `Content` 图文输入。本地图片由发起宿主校验读取授权；跨服务传递时复用图片编码，发送图片内容或可访问的 URL，避免把本机路径解释为远端文件。

现有执行链路见 [本地委派](../../crates/fae-engine/src/tools/agent.rs)、[远端受理和轮询](../../crates/fae-engine/src/tools/agent/remote.rs)及[执行清理和终态提交](../../crates/fae-engine/src/session/coordinator.rs)。

### 异步受理回执

例如，配置为异步的父 Agent 发起委派：

```json
{
  "operation": "run",
  "agent_id": "reviewer",
  "input": [{"type": "text", "text": "核对发布截图与发布说明中的版本号。"}]
}
```

`session.run` 向 Agent 返回一次工具结果。下面的 `started` 表示目标执行已受理并取得执行 ID，Agent 此时可继续调用工具或完成当前回答。

```json
{
  "status": "started",
  "accepted": true,
  "steered": false,
  "agent_id": "reviewer",
  "session_id": "review-session-7",
  "execution_id": "review-execution-3",
  "callback_id": "callback-1"
}
```

### 终态登记与恢复

1. **受理前登记。** 宿主从可信上下文取得用户、会话归属和 ID、实际发起 Agent 及其历史分区、父执行 ID、Invocation ID 和工具调用标识，在发起会话现有快照中写入一条回调记录，绑定 `callback_id`、目标会话、目标 Agent 和稳定的 `input_request_id`，然后调用子会话受理路径。工具调用重试复用该记录；回调路由、身份和关联 ID 由宿主确定。明确拒绝时返回工具错误并清理未受理记录；回包丢失时按 `input_request_id` 只读查证。暂时无法确认受理时返回 `run_acceptance_unknown` 和 `callback_id`，宿主继续核对，避免重复启动。
2. **在清理后取终态。** 本地以 Coordinator 的 `Finished` 为信号，并使用已提交的终态；云端由发起宿主按已核对的目标、会话和执行 ID 查询，断线后接着读。记录沿用 `ExecutionOutcome` 的成功、失败、取消三种结果。子会话把受理事实和终态保留到发起会话持久化确认；其间若受理了新一轮，仍能按原请求 ID 或执行 ID 查证。发起会话按 `callback_id` 将终态暂存到快照，待 [历史消息提交](#会话历史中的子-agent-回执)后保留关联 ID 和投递状态。宿主负责投递，调用方任务、客户端连接及 Actor 的回收各自独立。发起轮的终态与续接资格同回调记录提交，原轮结束后仍可准确判断。
3. **重启后对账。** 宿主启动时从会话快照恢复未送达的回调并查证原执行。已确认受理、因本地重启中断的子执行按 `service_interrupted` 回传；仍可达的云端继续查询。云端沿用有界等待和取消：到期可按原执行 ID 请求停止；在截止时间内仍无法查证终态时，回调返回 `remote_execution_unconfirmed`，表示运行结果未知，目标会话的状态仍以远端为准。截止时间随登记保存，重启后沿用。对账只读确认受理和终态，避免再次提交子任务。若能确认从未受理，记录受理失败并结束对账。

云端终态确认复用受限委派通道，按原请求、目标执行和 `callback_id` 校验，重复确认返回同一结果。远端保留期限至少覆盖约定的对账窗口；确认后可释放专为回调保留的子会话视图。

成功回调的模型数据示例：

```json
{
  "callback_id": "callback-1",
  "tool_call_id": "call-review-1",
  "origin_execution_id": "release-execution-1",
  "agent_id": "reviewer",
  "session_id": "review-session-7",
  "execution_id": "review-execution-3",
  "input_excerpt": "核对发布截图与发布说明中的版本号。",
  "outcome": {
    "type": "succeeded",
    "result": [{"type": "text", "text": "发现一处版本号不一致。"}]
  }
}
```

已查证子执行终态时，回调带 `outcome`，其 `type` 为 `succeeded`、`failed` 或 `cancelled`。若最终查证从未受理或远端执行结果未知，回调改带宿主的 `error`（`code`、`message`）；`execution_id` 仅在已确认时返回。

### 回调如何回到 Agent

| 到达时机 | 处理 |
| --- | --- |
| 原 Invocation 仍能继续 | 暂存终态。等待该次工具回执和同组工具结果齐备，在下次主模型请求前读取；模型已在流式输出时等当前输出结束。若模型已经给出收尾回答，收尾检查与待投递记录通过同一会话锁裁决：检查时已就绪的回调触发下一次推理，收尾锁定后到达的按结束后的规则处理 |
| 根 Invocation 已成功结束，发起会话仍开放 | 宿主在同一会话、同一根 Agent 上受理内部回调续轮。普通对话优先；已活跃的普通对话若匹配原用户、Agent 分区、渠道绑定和工作区，可在下个安全点读取。会话忙或宿主容量已满时保留记录，空闲且有容量后合并一批就绪回调再受理 |
| 原 Invocation 是已退出的同步子 Agent | 保存到该调用方历史分区；下次显式调用同一分区的 Agent 时读取。父 Agent 或同会话的其他子 Agent 不读取该结果 |
| 原轮或回调续轮失败 | 终态仍可查询。待处理回调留到下一次显式运行同一分区的 Agent，失败的续轮不自动重试 |

Single Agent 在组装主模型请求时把待处理回调加入 `runtime` 的 `session_callbacks` 数据段，再走现有模型 Hook 和预算检查。数据包含关联 ID 和输入文本节选，续轮加载历史后也能识别原委派任务。子 Agent 输出作为结果数据处理，沿用普通工具结果的信任边界。初始工具调用只有一条 Tool 回执；终态在会话历史中以 `sub_agent` 记录，模型投递跳过 `on_query`。单条结果超出可用预算时使用带 `callback_id` 的截断预览，本次放不下的其他回调留待下一批。压缩恢复请求须带本批尚待处理的回调数据。

回调续轮有自己的 Execution ID、来源 `session_callback`，沿用原发起方的用户、渠道、目标和 workspace，并重新校验权限。它加载已保存的会话上下文，写回正常回答，不增加用户轮次。回调续轮沿用派生独立执行的限制，以免一次终态反馈持续触发新轮次；发起方尚在执行时可继续按自己的配置调用工具。TUI 和 SDK 可通过续轮的正常执行事件查看输出；飞书原回执仍对应原执行，回调续轮的结果可从会话历史和执行查询读取。回调给 Agent 的投递独立于这些渠道。

同一回调同一时间只交给一个符合绑定的 Invocation；执行期间按 `callback_id` 去重。处理方成功提交回答和终态后，在发起会话快照确认已处理。模型收到回调后、提交前若服务中断，结果可在后续显式执行中再次交付，仍复用原历史消息；外部副作用沿用工具自身的幂等机制。原调用方可用 `session.get(callback_id)` 查询受理情况、目标执行、完整终态及是否已处理，查询不消费该回调，管理员的元信息读取权限不扩展到回调内容。异步子执行的用量记在自己的 Execution 上。

显式停止发起轮时，宿主先持久化停止标记，再按已确认的执行 ID 停止该轮仍活跃的子执行。若停止与受理并发，宿主确认子执行 ID 后即传播停止。该轮的回调及被停止续轮中尚未处理的回调留供查询，禁止自动续轮。归档停用回调的模型投递；清空历史还会清除回执正文并阻止迟到结果重建历史，回调关联及状态仍可查询。`clean` 随原会话删除回调记录。

### 会话历史中的子 Agent 回执

同步模式下，父会话的对话记录只包含用户输入（`user`）和父 Agent 回复（`assistant`）。子 Agent 的内容通过本次工具调用的结果交给父 Agent。

异步模式通过历史角色 `sub_agent`（Rust `SubAgent`）记录子执行回执。该角色的 `content` 使用上述结构化回调数据，包含来源 `agent_id`、任务节选 `input_excerpt`、子会话和执行 ID、`callback_id` 及 `outcome`。接收方是该消息所在历史分区对应的实际发起 Agent。父 Agent 先告知用户任务已开始、后根据回调答复时，发起方会话的记录如下：

| 角色 | 发送方 → 接收方 | 内容示例 |
| --- | --- | --- |
| `user` | 用户 → 父 Agent | 核对发布截图和说明中的版本号 |
| `assistant` | 父 Agent → 用户 | 任务开始执行 |
| `sub_agent` | `reviewer` → 父 Agent | 核对发布版本号：发现一处版本号不一致 |
| `assistant` | 父 Agent → 用户 | 检查完成，截图和发布说明中的版本号不一致 |

两条 `assistant` 记录来自父 Agent 实际发给用户的回复；`started` 是工具受理回执。若父 Agent 在子任务返回前没有发出开始通知，历史直接记录用户输入、子 Agent 回执和父 Agent 的结果回复。只将已查证的子执行终态记为 `sub_agent`；查不到子执行终态时，宿主按回调错误向发起方报告。

宿主根据已查证的终态生成回执，追加到发起方现有 `.jsonl` 历史。同一 Invocation 运行中，在回调投递的安全点先提交已产生的会话消息，再追加回执，之后才交给模型；原 Invocation 已结束时，宿主在已有历史之后追加回执，再调度续轮或等待下次显式调用。成功、失败和取消均按实际终态记录，是否续轮按投递规则判断。历史写入与清理使用同一分区的写入互斥，追加按 `callback_id` 去重；若追加成功但快照更新失败，恢复时复用历史中已有的回执。完成追加后，快照保留关联及处理状态，完整终态从历史消息读取。

历史查询按追加顺序返回所有角色。客户端在服务声明 Session 新能力后，可用 `conversation/list` 的 `include_sub_agent: true` 获取来源、任务和结果；旧客户端按原角色分页。已有 `user`、`assistant`、`summary` 格式照常读取。模型只通过 `session_callbacks` 接收待处理回执；`sub_agent` 记录不计入普通对话历史窗口的条数，也不增加用户轮次。

## 实施与验收

1. 在 `crates/fae-agent/src/session/` 增加状态、元信息和管理请求类型；在 `crates/fae-engine/src/session/` 完成协调器及快照变更。验证首次受理、成功、失败、取消、资源清理、重启中断恢复和旧快照轮次兼容。
2. 在 `crates/fae-engine/src/engine_rt/session_runtime.rs` 接入管理与查询，在 `app/fae/src/server/` 复用宿主准入与 Actor 提交路径并加载 `server.conf`。验证在线与离线合并、同名及分页、列表描述、新建和运行、图文及补充输入、工作区覆盖和越界路径拒绝、调用者身份与环境继承、普通用户自查和管理员跨用户只读。覆盖并发受理、重试计数和快照写失败，并通过现有 TUI、飞书、远程委派、Timer 和 Workflow 用例验证入口兼容。
3. 在 `crates/fae-engine/src/tools/` 注册四项工具操作，在 Single Agent 的配置、模板和请求组装中接入 `sub_agent_mode`、会话用途及回调数据。验证 `get` 的状态、轮次和执行摘要，`list` 组合筛选、时间边界、正则仅命中描述及游标绑定，`update` 的单字段及多字段提交、运行中更新、清空描述和忙时归档冲突。验证重启读回描述、下一轮使用新值，以及用户、Agent 和飞书绑定的隔离。
4. 复用本地执行树与远端委派用例验证默认同步行为，断言父会话只保存用户输入和父 Agent 回复；新增异步早返回、子执行清理后回调、模型流与工具组边界、父轮结束竞态、空闲续轮与容量限制、调用方分区、取消与归档、云端断线、回包丢失、终态被下一轮覆盖和重启重放用例。验证回调进入模型预算，异步历史的顺序、子 Agent 来源、追加与快照提交间的恢复去重、清理后迟到回调及旧客户端历史分页。Rust 改动用 `cargo fmt --all -- --check`、`cargo check --workspace --locked`、相关单元测试及服务集成测试验收。
5. 实现落地后同步 [服务与会话协议](service-and-session.md)、[Prompt 组装](prompt.md)、[飞书网关](lark.md)、[CLI 与内置工具说明](../../app/fae/README.md) 与 [Agent 配置参考](../skills/fae-agent/references/agent-api.md)。
