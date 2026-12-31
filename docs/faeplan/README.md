# FAE 实现文档

下表以仓库当前实现为准。使用和安装命令见 [FAE CLI](../../app/fae/README.md)，Python 接口和示例见 [插件 SDK](../../python/fae-plugin-py/README.md)。

| 文档 | 内容 |
| --- | --- |
| [服务、会话与协议](service-and-session.md) | 后台进程、会话与执行、Single Agent Plan 模式、WebSocket 协议、[远程 TUI](service-and-session.md#远程-tui) 与[远程子 Agent](service-and-session.md#远程子-agent) |
| [FAE 插件](plugins.md) | Plan/Runtime、Agent Hook、工具与模型选路、Worker 生命周期和流 |
| [Agent Prompt 与模型请求](prompt.md) | System 各段来源、历史窗口、工具声明、压缩与工作区 |
| [飞书网关](lark.md) | 配置、消息和话题映射、控制命令、结果投递与恢复 |
| [定时器](timer.md) | Cron、工具契约、持久化与触发后的新会话 |
| [图片能力](fae-image.md) | `fae-image` 的读写、编辑、绘制、分析与 `fae img` 文本预览 |
| [Single Agent 上下文压缩](single-agent-compression.md) | 独立配置、分段预算、超限恢复与本轮输入保留 |

## 设计提案

- [Session 重设计](session-design.md)：会话状态、元信息、Runtime 管理接口与 Agent 工具。
