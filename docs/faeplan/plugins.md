# FAE 插件

## 安装与声明

当前可执行插件使用 Python 3.10+。SDK 发行版本为 `0.6.0`，宿主和 SDK 需一起升级。工具与模型使用插件声明 API `0.4.0`。公共协议与 Worker IPC 的 `api_version` 均为 `0.1.0`，各自使用不同的信封。JavaScript 有声明类型，宿主尚无对应执行器。

将 SDK 装入宿主使用的 Python，必要时在服务启动前设置 `FAE_PLUGIN_PYTHON`。CLI 已启用 Python 支持；作为 Rust 库使用时启用相应 crate 的 `python` feature。通过 `fae plugin install <路径>`、`fae plugin show [ID]` 和 `fae plugin uninstall <ID>` 管理插件；安装记录保存在 `<home>/plugins/plugins.config`。

目录插件使用 UTF-8 JSON `plugin.config`，`implementation` 为 `相对文件.py:类名`。单文件插件导出同步、无参、返回字典的 `plugin_config()`，`implementation` 只写类名。安装检查会导入单文件以读取配置；`show` 不导入 Python 源码。加载时 Worker 另行导入实现，源码未被冻结。

声明需要 `plugin_version`、`description`、`mounts`，目录插件还须声明 `id` 和 `engine: "py"`。`registration_mode` 缺省为 `direct`，省略 `fae_plugin_api_version` 按 `0.2.0` 解释。插件 ID 格式为 `[a-z][a-z0-9_]{0,63}`，与 Plan/Runtime 的 ID 独立。Plan/Runtime 使用 `0.3.0`，也可在 `0.4.0` 声明中和新挂载点共存。

| 挂载点 | 模式与定位 |
| --- | --- |
| `Plan` | 仅 `chain`；`id` 全局唯一，同一插件也不能重复；可通过 `next_plan_id` 显式调用下一层 |
| `Runtime` | `direct` 或 `chain`；固定 `id`，声明字符串数组 `task_types`；如 `"Model"` 对应内置类型，自定义名称对应 `TaskType::Any` |
| `SingleAgentHook` | `direct` 或 `chain`；`0.4.0` 的 `agent_id` 按正则匹配实际 Agent ID，`0.2.0` 和 `0.3.0` 精确匹配，省略时全局 |
| `Tools` | `direct` 或 `chain`；必填 `name`，匹配完整工具名 |
| `Models` | `direct` 或 `chain`；必填 `name`，匹配完整 `request.model` |

## 工具、模型和 Agent 选路

在 `mounts[]` 中声明匹配规则，例如：

```json
[
  {"point":"Tools","name":"fae_report__(table|chart)","implementation":"plugin.py:ReportTools"},
  {"point":"Models","name":"plugin:report/(default|fast)","implementation":"plugin.py:ReportModels"},
  {"point":"SingleAgentHook","agent_id":"report(-[a-z0-9]+)?","implementation":"plugin.py:ReportAgentHook"}
]
```

Rust 宿主编译并匹配正则，使用 `regex` 语法，默认区分大小写，并要求匹配整个名称（`\A(?:表达式)\z`）。例如 `report` 只匹配 `report`，`report.*` 则匹配以 `report` 开头的名称；JSON 中的字面点号写为 `"vendor/model\\.v2"`。不支持前后查找或反向引用。空串、仅含空白或语法无效的表达式会在安装、覆盖或启动加载时被拒绝，错误指出插件 ID、挂载点和字段。工具声明不会自动向 Agent 添加工具，`Agent.tools` 和 `model.model` 仍填写具体名称。`__` 是工具名的一部分，MCP 工具仍使用各自的 `<server>__<tool>` 名称。

`Tools.desc` 和 `Tools.exec` 都先按完整名称找插件；未命中才查原生 Rust 工具的精确名称索引，包括 `default__todo` 等内置别名。Rust `Tools` 通过同步方法 `toolsets()` 提供非空、唯一的完整工具名，Python 插件只需声明 `name`，无需上报工具列表。两边都没有时返回含工具名的错误。由 `sub_agents` 自动挂载的 `agent` 调用已有宿主目标，直接执行原生委派。

模型只按完整的 `request.model` 匹配，名称包括实际存在的 `plugin:`、`/` 等字符。`Models.exec` 只接收宿主选中的请求。未命中时，普通模型交给内置后端，`plugin:` 名称返回 `plugin_model_not_found`。

同一工具或模型命中多个独立节点，或命中同一 `direct` 插件的多个挂载时，调用返回冲突，并列出实际名称和命中项。在一个 `chain` 节点中只串联命中的成员；没有成员实现本次调用的方法，或 `next` 走到链尾仍未处理时，调用报错。冲突、链尾和插件执行错误都不会触发回退。Agent Hook 可组合：全局与实际 Agent ID 命中的 Hook 都参与；执行子 Agent 时按该子 Agent 的 ID 匹配。同一插件的同一实现命中多次时只调用最先命中的声明。

迁移旧插件时，将 `ToolsHook` 改为 `Tools`，把 `channel` 改成完整名称的 `name`（例如 `fae_echo__echo`），移除 Python `channel()`；将 `ModelHook` 改为 `Models`，用 `name` 表达支持的模型并删除 `match_model`。运行时 Context 或远程查询不能作为选路条件。声明改用 `0.4.0`，迁移实现后用相同插件 ID 覆盖安装；尚未迁移的启用项会使服务启动失败，可先停用。

## Plan、Runtime 与公开桥接

Rust Engine 的 `build_plan`、`execute_plan`、`execute_runtime`、`select_on` 接受真实 `Ctx` 和调用元信息，内部保留原生 Rust 类型。`EngineAdapters` 将 Engine 和 `BridgeRegistry` 作为同一代际发布。Bridge 按 Plan ID，或 Runtime ID、TaskType 与操作选择明确的编解码契约；JSON 转换由适配层完成。

Python `ChainPlan` 实现 `id/init/next/abort`。每次 Plan 运行创建独立实例；`self.env`、`TaskRequest.req` 与 `TaskResponse.resp` 直接承载 JSON 值，任务元信息与 Context 单独传递。子 Plan 任务用 `ty=Plan`、`target_plan_id` 和目标 `env`。宿主在发送远端 create 前登记释放路径，并为未能正常完成清理的情况预留延迟释放。

Python `Runtime` 和 `ChainRuntime` 由 `EngineRuntime` 统一管理。调用方可按 ID 路由，也能按 TaskType 调度。公开 Runtime 请求按 `call.runtime_id` 和操作路由；单类型 Runtime 默认公开 `exec`，`select` 用 `public_calls.select` 显式声明，多类型 Runtime 要为每个公开操作指定类型。配置通过不代表对应 Python 方法一定实现，调用方仍须处理操作失败。Python Worker 的宿主子 Plan 调用读取 `Value` 结果，被调用的原生 Plan 应提供相应的 JSON 结果类型。

[控制 WebSocket](service-and-session.md#websocket-协议-010) 的 `/request/plan/call` 把 `payload` 原样传给公开 Plan 的 `env`，`/request/runtime/exec` 与 `/request/runtime/select` 把它传给公开 Runtime。控制入口创建独立根 Context。公开 Plan 的结果必须能读取 JSON 快照；原生 Plan 可以在内部返回其他 Rust 类型。可运行的 [Plan/Runtime 示例](../../examples/plugin/plan_runtime/README.md) 展示 `audit_plan → report_plan → report_runtime`，包含 JSON 和流请求。

## Hook、Worker 与流

`direct` Agent Hook 由 Rust 按插件安装顺序调用，每个插件使用独立 Worker；`chain` 成员共用 Worker，在首个 chain 成员的安装位置进入 Python 调用链。`ChainSingleAgentHook`、`ChainTools` 和 `ChainModels` 通过 `await next(value)` 进入下一层；直接返回会结束当前方法链。

对于 `SingleAgentHook`、`Tools` 和 `Models`，宿主通过 `plugin/invoke` 的 `selected_members` 传入命中的成员，成员标识为 `插件 ID:挂载序号`，顺序沿用插件安装顺序和插件内的声明顺序。Worker 确认成员属于当前节点、挂载点相符、有本次调用的 Context 且不重复，再按收到的顺序执行。

`SingleAgentHook` 可处理查询、记忆、历史、Prompt、压缩、模型请求/响应、工具请求/响应和保存。`Tools` 提供 `desc/exec`，`Models` 提供 `exec`。SDK 的 `Context` 可读取概要或导出上下文；`Session.send()` 发送独立的结构化输出，不自动写入会话历史；`complete_query()` 可在 `on_query` 结束当前执行。

启用[自动上下文压缩](single-agent-compression.md)时，Agent 先运行 `on_model_req`，再检查该请求的输入阈值。触发后，`on_compression` 接收这份主模型请求，一次压缩只调用一次，返回的对话材料由宿主分段。成功后，宿主重建主模型候选请求并再次调用 `on_model_req`；Hook 必须保留本轮受保护的用户消息及其顺序，否则该请求不会发出。压缩分段本身由 Runtime 调用模型，不经过这两个 Agent Hook。

Worker 调用能力绑定当前 Context 和代际。Provider 的 `ctx`、`rt` 与 continuation 只在当次调用有效；不要保存到后续回调。异步方法运行在事件循环；受支持的同步方法使用有界线程池。Worker 进程与模块命名空间用于隔离执行和状态，不是权限沙箱。

模型完整结果和流分别使用 `{"kind":"completed","response":…}` 和 `{"kind":"streaming","stream_id":…}`。Python 可用 `await self.ctx.stream(iterator)` 注册 async iterator，并用 `stream_next/stream_close` 消费或关闭；Plan 可跨回调保存流 ID，使用新调用能力继续消费。对外返回流时用 `complete(result, streams=[id])` 显式转交租约；公共消费者通过 `/request/stream/next` 和 `/request/stream/close`，以 `owner_request_id` 与 `stream_id` 定位原结果。流有容量、并发和有效期限制，最长 120 秒；迭代器不能使用已过期的调用能力。

在线安装、覆盖或卸载先校验候选插件声明、Worker 和完整 Engine/Bridge，再发布新快照。校验失败时保留当前快照；正在运行的 Execution 继续使用启动时的匹配器、成员顺序和 Worker，后续执行使用新快照。服务启动从当前源码加载已启用插件；加载错误会使启动失败。卸载更新安装记录并保留源码。

开发入口：[Python SDK](../../python/fae-plugin-py/README.md)、[声明校验](../../crates/fae-agent/src/plugin/mod.rs)、[插件管理器](../../crates/fae-agent/src/plugin/manager.rs)、[Engine 注册](../../crates/fae-engine/src/engine/engine_builder.rs)。
