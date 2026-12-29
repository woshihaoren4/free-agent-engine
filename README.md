# Free Agent Engine（风筝）

FAE（中文风筝）是一个用 Rust 编写的 Agent 运行引擎。恰如其名，FAE是绝对自由的，你可以用它搭建任何你想要设计的agent。

FAE默认实现了一个示例终端应用和飞书扩展，用 `fae` CLI 可以配置和运行 Agent、在终端交互，或执行定义好的 Workflow。当然你也可以把引擎嵌入 Rust 应用，或用 Python 插件扩展它。

## 快速上手

安装示例终端程序 或者更新它：

```bash
curl --proto '=https' --tlsv1.2 -sSfL https://woshihaoren4.github.io/free-agent-engine/bin/install.sh | bash
```

Windows x64（PowerShell，默认安装到 `%LOCALAPPDATA%\fae\bin` 并添加到用户 PATH）：

```powershell
Invoke-RestMethod https://woshihaoren4.github.io/free-agent-engine/bin/install.ps1 | Invoke-Expression
```

先设置模型凭据，再初始化并启动。使用 OpenAI 兼容服务时，按需设置 `OPENAI_BASE_URL`，并用 `fae init --model <模型名>` 选择该服务提供的模型。FAE 内置的 OpenAI 后端要求服务支持 Responses API；仅兼容 Chat Completions API 的服务无法直接接入。

```bash
export OPENAI_API_KEY="你的 API Key"
fae init
fae                          # 打开交互终端
```

在 TUI 或飞书发送 `/plan <需求>`，可以先看方案再决定是否开工。需要直接规划并执行时，用 `/todo <需求>`。详见 [FAE CLI 用法](app/fae/README.md#single-agent)。

自动上下文压缩默认开启，并复用主模型。可通过顶层 `compression` 调整模型与预算，或设为 `null` 关闭。旧字段的迁移方式见[配置与迁移说明](app/fae/README.md#automatic-context-compression)。

<br />

# 架构

```mermaid
flowchart LR
    Client["CLI / 终端界面 / 飞书网关"] -->|WebSocket| Server["FAE 后台服务"]
    Server --> Session["Session / Execution"]
    Session --> Engine["Engine"]
    Engine --> Plan["Plan：Agent / Workflow / 自定义计划"]
    Plan -->|提交任务| Runtime["Runtime：模型 / 工具 / 其他任务"]
    Runtime -->|返回结果| Plan
```

- **Plan 决定下一步，Runtime 执行任务。** Agent 和 Workflow 是内置 Plan。Runtime 由引擎按类型或 ID 调度。Rust 执行接口保留泛型，公开 WebSocket 接口（`0.1.0`）通过适配层收发 JSON。
- **Session 保存会话，Execution 表示一次运行。** 同一 Session 同时最多有一次活跃执行。每次执行固定 Agent 或 Workflow 定义、工作区和引擎快照；本地子 Agent 和 Workflow 节点在这次执行中派生各自的调用。
- **后台服务持有执行状态。** CLI 按需启动服务，默认监听 `127.0.0.1:6666`。关闭客户端后任务继续运行，可以重新连接。用 `fae server status` 查看状态，用 `fae server stop` 停止服务。飞书网关可单独启动；后台服务也负责持久化定时任务的调度。

Rust 集成可从 [`fae-agent`](crates/fae-agent/src/lib.rs) 的 Plan、Runtime 和 Hook 接口，以及 [`fae-engine`](crates/fae-engine/src/lib.rs) 的执行入口开始。仓库的 [Single Agent 示例](examples/single_agent.rs) 演示了流式输出、取消和结果查询；设置模型凭据后，先运行 `cargo run -p fae -- init --agent-id workspace-assistant`，再运行 `cargo run -p examples --example single_agent`。

## 子 Agent

子 Agent 可以独立运行，也可以由父 Agent 按需委派。比如给默认 Agent 配一个专门审查的 `reviewer`：

1. 执行 `fae init --agent-id reviewer`，在 `~/.fae/agents/reviewer_config.json` 中填写 `agent.desc`，并按需创建 `reviewer_prompt.txt`，为它设定自己的角色和规则。
2. 在父 Agent 的 `fae_config.json` 顶层设置 `"sub_agents": [{"type":"local","id":"reviewer"}]`。FAE 会自动挂载 `agent` 工具，父 Agent 根据子 Agent 的 ID 和职责描述选择是否调用，并收到它的最终结果。

本地子 Agent 继承父级的用户、Session ID 和工作区，有独立的调用标识和历史分区。`cloud` 子 Agent 连接远端 FAE，沿用父 Session ID，使用远端用户和工作区，可通过 `workspace` 指定本次执行的远端目录。配置见 [远程子 Agent](docs/faeplan/service-and-session.md#远程子-agent)。

## Hook 与插件

**Hook** 用于定制已有流程。例如，`SingleAgentHook` 可以调整查询、Prompt、历史或模型与工具请求。嵌入 Rust 时可以直接注册 Hook，参考 [Agent Hook 示例](examples/single_agent_hook.rs) 和 [Workflow Hook 示例](examples/workflow_hook.rs)。

**Python 插件** 由 CLI 安装，可提供 Hook，也可注册全新的 Plan 或 Runtime。当前支持 Python 3.10+：

| 扩展点                                       | 用途                    | 模式                 |
| ----------------------------------------- | --------------------- | ------------------ |
| `SingleAgentHook`、`Tools`、`Models` | 定制 Agent 生命周期、提供工具或模型 | `direct` / `chain` |
| `Plan`                                    | 实现新的任务编排逻辑            | `chain`            |
| `Runtime`                                 | 注册并执行新的任务类型           | `direct` / `chain` |

工具和模型使用 Python SDK `0.6.0`，在插件 API `0.4.0` 的声明中用 `name` 正则匹配完整名称。工具优先走插件，未命中才按名称查找内置实现；模型没命中时，普通名称走内置后端，`plugin:` 名称报错。`chain` 通过 `await next(...)` 串联命中的实现。`SingleAgentHook` 在 `0.4.0` 中按 Agent ID 正则匹配；既有 Plan/Runtime 插件可继续使用 `0.3.0`。

在仓库根目录可安装并查看自带的 Plan/Runtime 示例：

```bash
python3 -m pip install -e ./python/fae-plugin-py
fae plugin install examples/plugin/plan_runtime
fae plugin show plan_runtime_demo
```

SDK 需要安装到后台服务使用的 Python 环境；使用虚拟环境时，可在启动服务前设置 `FAE_PLUGIN_PYTHON`。`fae plugin show` 列出插件，`fae plugin uninstall <ID>` 卸载插件并保留源码。在线安装或卸载通过校验后，后续执行使用新的引擎快照，正在运行的任务继续使用原快照。

完整调用步骤见 [Plan/Runtime 示例](examples/plugin/plan_runtime/README.md)，安装格式与开发接口见 [插件文档](docs/faeplan/plugins.md) 和 [Python SDK](python/fae-plugin-py/README.md)。

## 更多文档和协议

- [Agent 配置指南](docs/skills/fae-agent/SKILL.md)：模型、Prompt、工具、Skill、MCP 和子 Agent。
- [Single Agent 上下文压缩](docs/faeplan/single-agent-compression.md)：触发规则、分段预算、保留的上下文与超限处理。
- [Workflow 配置指南](docs/skills/fae-workflow/SKILL.md)：节点、分支、循环和子流程。
- [实现文档](docs/faeplan/README.md)：服务与会话协议、插件、Prompt、飞书网关和定时器。
- [协议：Apache License 2.0](LICENSE)
