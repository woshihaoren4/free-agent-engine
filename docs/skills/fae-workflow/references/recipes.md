# FAE Workflow 配置配方

以下配方均以 `${FAE_HOST:-~/.fae}/workflows/` 为根目录。复制完整 JSON 后，修改 ID、节点和业务
参数，不要改成 Rust Builder。

示例命令默认以非交互模式运行，最终 JSON 写入 stdout；主动推送的插件通知也可能写到 stdout。
需要观察实时节点和 action 事件时，在 workflow ID 后添加 `--interactive`。
每次命令创建新 Session 与 Execution，使用固定工作区，依赖定义在首次加载后于本次执行内复用。
父子流程共享 Session 和 Execution，并用独立 Invocation 区分事件。

## 1. 串行 Tool Workflow

保存为 `read-file.json`：

```json
{
  "version": 1,
  "id": "read-file",
  "desc": "Read a file and return its content",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["read"]
    },
    "read": {
      "type": "execute",
      "action": {
        "type": "tool",
        "tool_name": "read_file",
        "arguments": {
          "path": "{$input.path}",
          "max_bytes": 8192
        }
      },
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": {
        "path": "{$read.path}",
        "content": "{$read.content}",
        "truncated": "{$read.truncated}"
      }
    }
  }
}
```

运行：

```bash
fae workflow read-file --input '{"path":"Cargo.toml"}'
```

适合步骤固定、后一步依赖前一步输出的流程。

## 2. 条件分支

保存为 `score-route.json`：

```json
{
  "version": 1,
  "id": "score-route",
  "desc": "Route an input according to its score",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["route"]
    },
    "route": {
      "type": "decision",
      "condition": {
        "type": "compare",
        "left": "{$input.score}",
        "op": "ge",
        "right": 80
      },
      "on_true": ["approved"],
      "on_false": ["rejected"]
    },
    "approved": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = {\"approved\": True, \"reason\": \"score accepted\"}"
      },
      "next": ["end"]
    },
    "rejected": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = {\"approved\": False, \"reason\": \"score too low\"}"
      },
      "next": ["end"]
    },
    "end": {
      "type": "end"
    }
  }
}
```

```bash
fae workflow score-route --input '{"score":86}'
```

两个互斥分支汇入同一个 end，因此使用 DAG 执行器。只有被选中的前驱产生输出，end 省略
`output` 时直接返回该值。若调用方需要固定结构，在各分支里统一结果字段；不要在 end 中直接
引用可能未执行的分支节点。

## 3. 并行 Fan-out 与 Join

保存为 `parallel-inspect.json`：

```json
{
  "version": 1,
  "id": "parallel-inspect",
  "desc": "Inspect source and manifest files in parallel",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["read_source", "read_manifest"]
    },
    "read_source": {
      "type": "execute",
      "action": {
        "type": "tool",
        "tool_name": "read_file",
        "arguments": {
          "path": "{$input.source_path}",
          "max_bytes": 16384
        }
      },
      "next": ["summarize"]
    },
    "read_manifest": {
      "type": "execute",
      "action": {
        "type": "tool",
        "tool_name": "read_file",
        "arguments": {
          "path": "{$input.manifest_path}",
          "max_bytes": 8192
        }
      },
      "next": ["summarize"]
    },
    "summarize": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = {\"source_bytes\": arguments[\"source\"], \"manifest_bytes\": arguments[\"manifest\"]}",
        "arguments": {
          "source": "{$read_source.bytes_read}",
          "manifest": "{$read_manifest.bytes_read}"
        }
      },
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": "{$summarize}"
    }
  }
}
```

在 FAE 仓库根目录运行：

```bash
fae workflow parallel-inspect --input \
  '{"source_path":"app/fae/src/main.rs","manifest_path":"Cargo.toml"}'
```

`summarize` 有两个前驱，只有两个活跃分支都完成后才执行。并行分支中使用明确节点 ID，不使用
`{$last}`。

## 4. 有界循环

保存为 `bounded-countdown.json`：

```json
{
  "version": 1,
  "id": "bounded-countdown",
  "desc": "Run a bounded countdown loop",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["initialize"]
    },
    "initialize": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = {\"remaining\": arguments[\"rounds\"], \"completed\": 0}",
        "arguments": {
          "rounds": "{$input.rounds}"
        }
      },
      "next": ["retry"]
    },
    "retry": {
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
    },
    "decrement": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = {\"remaining\": arguments[\"remaining\"] - 1, \"completed\": arguments[\"iteration\"]}",
        "arguments": {
          "remaining": "{$last.remaining}",
          "iteration": "{$loop.retry.iteration}"
        }
      },
      "next": ["retry"]
    },
    "end": {
      "type": "end",
      "output": "{$last}"
    }
  }
}
```

```bash
fae workflow bounded-countdown --input '{"rounds":3}'
```

循环注意事项：

- 进入 loop 前先生成条件需要的状态。
- `max_iterations` 是故障保护，不能小于合法输入需要的最大次数。
- 循环体必须返回 loop 节点。
- 输入为零时 `{$loop.retry.iteration}` 不存在，因此 end 使用 `{$last}`，兼容零次循环。
- 同一配置不能同时使用 loop 和 fan-out；需要组合时拆成父子 workflow。

## 5. 父子 Workflow

先保存子流程 `validate-order.json`：

```json
{
  "version": 1,
  "id": "validate-order",
  "desc": "Validate an order before processing",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["validate"]
    },
    "validate": {
      "type": "execute",
      "action": {
        "type": "python",
        "code": "result = {\"order_id\": arguments[\"order_id\"], \"valid\": bool(arguments[\"order_id\"])}",
        "arguments": {
          "order_id": "{$input.order_id}"
        }
      },
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": "{$validate}"
    }
  }
}
```

再保存父流程 `process-order.json`：

```json
{
  "version": 1,
  "id": "process-order",
  "desc": "Validate and process an order",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["validate"]
    },
    "validate": {
      "type": "execute",
      "action": {
        "type": "workflow",
        "workflow_id": "validate-order",
        "input": {
          "order_id": "{$input.order.id}"
        }
      },
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": {
        "order": "{$validate}"
      }
    }
  }
}
```

```bash
fae workflow process-order --input '{"order":{"id":"order-42"}}'
```

两个文件必须位于同一个 `FAE_HOST/workflows/`。父子配置适合复用子流程，以及隔离不能共存的
并行图和 loop。

## 6. Single Agent 节点

前提是 `${FAE_HOST}/agents/reviewer_config.json` 和 `reviewer_prompt.txt` 已存在。保存为
`agent-review.json`：

```json
{
  "version": 1,
  "id": "agent-review",
  "desc": "Ask a configured agent to review input",
  "nodes": {
    "start": {
      "type": "start",
      "next": ["review"]
    },
    "review": {
      "type": "execute",
      "action": {
        "type": "single_agent",
        "source": {
          "agent_id": "reviewer"
        },
        "input": "Review the following content and return concise findings:\n{$input.content}"
      },
      "next": ["end"]
    },
    "end": {
      "type": "end",
      "output": {
        "review": "{$review}"
      }
    }
  }
}
```

```bash
fae workflow agent-review --interactive --input '{"content":"The release notes omit the migration step."}'
```

Agent 的最终文本是 `review` 节点输出。此处启用交互模式，因此其模型和工具事件会实时显示在
workflow TUI 中。Agent 继承本次执行的用户、Session 和工作区，使用自己的 Agent 历史分区。

## 7. 让 Agent 调用 Workflow

将第 5 节的 `validate-order.json` 放到同一个 FAE home 的 `workflows/` 下。在调用方 Agent 的
`<agent-id>_config.json` 顶层加入以下字段，保留原有配置：

```json
{
  "workflows": ["validate-order"]
}
```

例如，调用方 Agent ID 为 `fae` 时：

```bash
fae agent fae '请调用 validate-order workflow，传入 {"order_id":"order-42"}，并报告结果。'
```

模型根据 Workflow 的 `desc` 和提示词决定是否调用；查看工具调用确认它实际传入了
`{"workflow_id":"validate-order","input":{"order_id":"order-42"}}`。需要保证执行指定 Workflow 时，
直接用 `fae workflow validate-order --input '{"order_id":"order-42"}'`。

## 8. 使用隔离目录测试

新建临时目录，把 [入口文档的最小配置](../SKILL.md#最小配置) 保存到该目录下的
`workflows/echo-input.json`，再运行：

```bash
jq empty /tmp/fae-workflow-test/workflows/echo-input.json
fae --fae-home /tmp/fae-workflow-test server start --port 16666
fae --fae-home /tmp/fae-workflow-test --workspace /tmp/fae-workflow-test workflow echo-input
fae --fae-home /tmp/fae-workflow-test server stop
```

上面以 `/tmp/fae-workflow-test` 为例。选用独立目录和空闲端口，避免复用已有服务。
该示例应返回 `{"received":{}}`。
隔离 home 能分开配置与持久化数据；`--workspace` 指定工具和 Python 默认使用的目录，
工具仍可访问运行环境允许的文件。若配置使用 Agent、Skill 或 MCP，也要把依赖放入隔离目录。

## 9. 排错清单

### 找不到 Workflow

- 检查 `FAE_HOST` 或 `--fae-home` 是否指向预期目录。
- 检查文件是否位于 `<home>/workflows/<id>.json`。
- 检查文件名、配置 `id` 和命令参数是否完全一致。

### 配置校验失败

- 检查 start/end 是否各一个。
- 检查所有目标节点拼写。
- 检查是否存在不可达节点或无法到达 end 的节点。
- 检查普通环是否应改成 `loop`。
- 检查 fan-out/DAG 是否混入 loop。

### Action 无法执行

- Tool：确认 `tool_name` 是已注册工具。
- Workflow：确认子配置位于同一 home 且 ID 一致。
- Single Agent：确认 Agent config、prompt 和模型环境变量可用。
- Python：确认 `python3` 可执行，脚本给 `result` 赋值且结果可 JSON 序列化。
- Session：确认请求的三个 ID 与当前执行绑定匹配；顶层 CLI Workflow 没有 Agent 分区。
- Custom：标准 CLI 不会自动注册项目自定义 runtime。

### 模板解析失败

- 被引用节点是否一定在当前节点之前完成。
- 是否引用了未选中的条件分支。
- 对象字段和数组索引是否存在。
- 需要数字或对象时，是否误把模板嵌入普通字符串。
- 并行 DAG 中是否错误使用 `{$last}`。

### 并行汇合结果不符合预期

- 检查图中的依赖边是否表达了汇合节点要等待的步骤。
- 检查 `decision` 实际选中了哪些分支；跳过的分支不会阻挡汇合，也不会产生输出。
- 汇合后的模板是否只读取确定会执行的分支。
- 使用 `--interactive` 重跑，确认各分支最后到达的节点。
