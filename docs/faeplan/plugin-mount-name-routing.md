# 插件挂载点重命名与正则路由方案

状态：已实现。安装、使用与迁移见 [插件说明](plugins.md)。

## 1. 改动目标

将实际提供工具与模型实现的挂载点命名为 `Tools`、`Models`，分别按完整工具名与完整模型名路由。工具调用先按插件的 `name` 正则匹配，未命中时再查 Rust 默认实现的 `toolsets()`。`SingleAgentHook` 保留名称，按实际执行的 Agent ID 匹配。三处统一由 Rust 宿主编译和匹配正则，Python Worker 只执行宿主选中的实现。

每个 Execution 固定自己的插件快照，包括匹配器、声明顺序和 Worker。

## 2. 声明与 SDK

`name` 和 `agent_id` 都位于各自的 `mounts[]` 元素中。

| 旧声明 | 现行声明 | 匹配对象与缺省行为 |
| --- | --- | --- |
| `point: "ToolsHook"`、`channel`（可省略，默认 `fae_<插件 ID>`） | `point: "Tools"`、`name`（必填） | 只用 `name` 正则匹配完整工具名，例如 `fae_table_image__generate` |
| `point: "ModelHook"`、Python `match_model(ctx, model)` | `point: "Models"`、`name`（必填）；插件只实现 `exec` | **只**用 `name` 正则匹配完整的 `request.model`，包含实际存在的 `plugin:`、`/` 等字符 |
| `point: "SingleAgentHook"`、可选 `agent_id` | 字段名不变，在新插件 API 中按正则解释 | 匹配当前调用的实际 Agent ID；省略时仍对所有 Agent 生效 |

统一使用 Rust `regex` 的语法，默认区分大小写，**要求完整字符串匹配**。宿主将表达式按 `\A(?:表达式)\z` 的语义编译，因此 `fae-report` 只匹配该 ID，`fae-report.*` 才会匹配该前缀下的多个 ID。字面点号要转义，例如 JSON 中 `"vendor/model\\.v2"`；不支持 Rust `regex` 没有的前后查找、反向引用等语法。空串、仅空白或语法无效的表达式在安装、覆盖或启动加载时拒绝，错误指出插件 ID、挂载点和字段。Python 不用 `re` 另行匹配，以免两端语义不一致。

```json
{
  "id": "report_extensions",
  "plugin_version": "1.0.0",
  "fae_plugin_api_version": "0.4.0",
  "description": "报表工具、模型和 Agent 定制",
  "engine": "py",
  "registration_mode": "direct",
  "mounts": [
    {"point": "Tools", "name": "fae_report__(table|line_chart)", "implementation": "plugin.py:ReportTools"},
    {"point": "Models", "name": "plugin:report/(default|fast)", "implementation": "plugin.py:ReportModels"},
    {"point": "SingleAgentHook", "agent_id": "report(-[a-z0-9]+)?", "implementation": "plugin.py:ReportAgentHook"}
  ]
}
```

- Python 基类和公开导出同步改为 `Tools` / `ChainTools`、`Models` / `ChainModels`。工具插件移除 `channel()`，只保留 `desc(ctx, tool_name)` 和 `exec(ctx, request)`；模型插件只保留 `exec(ctx, request)`。`chain` 的 `desc` / `exec` 仍用 `await next(...)` 进入下一层。SDK 中 `SingleAgentHook`、`ChainSingleAgentHook` 的回调不变。
- `toolsets()` 只属于原生 Rust `Tools` 接口，取代 `channel()`，是同步方法，返回该实现支持的具体工具名。返回项须为非空、唯一的完整名称。该方法用于建立默认实现的精确名称索引；Python 插件和 Worker 协议不增加 `toolsets` 或工具集上报。
- `Agent.tools` 仍列出允许该 Agent 使用的具体工具名，挂载正则不会自动把工具加入 Agent 配置；`model.model` 仍填写具体模型名。现有带 `__` 的名字可以原样使用，例如 MCP 的 `<server>__<tool>`；`__` 只是名字的一部分，工具路由不再用它拆分通道。
- 新声明显式使用插件 API `0.4.0`；Python SDK 为 `0.6.0`。旧 API `0.2.0` / `0.3.0` 中仍能加载 `SingleAgentHook`，其 `agent_id` 保持精确匹配。Plan/Runtime 继续接受 `0.3.0`，也允许在 `0.4.0` 中与新挂载点一起声明，行为不变。公共 WebSocket 和宿主/Worker IPC 的 `api_version` 继续是 `0.1.0`；宿主与 Python SDK 需一起升级。
- 不保留 `ToolsHook` / `ModelHook` 旧挂载点和 Python 基类别名。旧插件须先迁移声明和实现，再用同一插件 ID 覆盖安装；加载时若遇旧挂载点，报错给出对应新名和迁移要求。未迁移的启用项仍按现有规则导致启动失败，可先迁移或停用；安装清单格式不变。旧工具 `channel: "fae_echo"` 可迁移为 `name: "fae_echo__echo"`；确实承接整个旧前缀的实现才使用 `fae_echo__.+`。旧模型插件删除 `match_model`，把支持的模型名范围声明在 `name` 中。原有基于 Context 或实时查询的选路逻辑不再支持，也不迁入 `exec`；`exec` 只处理已选中的请求，执行失败不会触发重新匹配。

## 3. 路由、合并和回退

1. **Rust 负责匹配。** 候选插件加载时编译表达式，匹配器与声明随同一插件快照发布，序列化声明仍保留原字符串。运行时按挂载点和实际名称得出命中的 `插件 ID:挂载序号`，保留安装顺序和插件内的声明顺序。现有 Executor 到 Worker 的 `plugin/invoke` 将模型专用的 `model_members` 改为三个挂载点共用的 `selected_members`；Worker 校验成员属于本节点、挂载点正确、存在本次调用的 Context 且无重复，再按顺序执行。Plan/Runtime 的 ID 路由和调用协议保持现状。
2. **工具按「插件 → 默认实现 → 报错」查询。** `desc` 使用传入的完整工具名，`exec` 使用 `ToolRequest` 中的完整工具名，两者共用解析逻辑。先查当前插件快照，完整工具名匹配挂载声明的 `name` 正则即命中，按下面的合并规则调用插件。只有没有插件命中时，才按完整工具名精确查询 Rust 默认实现的 `toolsets()` 索引；两边都没有则返回不支持该工具的错误，带上实际工具名。插件冲突、链尾未处理或插件执行失败都直接报错，不回退默认实现。删除按通道注册、预留通道和按前缀查找的接口；现有调用中使用的 `default__agent`、`default__todo` 等名称由默认实现作为完整别名注册，继续按精确名称查询。已有原生 `ToolsHookBuilder` 仍可包装解析后的原生实现。
3. **模型插件只通过 `name` 匹配。** Rust 宿主仅用挂载声明的 `name` 正则匹配 `request.model`，选路时不调用 Python，也不读取 Context 或远端模型列表来重新筛选。移除 Python SDK、Rust `ModelHook` 接口与插件适配器中的 `match_model` 方法，同时删除 Worker 中对应的 RPC 和结果校验。命中后只发 `Models.exec`，保留完整响应、流式响应和取消处理。无命中时保持现状：普通模型名走内置后端，`plugin:` 名称返回 `plugin_model_not_found`。
4. **工具和模型只能有一个处理入口。** 一个 `direct` 实现命中时直接调用；命中同一 `chain` 节点中的多条声明时，只串联命中成员，`next` 到链尾仍无隐式原生处理器。同一个实际名称命中多个独立节点、或命中同一 `direct` 插件里的多个挂载时，返回冲突并列出实际名称和命中项，不靠安装顺序选赢家。加载时可以拒绝明显重复的同点同模式声明，例如不同直连实现的相同正则；不尝试判断任意正则是否相交。不同正则交叠按实际请求判定。现有按工具通道检查冲突和按声明字符串推断链尾的逻辑改为按上述规则处理；如果对实际名称命中的所有链成员都没有实现本次方法，调用时给出明确错误。
5. **SingleAgentHook 保持可组合。** 在执行子 Agent 时用该子 Agent 的实际 ID 匹配；全局与匹配该 ID 的 Hook 都生效，仍按现有安装顺序和 `direct` / `chain` 规则执行。同一实现需要覆盖多个 ID 时用一条表达式表达；同一个插件内同一实现的多条声明若命中同一实际 ID，执行一次，保留最先命中的声明。`on_query` 提前结束的语义保持不变。
6. **热更新保留快照边界。** 正则检查失败不能发布新快照；覆盖后新 Execution 使用新规则，已经运行的 Execution 仍使用启动时的匹配器、成员顺序与 Worker。

## 4. 实施范围与顺序

| 步骤 | 文件和工作 |
| --- | --- |
| 1. 声明与匹配 | `crates/fae-agent/src/plugin/mod.rs` 定义新字段、名称及 API 版本；`plugin/manager.rs` 负责编译或组装候选快照及冲突检查，匹配细节根据规模放入 `plugin` 的独立子模块；更新 `Cargo.toml` 和锁文件中的直接 `regex` 依赖。同步 `python/fae-plugin-py/src/fae_plugin/config.py` 的声明校验。 |
| 2. 宿主接入 | 修改 `plugin/adapter.rs`、`protocol/plugin.rs`、`hook/hook-py/executor.rs`，共用成员选择结果；从 `hook/model_hook.rs` 移除 `match_model`。在 `crates/fae-agent/src/tool.rs` 更新 `Tools` trait，迁移 `crates/fae-engine/src/tools/` 下的实现和原生示例；`engine_rt/tools_runtime.rs` 先匹配插件的 `name`，再查 Rust `toolsets()` 建立的默认工具索引。模型侧核对 `engine_rt/model_runtime.rs` 的回退和流式处理。 |
| 3. SDK 与示例 | 更新 SDK 的 `hooks.py`、`chain.py`、`__init__.py`、`types.py`、`registration.py`、`_protocol.py`、`_worker.py` 和 `pyproject.toml`。迁移 `examples/plugin/{table_image,table_line_chart,echo_model}` 及 SDK 的 `examples/{echo_tools,http_model}`，让工具示例通过 `name` 正则匹配；保留另一条测试展示多个成员命中同一名称时的链式调用。迁移一个 `SingleAgentHook` 示例展示 `agent_id` 正则；原 Agent 配置仍使用具体工具和模型名。 |
| 4. 回归与使用文档 | 更新 `app/fae/tests/plugins.rs`、`crates/fae-engine/src/plugin_tests.rs`、`engine_rt/model_runtime.rs` 及 SDK 测试中的声明和断言；在下面列出的使用文档中同步新契约。 |

实施完成后同步这些文档，按届时的实际行为更新：

- [插件说明](plugins.md)：挂载表、声明和 SDK 版本、正则语法、插件优先的工具路由、Rust 默认工具回退、冲突与旧配置迁移。
- [根 README](../../README.md) 和 [FAE CLI README](../../app/fae/README.md)：更新挂载点名称、版本和工具/模型路由用法。
- [Python SDK README](../../python/fae-plugin-py/README.md) 和 [插件示例 README](../../examples/plugin/README.md)：更新基类、`name` 配置和可直接运行的示例，移除旧 `channel()` 与 `match_model` 教程。
- [Agent 字段参考](../skills/fae-agent/references/agent-api.md)：更新 SDK 和插件 API 版本，区分插件的 `Tools.name` 与 MCP 的工具命名；修正仍标 `0.4.0` 的旧 SDK 版本描述。
- [Plan/Runtime 示例](../../examples/plugin/plan_runtime/README.md) 与服务协议说明无需改线上的调用示例；其 `0.3.0` 声明和公共 WebSocket 请求不变。

## 5. 验收

- **声明：** 验证必填字段、无效正则、旧挂载点的迁移提示、新版完整匹配与旧版 `SingleAgentHook.agent_id` 精确匹配；在目录和单文件插件路线上均有覆盖。
- **路由：** 验证插件只凭 `name` 正则命中，不需要上报工具集；带或不带 `__` 的名称均按完整名称匹配；同名时插件优先，插件未命中时才查询 Rust 默认实现的 `toolsets()` 索引，两边都没有时报错，插件调用失败不回退。对 `desc` 和 `exec` 验证同一顺序。验证模型 `exec` 只进入匹配实现且没有 `match_model` RPC，完整响应和流式响应均可返回，未命中按模型名前缀正常回退或报错。
- **组合与热更新：** 验证 `Tools` / `Models` 的直连冲突和只串联命中成员，验证全局、父子 Agent 和正则 Hook 的命中顺序；无效覆盖保留旧快照，成功覆盖只改变后续执行。
- **命令：** `cargo fmt --all -- --check`、`cargo check --locked --workspace`，运行 Rust 插件和服务相关测试、Python SDK 测试与绘图示例集成测试。模型和工具回归优先使用仓库已有的本地测试后端。
