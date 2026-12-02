---
name: fae-workflow
description: Create, run, and debug FAE workflow JSON. Use for fae workflow CLI, nodes, actions, templates, branches, loops, nested workflows, or exposing workflows to agents.
---

# FAE Workflow

使用本 Skill 通过 JSON 配置创建、运行和排查 FAE Workflow。

## 核心原则

- 默认交付 Workflow JSON，不编写 Rust Builder 代码。
- 配置文件放在 `${FAE_HOST:-~/.fae}/workflows/<workflow-id>.json`。
- 文件名、配置中的 `id`、运行命令中的 workflow ID 必须一致。
- `desc` 必须简洁说明 workflow 的用途；配置给 Agent 后会进入模型 prompt。
- 每次 `fae workflow` 创建新 Session 并显式启动 Execution；单纯创建、查询或订阅
  Session 不执行图。
- 执行开始时固定工作区和插件快照；Workflow 和 Agent 定义在本次执行中首次加载时固定，
  下次执行重新加载。子调用共享 Session 和 Execution，各自有独立 Invocation。
- 优先复用 `fae` 已注册的 `tool`、`workflow`、`single_agent`、`session`、`python`
  action 和 `workflow.compression` custom action。
- 仅当用户需要新的 `custom` action，或要把 Workflow 嵌入其他 Rust 应用时，才修改代码和
  runtime。

## 标准流程

1. 明确 workflow 的输入 JSON、最终输出和可能产生的副作用。
2. 选择最简单的图：串行优先；只有独立任务才并行；重复步骤使用有界 `loop`。
3. 创建 `${FAE_HOST:-~/.fae}/workflows/<workflow-id>.json`。
4. 使用 `{$input...}` 和 `{$node_id...}` 引用输入和 `execute` 节点的结果。一般显式配置
   end `output`；条件分支共用 end 且只能引用其中一个结果时，使用 DAG 的隐式输出。
5. 先用 `jq empty <file>` 检查 JSON 语法，再运行 workflow 触发完整图校验。
6. 用内联 JSON 或 `@input.json` 执行。省略输入时为 `{}`。默认使用非交互模式，成功时将最终
   JSON 写入 stdout；若启用的插件主动推送通知，stdout 还可能有 `[plugin:...]` 行。

```bash
fae workflow <workflow-id> --input '{"key":"value"}'
fae workflow <workflow-id> --input @input.json
```

需要观察节点、Tool 和 Agent 的实时事件，或在终端中排查执行过程时，显式启用 TUI：

```bash
fae workflow <workflow-id> --interactive --input @input.json
```

仓库内开发时可使用：

```bash
cargo run -p fae -- workflow <workflow-id> --input @input.json
```

自定义目录使用全局参数：

```bash
fae --fae-home /path/to/fae-home workflow <workflow-id> --input @input.json
```

## 最小配置

保存为 `~/.fae/workflows/echo-input.json`：

```json
{
  "version": 1,
  "id": "echo-input",
  "desc": "Return the workflow input unchanged",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": {
        "received": "{$input}"
      }
    }
  }
}
```

运行：

```bash
fae workflow echo-input --input '{"message":"hello"}'
```

## 配置约束

- 使用一个 `start` 和一个 `end`；兼容类型见字段手册。
- `id` 和 `desc` 必须是非空字符串。
- 所有节点都必须能从 start 到达，并存在到 end 的路径。
- 后继列表不能为空或包含重复目标。每个目标都必须存在，且不能指回 start。
- 普通环非法；循环必须使用 `loop`，循环体必须返回该 loop。
- `max_iterations` 必须大于零。
- fan-out 或非 loop 节点的多前驱汇合会进入 DAG 执行，包括互斥分支汇合；同一 workflow 中不能再包含 loop。
- DAG 不提供 `{$last}`。引用 `execute` 节点时，确认它在所有适用路径上都已执行。

## 模板规则

| 模板 | 含义 |
| --- | --- |
| `{$input}` | 完整 workflow 输入 |
| `{$input.path}` | 输入对象字段 |
| `{$node_id.result}` | 已完成的 `execute` 节点输出字段 |
| `{$last.result}` | 顺序流程中最近 action 的输出 |
| `{$loop.retry.iteration}` | loop 当前迭代次数，从 1 开始 |

`start`、`decision` 和 `loop` 的完成事件带有输出，但这些输出不能按节点 ID 引用。完整字符串仅包含
一个模板时保留 JSON 类型；模板嵌入普通文本时结果是字符串：

```json
{
  "number": "{$input.count}",
  "message": "count={$input.count}"
}
```

## 按需阅读

- 创建或修改配置时，先读
  [references/workflow-api.md](references/workflow-api.md)，确认节点、action 和条件的 JSON
  字段。
- 需要串行、条件、并行、循环、父子流程、Agent 节点或由 Agent 调用 Workflow 时，读
  [references/recipes.md](references/recipes.md)，从完整 JSON 配方开始修改。

## 排错顺序

1. 确认实际 `FAE_HOST`、文件路径、文件名和 `id`。
2. 用 `jq empty` 排除 JSON 语法错误。
3. 检查 start/end 唯一性、目标节点拼写、可达性和环。
4. 检查模板引用的节点是否一定先完成，字段是否真实存在。
5. 检查 action 依赖：工具名、Agent 配置、子 workflow、Python 解释器或自定义 runtime。
6. 检查并行汇合的入边和分支选择；未选择的分支会被跳过，也不会产生可供引用的输出。
7. 需要查看实时节点和 action 事件时，加 `--interactive` 重跑。

重跑会启动新的 Execution；服务重启不会自动续跑。先核对失败执行已产生的副作用，
再选择测试输入。`session` action 只能操作与当前执行上下文匹配的 Agent 历史分区；顶层 CLI
Workflow 没有 Agent 分区，不能用该 action 读写历史。用公共会话接口查询或清理已有会话。

不要通过改 Rust 绕过配置校验。若现有 action 无法表达需求，再明确新增 runtime 的必要性。
