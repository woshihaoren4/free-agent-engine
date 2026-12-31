# FAE Agent Prompt 与模型请求

## System 内容

Single Agent 构建模板时生成基础 System 内容并解析已配置的能力。运行时读取用户记忆和会话历史，在同一 System 消息中补齐当前环境，再通过 `on_prompt`。主服务的 Workspace Hook 在这一阶段加入项目内容；飞书根 Agent 通过专用 Hook 补充渠道环境。普通模型请求还会经过 `on_model_req`。

| 段落 | 优先级 | 来源 |
| --- | ---: | --- |
| `setting` | 100 | Agent 的 prompt 文件，如 `$FAE_HOST/agents/<id>_prompt.txt`；仓库参考见 [fae_prompt.txt](../agents/fae_prompt.txt) |
| `plan` | 100 | 显式 Plan 轮或已绑定规划目录的后续普通轮；包含审阅、开工与文档指引，以及当前文档路径或创建提示 |
| 配置的 `prompt_sections` | 90 | Agent 配置中的 `tag`/`text`；与内置标签同名也不改变优先级 |
| `skills` | 80 | 已选 Skill 的名称、说明和文件路径；正文由 Agent 需要时使用工具读取 |
| `Workspace` | 70 | 主服务从当前 workspace 的 `.fae/workspace.md`、`rules.md`、`agents.md`、`project.md` 读取 |
| `UserMemory` | 60 | 当前用户查询得到的长期记忆 |
| `mcp`、`sub_agent`、`workflow` | 50 | 可用工具、子 Agent 与 Workflow 的摘要 |
| `runtime` | 40 | 当前执行身份、会话用途、路径、时间和时区、历史裁剪统计及能力状态 |

框架生成的段落按 `priority` 处理冲突，排列位置不决定优先级。环境信息和能力描述是数据。`runtime` 区分 `execution_mode`（如 `chat`、`todo_planning`、`todo_execution`）与 `execution_origin`（`interactive` 或 `timer`）；能力状态来自工具描述中的 `readiness`，未验证的能力可能标为 `unverified`。正文和数字以 [Prompt 构建器](../../crates/fae-agent/src/plan/single_agent/builder/prompt.rs) 与 [优先级常量](../../crates/fae-agent/src/plan/single_agent.rs) 为准。

## 消息与工具

首轮请求按 System、裁剪后的普通历史、额外历史、本次 User 输入排列。历史从“最近 `history_turns * 2` 条消息的起点”与“最新 Summary 的位置”两者中选较晚者；窗口为零时不加载普通历史。图片随 User 内容传入。工具循环追加 assistant 的工具调用及 tool 结果，补充输入在执行处理点追加为 User 消息；普通工具迭代复用当轮 System。`plan` 段落在每次模型请求组装时刷新，创建文件后改为显示实际路径；TODO 轮不添加该段落。主服务的 [飞书网关](lark.md) 会按最新受理消息更新专用环境。

模型的 `tools` 字段传递已启用工具的结构化定义，与 System 里的能力目录分开。内置工具、MCP、子 Agent 和 Workflow 的参数契约由各自定义生成。已配置 Skill 的 Agent 需要可以读取 Skill 文件的工具，例如文件或命令工具。

异步 `session.run` 的终态数据放在 `runtime` 的 `session_callbacks`。主模型请求在同组工具结果齐备后读取一批回调，再执行 `on_model_req` 和预算检查。超长结果以带 `callback_id` 的预览传入；`on_model_req` 须保留回调数据，压缩恢复请求也携带当前批次。回调续轮加载同一会话的上下文，跳过 `on_query` 和初始用户消息。已查证终态以 `sub_agent` 历史角色保存，常规模型历史与裁剪统计跳过该角色。

[自动上下文压缩](single-agent-compression.md)默认开启并复用主模型，顶层 `compression` 可调整预算或指定其他模型，也可设为 `null` 关闭。主模型请求经过 `on_model_req` 后检查触发阈值；显式 Plan 和 Todo 内部 Agent 同样检查。压缩 Runtime 用独立的 System Prompt 和结构化 JSON 逐段生成摘要。恢复请求带上最终摘要和本轮原始输入（含图片和已受理的追加输入），并在需要时保留工具错误及对应调用。Todo 规划和执行仍各自使用阶段提示与工具约束，见 [single_agent_todo.rs](../../crates/fae-agent/src/plan/single_agent_todo.rs)。

保存阶段把用户输入、回答和最终摘要写入会话历史。中间摘要、内部工具消息、运行事件和插件通知不会作为对话消息保存。

修改 Agent 的角色与行为用实例目录里的 prompt 文件；仓库参考模板的变化不会自动更新已安装文件。每次新的 Execution 重新解析 Agent 定义并固定 workspace，子调用继承该目录。项目正文由 [Workspace Hook](../../app/fae/src/server/workspace.rs) 读取；模型消息排列和压缩衔接见 [Single Agent 执行](../../crates/fae-agent/src/plan/single_agent/execution.rs)。

## 下一轮上下文估算

Agent TUI 的 `Context` 估算下一次普通聊天在加入新输入和附件之前的模型输入。服务使用终态时已保存的根 Agent 历史和摘要、当前记忆、System、工作区提示、已绑定的 Plan 文档指引和普通聊天的工具定义。`/plan` 和 `/todo` 完成后仍按普通聊天口径计算。历史图片按 `FAE_IMAGE_TOKEN_COST` 的固定成本计算；模型的输出上限、温度和路由参数不计入。它与自动压缩的触发计数独立。

预览不启动执行或调用模型，也不运行自定义 Prompt Hook。MCP 和自定义工具描述使用实际组包时已有的描述；缺少描述或预览超时，界面显示 `Context: N/A`。新输入引发的检索或压缩可能改变实际请求。可在 Agent 配置中设置正整数 `model.max_context_tokens`；TUI 用未舍入的估算值除以此上限显示占比，未配置时占比为 `N/A`。
