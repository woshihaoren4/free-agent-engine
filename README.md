# Free Agent Engine（风筝）

FAE 是一个用 Rust 编写的 Agent 运行框架。用 `fae` CLI 可以配置和运行 Agent、在终端交互，或执行定义好的 Workflow；也可以把引擎嵌入 Rust 应用，或用 Python 插件扩展它。

单个 Agent 按 ReAct 方式运行：模型可以调用工具、读取结果，再决定下一步。Agent 可配置 Prompt、内置工具、Skill、MCP、子 Agent 和 Workflow。需要按明确步骤执行时，可以用 JSON 定义 Workflow，编排 Agent、工具和子流程，支持条件分支、并行分支和有界循环。

## 快速上手

安装包支持 Apple Silicon macOS（`arm64`）和 Linux（`x86_64`）。[安装脚本](docs/bin/install.sh) 会校验二进制文件的 SHA-256，并将 `fae` 安装到 `/usr/local/bin`。

```bash
curl --proto '=https' --tlsv1.2 -sSfL https://woshihaoren4.github.io/free-agent-engine/bin/install.sh | bash
```

先设置模型凭据，再初始化并启动。使用 OpenAI 兼容服务时，按需设置 `OPENAI_BASE_URL`，并用 `fae init --model <模型名>` 选择该服务提供的模型。

```bash
export OPENAI_API_KEY="你的 API Key"
fae init
fae                          # 打开交互终端
fae agent "用一句话介绍 FAE"  # 执行一轮并将回复输出到终端
```

默认 Agent 的配置在 `~/.fae/agents/fae_config.json`，可用同目录下的 `fae_prompt.txt` 定义角色和行为。CLI 默认以当前目录为工作区，可用 `--workspace` 指定其他目录；`--fae-home` 或 `FAE_HOST` 可切换实例目录。

从源码使用时，在仓库根目录运行 `cargo run -p fae -- init` 和 `cargo run -p fae`，同样先设置模型凭据。更多命令见 [CLI 文档](app/fae/README.md)；第一个 JSON 流程见 [Workflow 最小示例](docs/skills/fae-workflow/SKILL.md#最小配置)。

## 架构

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
- **Session 保存会话，Execution 表示一次运行。** 同一 Session 同时最多有一次活跃执行。每次执行固定 Agent 或 Workflow 定义、工作区和引擎快照；子 Agent 和 Workflow 节点在这次执行中派生各自的调用。
- **后台服务持有执行状态。** CLI 按需启动服务，默认监听 `127.0.0.1:6666`。关闭客户端后任务继续运行，可以重新连接。用 `fae server status` 查看状态，用 `fae server stop` 停止服务。飞书网关可单独启动；后台服务也负责持久化定时任务的调度。

Rust 集成可从 [`fae-agent`](crates/fae-agent/src/lib.rs) 的 Plan、Runtime 和 Hook 接口，以及 [`fae-engine`](crates/fae-engine/src/lib.rs) 的执行入口开始。仓库的 [Single Agent 示例](examples/single_agent.rs) 演示了流式输出、取消和结果查询；设置模型凭据后，先运行 `cargo run -p fae -- init --agent-id workspace-assistant`，再运行 `cargo run -p examples --example single_agent`。

## 子 Agent

子 Agent 可以独立运行，也可以由父 Agent 按需委派。比如给默认 Agent 配一个专门审查的 `reviewer`：

1. 执行 `fae init --agent-id reviewer`，在 `~/.fae/agents/reviewer_config.json` 中填写 `agent.desc`，并按需创建 `reviewer_prompt.txt`，为它设定自己的角色和规则。
2. 在父 Agent 的 `fae_config.json` 顶层设置 `"sub_agents": ["reviewer"]`。FAE 会自动挂载 `agent` 工具，父 Agent 根据子 Agent 的 ID 和职责描述选择是否调用，并收到它的最终结果。

通过后台服务执行时，子 Agent 继承父级的用户、Session ID 和工作区，但有独立的调用标识，会话历史也按各自的 Agent ID 存储。配置字段见 [Agent 配置参考](docs/skills/fae-agent/references/agent-api.md#3-agent-config)。

## Hook 与插件

**Hook** 用于在已有流程中增加或改变行为。例如，Agent Hook 可以调整查询、Prompt、历史或模型与工具请求；工具 Hook 可以提供工具描述并处理调用；模型 Hook 可以接管匹配的模型请求并返回完整结果或流。嵌入 Rust 时可以直接注册 Hook，参考 [Agent Hook 示例](examples/single_agent_hook.rs) 和 [Workflow Hook 示例](examples/workflow_hook.rs)。

**Python 插件** 由 CLI 安装，可提供 Hook，也可注册全新的 Plan 或 Runtime。当前支持 Python 3.10+：

| 扩展点 | 用途 | 模式 |
| --- | --- | --- |
| `SingleAgentHook`、`ToolsHook`、`ModelHook` | 定制 Agent 生命周期、工具或模型调用 | `direct` / `chain` |
| `Plan` | 实现新的任务编排逻辑 | `chain` |
| `Runtime` | 注册并执行新的任务类型 | `direct` / `chain` |

`direct` 由 Rust 按安装顺序调用各插件；`chain` 在 Python 中通过 `await next(...)` 串联。Hook 插件 API 为 `0.2.0`，Plan/Runtime 插件 API 为 `0.3.0`。

在仓库根目录可安装并查看自带的 Plan/Runtime 示例：

```bash
python3 -m pip install -e ./python/fae-plugin-py
fae plugin install examples/plugin/plan_runtime
fae plugin show plan_runtime_demo
```

SDK 需要安装到后台服务使用的 Python 环境；使用虚拟环境时，可在启动服务前设置 `FAE_PLUGIN_PYTHON`。`fae plugin show` 列出插件，`fae plugin uninstall <ID>` 卸载插件并保留源码。在线安装或卸载通过校验后，后续执行使用新的引擎快照，正在运行的任务继续使用原快照。

完整调用步骤见 [Plan/Runtime 示例](examples/plugin/plan_runtime/README.md)，安装格式与开发接口见 [插件文档](docs/faeplan/plugins.md) 和 [Python SDK](python/fae-plugin-py/README.md)。

## 更多文档

- [Agent 配置指南](docs/skills/fae-agent/SKILL.md)：模型、Prompt、工具、Skill、MCP 和子 Agent。
- [Workflow 配置指南](docs/skills/fae-workflow/SKILL.md)：节点、分支、循环和子流程。
- [实现文档](docs/faeplan/README.md)：服务与会话协议、插件、Prompt、飞书网关和定时器。

[Apache License 2.0](LICENSE)
