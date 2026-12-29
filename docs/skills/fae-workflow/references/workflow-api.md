# FAE Workflow JSON 配置

本文是磁盘 Workflow 配置的字段手册。默认通过 `fae workflow` 加载配置，不需要在 Rust 中构造
`WorkflowMetadataBuilder` 或注册 runtime。

## 1. 文件位置与运行

默认文件：

```text
${FAE_HOST:-~/.fae}/workflows/<workflow-id>.json
```

自定义 home：

```bash
fae --fae-home /path/to/home workflow <workflow-id> --input @input.json
```

默认 home：

```bash
fae workflow <workflow-id> --input '{"key":"value"}'
```

`fae workflow` 默认以非交互模式运行，成功后将最终结果格式化为 JSON 写入 stdout。
主动推送的插件通知也可能以 `[plugin:...]` 行写入 stdout；脚本需要纯 JSON 时应避免这类插件输出。
需要在 TUI 中观察节点、Tool、Agent 和嵌套 workflow 的实时事件时，使用：

```bash
fae workflow <workflow-id> --interactive --input '{"key":"value"}'
```

加载规则：

- `<workflow-id>.json` 的文件名和文件内 `id` 必须与命令参数相同。
- ID 必须是单个非空路径组件，不能包含目录。
- `FAE_HOST` 支持 `~` 和 `~/...`。
- `-i` / `--input` 接受任意合法 JSON 值，缺省为 `{}`；`@path` 从文件读取，路径相对于
  CLI 当前目录解析，与 `--workspace` 无关。
- `--interactive` 默认关闭；开启后进入 TUI 并实时展示执行事件。
- 配置在执行前反序列化并完成整图校验。

每次 CLI 调用创建新 Session，再通过标准 execution/start 启动图。
公共 Session 创建、查询和订阅本身不执行 Workflow；start 忙时返回冲突。
CLI 使用 `/api/0.1.0/session` 上的公共协议 `0.1.0`。直接集成时，向 `/request/session/create`
传 `plan: {"plan_id":"workflow"}` 和 `payload.workflow_id`；向 `/request/session/execution/start`
传 `payload.input: [{"type":"json","value":{}}]`，把 `value` 换成实际输入。启动受理后，通过终态事件
或 `execution/get` 获取结果。Workflow 不支持 `steer`。
执行开始时固定工作区和插件快照。Workflow 和 Agent 定义在本次执行中首次加载时固定并记录内容指纹；
后续子调用复用同一定义，下一次执行重新加载。
全局 `--workspace` 指定执行目录，默认传当前目录；它不构成文件系统沙箱。

## 2. 顶层结构

```json
{
  "version": 1,
  "id": "workflow-id",
  "desc": "Describe what this workflow does",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["work"]
    },
    "work": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = arguments",
        "arguments": "{$input}"
      },
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": "{$work}"
    }
  }
}
```

| 字段 | 要求 |
| --- | --- |
| `version` | 当前为 `1`；省略时也按 `1` 解析 |
| `id` | workflow ID，必须与文件名和运行参数一致 |
| `desc` | workflow 的非空用途说明；配置给 Agent 后会加入模型 prompt |
| `nodes` | 以节点 ID 为 key 的对象 |

`start.next`、`parallel_start.next`、`execute.next`、`decision.on_true` 和 `decision.on_false`
使用非空字符串数组，单个列表内不得有重复目标。除 `parallel_start.next` 之外，这些字段也接受单个字符串。
`loop.body` 和 `loop.next` 使用单个字符串。

## 3. 节点

### Start

一个目标表示串行入口，多个目标表示并行 fan-out：

```json
{
  "type": "start",
  "next": ["left", "right"]
}
```

start 完成事件携带完整输入；模板请用 `{$input}`。

### Execute

执行一个 action，保存其返回值为该节点输出，再激活 `next`：

```json
{
  "type": "execute",
  "action": {
    "type": "tool",
    "tool_name": "read_file",
    "arguments": {
      "path": "{$input.path}"
    }
  },
  "next": ["end"]
}
```

多个 `next` 表示 action 完成后 fan-out。

### Decision

计算条件并选择一组后继节点；完成事件携带布尔值：

```json
{
  "type": "decision",
  "condition": {
    "type": "compare",
    "left": "{$input.score}",
    "op": "ge",
    "right": 80
  },
  "on_true": ["approved"],
  "on_false": ["rejected"]
}
```

每个分支都可以包含多个目标。

### Loop

条件为真时进入 `body`，为假时进入 `next`：

```json
{
  "type": "loop",
  "condition": {
    "type": "compare",
    "left": "{$last.remaining}",
    "op": "gt",
    "right": 0
  },
  "body": "decrement",
  "next": "end",
  "max_iterations": 10
}
```

- 循环体必须有路径返回当前 loop 节点，`body` 和 `next` 必须不同。
- `max_iterations` 省略时为 `100`，且必须大于零。
- 条件持续为真并达到上限时，workflow 失败。
- loop 不能与 DAG 结构共存。多条边进入同一个 loop 节点不会单独触发 DAG。

### End

结束 workflow，并解析显式输出：

```json
{
  "type": "end",
  "output": {
    "status": "ok",
    "result": "{$work}"
  }
}
```

省略 `output`（或写成 `null`）时，串行流程返回最近 action 输出；没有 action 时返回 workflow 输入。
DAG 只取直接活跃前驱中已产生的 `execute` 输出：没有时返回输入，只有一个时直接返回该值，有多个时
返回以节点 ID 为键的对象。若要显式返回 JSON `null`，可通过模板引用一个值为 `null` 的字段。

`parallel_start` 和 `join_end` 是兼容节点类型，出现任一个都会使用 DAG 执行器。
普通 `start` 和 `end` 也能表达 fan-out 与 join，新配置优先使用普通类型。
汇合节点等待所有声明的入边确定状态，至少有一条入边活跃才执行；未选中的分支会被跳过。

## 4. Conditions

### Truthy

```json
{
  "type": "truthy",
  "value": "{$input.enabled}"
}
```

`null`、`false`、数字零、空字符串、空数组和空对象为假。

### Exists

```json
{
  "type": "exists",
  "value": "{$optional_node.value}"
}
```

只判断值能否解析，存在且值为 `null` 时仍为真。后续节点仍不能无条件读取可能不存在的分支输出。

### Compare

```json
{
  "type": "compare",
  "left": "{$input.count}",
  "op": "ge",
  "right": 3
}
```

`op` 支持 `eq`、`ne`、`gt`、`ge`、`lt`、`le`。有序比较只接受两个数字或两个字符串；
`eq` 和 `ne` 使用 JSON 值相等。

## 5. Actions

### Tool

调用 `fae` 已注册的工具：

```json
{
  "type": "tool",
  "tool_name": "read_file",
  "arguments": {
    "path": "{$input.path}",
    "max_bytes": 8192
  }
}
```

工具完成输出若为合法 JSON，会保存为 JSON 值；否则保存为字符串。工具名必须可被当前
`ToolsRuntime` 路由；`read_file` 等文件工具将相对路径解析到工作区。

### Workflow

调用同一 home 下的另一个配置式 workflow：

```json
{
  "type": "workflow",
  "workflow_id": "validate-order",
  "input": {
    "order_id": "{$input.order.id}"
  }
}
```

子 workflow 位于同一个 `workflows/` 目录，父节点输出是子 workflow 的最终 JSON。可通过父子
workflow 隔离 loop 和并行 DAG。省略 `input` 时，子流程收到 JSON `null`。
子 workflow 共享父 Session、Execution 和工作区，使用独立 Invocation；
它不会另开公共执行或刷新本次固定的依赖定义。

### Single Agent

按 Agent ID 加载 `${FAE_HOST}/agents/<id>_config.json` 和 `<id>_prompt.txt`：

```json
{
  "type": "single_agent",
  "source": {
    "agent_id": "reviewer"
  },
  "input": "Review this content:\n{$input.content}"
}
```

也可显式指定两个路径：

```json
{
  "type": "single_agent",
  "source": {
    "paths": {
      "config": "/absolute/path/reviewer_config.json",
      "prompt": "/absolute/path/reviewer_prompt.txt"
    }
  },
  "input": "{$input.request}"
}
```

Agent 最终文本是节点输出。模型、工具、Skill 和 MCP 事件会进入 workflow 的同一个 session。
子 Agent 的用户与 Session ID 由宿主继承，不能用其 config 更换身份；
模型及插件输出按 Invocation 与响应分支区分。
`input` 必填；模板解析后字符串原样传入，对象和数组序列化为 JSON 文本，`null` 转成空字符串。

反过来让 Agent 调用 Workflow 时，在该 Agent 配置的顶层设置 `"workflows": ["workflow-id"]`。
FAE 会提供 `workflow` 工具，模型只可调用配置中列出的 ID，并会看到各 Workflow 的 `desc`。
工具接受 `{"workflow_id":"workflow-id","input":{}}`，省略 `input` 时传 `null`，返回子 Workflow
的最终 JSON。无需再把 `workflow` 写入 `tools`。

### Python

`fae` 默认注册 `workflow.python`：

```json
{
  "type": "python",
  "code": "result = {\"total\": arguments[\"left\"] + arguments[\"right\"]}",
  "arguments": {
    "left": "{$input.left}",
    "right": "{$input.right}"
  }
}
```

执行环境约定：

- 后台服务环境必须能从 `PATH` 运行 `python3`；工作目录为本次执行的 workspace。
- `arguments` 是传给脚本的 JSON 值，省略时为 `null`；模板只解析 `arguments`，不解析 `code`。
- 将可 JSON 序列化的结果赋给 `result`；不赋值返回 `null`。不要向 stdout 输出调试文本，
  因为宿主将完整 stdout 解析为一个 JSON 值。
- `task_type` 可省略，默认是 `workflow.python`。

### Session

此 action 操作 JSONL 历史存储。Runtime 要求 `agent_id`、`user_id` 和 `session_id` 全部与
当前上下文绑定的 Agent、可信用户和 Session 匹配。顶层 `fae workflow` 的上下文没有 Agent ID；
调用 `single_agent` 节点也不会改变后续节点的上下文。不要把下面的请求用于顶层 CLI Workflow。
需要查看或清理已有会话时，使用公共 Session API 的 `conversation/list` 或 `conversation/clear`。
Query/Add/Delete 不会创建逻辑会话、启动执行或发送 steer/stop；Delete 只删除匹配分区的历史文件。

查询会话历史：

```json
{
  "type": "session",
  "request": {
    "Query": {
      "agent_id": "assistant",
      "user_id": "alice",
      "session_id": "session-1",
      "limit": 20,
      "offset": null
    }
  }
}
```

追加消息：

```json
{
  "type": "session",
  "request": {
    "Add": {
      "agent_id": "assistant",
      "user_id": "alice",
      "session_id": "session-1",
      "messages": [
        {
          "role": "user",
          "content": "{$input.message}"
        },
        {
          "role": "assistant",
          "content": "{$agent_reply}"
        }
      ]
    }
  }
}
```

删除会话使用 `{"Delete":{"agent_id":"assistant","user_id":"alice","session_id":"session-1"}}`。`SessionRequest`
当前使用区分大小写的 `Query`、`Add`、`Delete` 外部标签。
对应的节点输出也带外部标签：`History`（`path`、`messages`）、`Added`（`path`、`added`）、
`Deleted`（`path`、`existed`）。例如，读取查询结果中的消息可用 `{$history.History.messages}`。

### Custom

`fae` 内置 `workflow.compression`，它通过默认 Model Runtime 压缩文本：

```json
{
  "type": "custom",
  "task_type": "workflow.compression",
  "request": {
    "text": "{$input.text}"
  }
}
```

`request` 也可以直接是字符串。节点输出是模型返回的压缩文本；对象可用 `model` 指定模型，
未指定时读取 `FAE_DEFAULT_MODEL`，再回退到 `gpt-4o-mini`。
这是显式调用的文本压缩节点，发出一次模型请求。Agent 配置中的
[`compression` 块](../../fae-agent/references/agent-api.md#compression-字段)只控制
Single Agent 的自动压缩；其阈值、分段预算和历史保存规则不适用于此节点。

其他自定义 runtime：

```json
{
  "type": "custom",
  "task_type": "my.workflow.action",
  "request": {
    "id": "{$input.id}"
  }
}
```

除内置的 `workflow.compression` 外，`custom` 需要宿主注册匹配 `task_type` 的 Runtime，
接收 Rust `WorkflowActionRequest` 并返回 `WorkflowActionResponse`。声明同名 `task_types` 的
Python Runtime 插件接收 JSON `Value`，当前不会自动桥接这一原生节点契约。
单纯在图中执行 Python 代码时，使用上面的 `python` action。

## 6. 值模板

模板会递归处理对象和数组的 value，不处理对象 key。

| 表达式 | 含义 |
| --- | --- |
| `{$input}` | 完整输入 |
| `{$input.user.name}` | 输入对象字段 |
| `{$input.items.0}` | 数组元素 |
| `{$read.content}` | `read` 这个 `execute` 节点的输出字段 |
| `{$last.remaining}` | 顺序执行器中最近 action 的输出 |
| `{$loop.retry.iteration}` | `retry` loop 当前次数 |

精确引用保留原 JSON 类型：

```json
{
  "count": "{$input.count}"
}
```

引用嵌入文本后得到字符串：

```json
{
  "message": "count={$input.count}"
}
```

字段缺失、数组越界、从标量继续取字段、读取尚未完成或未执行的节点都会失败。`start`、
`decision`、`loop` 只在完成事件里提供输出，模板不能按这些节点的 ID 读取它们。DAG 中没有
`{$last}`；引用其他分支前，先用依赖边保证它已执行并完成。节点 ID 用于模板时应避开 `input`、
`last`、`loop` 和点号，因为点号分隔路径，前三者是保留根名。

## 7. 图校验

配置加载时会验证：

- 入口（`start` 或 `parallel_start`）和出口（`end` 或 `join_end`）各有且仅有一个。
- 每个节点都可从 start 到达，并且能到达 end。
- 后继列表非空且无重复，所有目标节点都存在，且边不返回 start。
- 普通环不存在；loop 的循环体会返回该 loop。
- loop 上限有效，且没有与 DAG 混用；互斥分支汇入同一个非 loop 节点也属于 DAG。

先检查 JSON 语法：

```bash
jq empty "${FAE_HOST:-$HOME/.fae}/workflows/<workflow-id>.json"
```

再通过 `fae workflow` 加载并运行。当前 CLI 没有独立的 validate 子命令，因此对有副作用的
workflow，应先用无副作用的测试输入或隔离的 `--fae-home` 验证。执行失败且需要定位具体节点
时，加 `--interactive` 查看实时事件。

## 8. 何时需要代码

仅在以下情况进入 Rust 实现：

- 新增 `custom` action 对应的 runtime。
- 需要把 workflow 执行能力嵌入其他 Rust 应用。
- 需要不同于 `fae` CLI 默认值的 runtime、工具或事件处理。

这类任务才需要关注 `WorkflowRuntime`、`WorkflowPlanBuilder`、
`FAEWorkflowMetadataLoader` 和 `WorkflowEnv`。单纯创建或修改 workflow 不需要改代码。
