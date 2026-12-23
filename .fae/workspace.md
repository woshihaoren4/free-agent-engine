# Free Agent Engine (FAE / 风筝) 项目说明

## 项目概述

FAE 是一个用 Rust 编写的 Agent 开发框架，提供统一抽象帮助开发者快速构建和管理智能体运行系统。

## 核心特性

- **计划与执行分离**：规划逻辑plan和执行逻辑runtime解耦，从而支持定义复杂计划，任意工具集成。
- **多层次抽象**：提供 Agent、Tool、Skill 等抽象，同时支持底层定制
- **Workflow 支持**：支持自定义工作流工作流能力
- Plugin\&Hook：通过rust的hook或者python的plugin，允许开发者基于fae做任意扩展。

## 项目结构

```text
free-agent-engine/
├── Cargo.toml                       # Rust workspace 清单与共享依赖
├── app/fae/                         # FAE 应用及集成测试
│   └── src/
│       ├── app/                     # CLI 参数与客户端
│       ├── tui/                     # 终端交互界面
│       ├── server/                  # 后台服务与会话运行管理
│       ├── protocol/                # 应用通信协议
│       └── lark/                    # 飞书网关
├── crates/
│   ├── fae-agent/                   # Agent 核心抽象：Plan、Runtime、Workflow、Tool、Skill、Hook 和插件接口
│   ├── fae-engine/                  # 引擎执行实现：运行时、模型调用、会话、定时器和内置工具
│   ├── async-openai/                # OpenAI 异步客户端
│   └── async-openai-macros/         # 客户端配套的 Rust 过程宏
├── python/
│   ├── fae-plugin-py/               # Python 插件 SDK，含 Plan、Runtime、Hook 接口及示例、测试
│   └── publish.sh                   # Python SDK 发布脚本
├── examples/                        # Rust 示例：单 Agent、计划构建、Workflow 和 Hook
│   └── plugin/                      # FAE 插件示例及可运行的 Agent 配置
├── docs/
│   ├── faeplan/                     # 服务、会话、插件、Prompt、飞书网关等实现文档
│   ├── skills/                      # 随项目分发的 Skill
│   ├── agents/                      # FAE Agent 提示词
│   ├── prompt/                      # 角色提示词模板
│   └── bin/                         # 安装脚本与发布产物
├── scripts/                         # Rust 应用构建与发布打包脚本
└── .github/workflows/               # GitHub Actions 发布流程
```

<br />

## 发布说明

发布 FAE app,cli,lark（`app/fae`）、Python SDK（`fae-plugin-py`）或 Rust crates,图片库 时，请参照 [FAE 发布操作手册](.fea/release.md)。

<br />

## 开发说明
v2是当前项目的主分支，所以开发任务都必须基于v2分支，对于新的代码开发任务，都必须checkout一个新分支进行，如果不在v2分支则不需要checkout。
注意：修改文档，修改配置，发布版本，写脚本等操作，不需要开新分支。

## 注意事项

- 项目使用 Rust 2024 edition，需要较新版本的 Rust 工具链
- target 目录为构建产物，不需要关注，且任何命令都应该避免操作这个路径
