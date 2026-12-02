# Free Agent Engine（风筝）

FAE 是一个用 Rust 编写的 Agent 运行框架。恰如其名，FAE是一个绝对自由的框架， 用 `fae` CLI 可以配置和运行 Agent、在终端交互，或执行定义好的 Workflow；也可以把引擎嵌入 Rust 应用，或用 Python 插件扩展它。

单个 Agent 按 ReAct 方式运行：模型可以调用工具、读取结果，再决定下一步。Agent 可配置 Prompt、内置工具、Skill、MCP、子 Agent 和 Workflow。需要按明确步骤执行时，可以用 JSON 定义 Workflow，编排 Agent、工具和子流程，支持条件分支、并行分支和有界循环。

## 快速上手

安装包支持 Linux x86_64 / ARM64、macOS Intel / Apple Silicon 和 Windows x64。安装脚本自动选择当前系统与架构对应的 GitHub Release 包，校验 SHA-256，并安装程序、Skills 和默认 Prompt；不支持的平台会报错。

Linux / macOS（需要 `curl` 和 `unzip`，默认安装到 `/usr/local/bin`）：

```bash
curl --proto '=https' --tlsv1.2 -sSfL https://woshihaoren4.github.io/free-agent-engine/bin/install.sh | bash
```

Windows x64（PowerShell，默认安装到 `%LOCALAPPDATA%\fae\bin` 并添加到用户 PATH）：

```powershell
Invoke-RestMethod https://woshihaoren4.github.io/free-agent-engine/bin/install.ps1 | Invoke-Expression
```

默认安装最新稳定 Release。设置 `FAE_VERSION=0.1.0` 可安装指定版本，`FAE_INSTALL_DIR` 可指定程序目录，`FAE_HOST` 和 `FAE_SKILLS_DIR` 可指定配置和 Skills 目录。已有的 `fae_prompt.txt` 会保留。安装脚本也可从 [Bash 源码](docs/bin/install.sh) 或 [PowerShell 源码](docs/bin/install.ps1) 下载后执行。

先设置模型凭据，再初始化并启动。使用 OpenAI 兼容服务时，按需设置 `OPENAI_BASE_URL`，并用 `fae init --model <模型名>` 选择该服务提供的模型。

```bash
export OPENAI_API_KEY="你的 API Key"
fae init
fae                          # 打开交互终端
```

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

| 扩展点                                       | 用途                    | 模式                 |
| ----------------------------------------- | --------------------- | ------------------ |
| `SingleAgentHook`、`ToolsHook`、`ModelHook` | 定制 Agent 生命周期、工具或模型调用 | `direct` / `chain` |
| `Plan`                                    | 实现新的任务编排逻辑            | `chain`            |
| `Runtime`                                 | 注册并执行新的任务类型           | `direct` / `chain` |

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

## 发布

本仓库的 OpenAI fork 包名为 `fae-async-openai` 和 `fae-async-openai-macros`，目录及 Rust 导入名保持不变。首次发布时，在仓库根目录按依赖顺序执行，并等待前一个包在 crates.io 可用。若 Cargo 配置了 crates.io 镜像替换，且 `--registry crates-io` 报 `registry index was not found`，可用环境变量显式指定官方索引：

```bash
export CARGO_REGISTRIES_CRATES_IO_INDEX="sparse+https://index.crates.io/"
cargo publish --registry crates-io -p fae-async-openai-macros
cargo publish --registry crates-io -p fae-async-openai
cargo publish --registry crates-io -p fae-agent
cargo publish --registry crates-io -p fae-engine
```

[Release 工作流](.github/workflows/release.yml) 在推送 `v*` Tag 后并行编译五个平台；所有构建及 `fae --help` 检查成功后，统一创建 GitHub Release。Tag 必须与 `app/fae/Cargo.toml` 的版本一致：

```bash
git tag v0.1.0
git push origin v0.1.0
```

每个平台生成 `fae-<Rust target>.zip` 和对应的 `.sha256`，包含程序、许可证、安装脚本、Skills 和默认 Prompt。工作流设置 `OPENSSL_STATIC=1`，在使用 OpenSSL 的平台静态链接该库。Linux 包使用 Ubuntu 22.04 构建，需要 glibc 2.35 或更高版本；Python 插件仍需单独安装 Python 和 SDK。macOS 包未签名或公证。带预发布后缀的版本（如 `v0.1.0-rc.1`）标记为 Pre-release，不会被默认安装的最新稳定版选中。

本地打包已编译的程序可运行 `python3 scripts/package-release.py --target <Rust target> --output <输出目录>`。离线安装时，将 ZIP 和校验文件放在同一目录，并设置 `FAE_INSTALL_PACKAGE_DIR` 指向该目录；`FAE_INSTALL_BASE_URL` 可替换 Release 资源下载目录，`FAE_RELEASE_REPOSITORY` 可替换 GitHub 仓库。

[Apache License 2.0](LICENSE)
