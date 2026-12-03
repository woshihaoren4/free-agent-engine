# Plugin 示例

四个目录插件；`single_agent`、`echo_model` 使用 `direct`，
`table_line_chart`、`table_image` 使用 `chain`，共用工具通道。`plugin.config` 声明挂载位置，
`plugin.py` 实现类。宿主已包含 Python 插件支持。

上述 Hook 示例声明 `fae_plugin_api_version: "0.2.0"`，
要求协议 `api_version: "0.1.0"` 的宿主与对应 SDK。
另见 [Plan/Runtime 示例](plan_runtime/README.md)，声明插件 API `0.3.0`。
`plugin_version: "1.0.0"` 是示例自身版本，与宿主 API 版本分别管理。

不传 `--session-id` 时，Agent TUI 打开或创建 `default`，非交互模式则创建新 Session。
该选项仅用于连接已存在的会话。
在 TUI 查看 session ID，后续使用 `--session-id <已有ID>` 或 `/session id=<已有ID>`。

| 目录 / 加载 ID | 接口 | 可见效果 |
| --- | --- | --- |
| `single_agent` | SingleAgentHook | 查询 SessionSummary/ContextData，session 发 Content，记录日志，清理输入及补充 prompt |
| `table_image` | ChainToolsHook | 表格生成 `fae_table_image__generate`，由 Python/Pillow 生成表格 PNG |
| `table_line_chart` | ChainToolsHook | 折线图生成 `fae_table_image__line_chart`，由 Python/Pillow 生成折线图 PNG |
| `echo_model` | ModelHook | 最后一条用户文本前添加 `[model-plugin] `，支持完整及逐块流式响应 |

## 安装和加载

以下命令在仓库根目录运行，`fae` 使用本次编译的版本。也可先执行
`cargo build -p fae`，再将下面的 `fae` 替换为 `./target/debug/fae`。
SDK 和 Pillow 必须安装到宿主实际使用的解释器。

```bash
python3 -m venv /tmp/fae-plugin-demo-venv
/tmp/fae-plugin-demo-venv/bin/python -m pip install -e ./python/fae-plugin-py
/tmp/fae-plugin-demo-venv/bin/python -m pip install -r examples/plugin/table_image/requirements.txt
# table_line_chart 同样只依赖 Pillow，上面的安装已满足其依赖。
export FAE_PLUGIN_PYTHON=/tmp/fae-plugin-demo-venv/bin/python

# 独立示例 home，不覆盖日常使用的 ~/.fae。
export FAE_HOST=/tmp/fae-plugin-two-tools-demo
mkdir -p "$FAE_HOST/plugins" "$FAE_HOST/agents"
fae plugin install examples/plugin/single_agent
fae plugin install examples/plugin/table_line_chart
fae plugin install examples/plugin/table_image
fae plugin install examples/plugin/echo_model
cp examples/plugin/agents/* "$FAE_HOST/agents/"
fae server start --port 26667
fae plugin show '*'
```

服务按 `plugins/plugins.config` 中的安装顺序加载启用插件，任一加载错误使启动失败。
目录插件在 `plugin.config` 中声明 `id`，格式为 `[a-z][a-z0-9_]{0,63}`，
目录名称可以与 ID 不同。安装保留目录名，并在安装清单的 `directory_path` 中记录
相对 `<fae_home>/plugins/` 的路径；该字段省略或为空时，依次查找 `<id>.py`、
`<id>/` 和 `<id>.js`。
两个绘图插件都挂在 `fae_table_image` 通道，
通过工具名分派：每个插件在 `desc`、`exec` 中处理自己的工具，其他工具交给 `next`。
加载顺序可以互换；一次调用只生成所选工具的一张图，由模型根据需求选择工具。
也可以只安装其中一个插件，并在 Agent 配置中只选择它提供的工具。

修改示例后，执行 `fae plugin install <对应目录>` 覆盖安装，运行中的服务即时加载。
使用 `fae plugin uninstall <id>` 即时卸载运行时插件，保留源码并更新配置。
`SingleAgentHook.on_query(ctx, query)` 在记忆与模型任务前处理当前输入。
查询命令可调用 `await ctx.complete_query(text)` 发送最终文本并成功结束执行；
该调用不返回，并跳过后续查询钩子。此能力仅允许在 `on_query` 的原始上下文中使用。
服务未运行时，安装和卸载只更新文件及配置，下次启动按配置加载。
修改 Agent 定义后，下一次 Execution 重新加载；当前 Execution 及其子调用保持原定义和指纹。
环境变量需在服务启动前设置；已经运行的服务不会继承客户端的新环境变量。

## 1. Single Agent：ctx、session 和日志

```bash
fae agent --agent-id plugin_demo "  你好，插件  "
```

首先看到 `[single-agent-plugin] agent=plugin_demo，已收到请求，开始处理。`，
随后看到模型响应 `[model-plugin] 你好，插件`。`on_query` 去除了两端空白，
`on_prompt` 补充了一句规则；没有重写的方法继续默认透传。

代码演示固定的 `ctx.execution_id/invocation_id`、`await ctx.read_summary()`、
`await ctx.export_context()` 和 `ctx.session.send([TextContent(...)])` 的 output 回执。
用户、执行状态、实际 Agent 和 workspace 从公共 DTO 读取；运行中使用
`latest_execution_view.effective.workspace`，即本次固定的执行目录。
session 可能为空，示例先检查再发送。提示消息不进入模型历史。
日志使用 `logging` 写入 stderr，可在 `$FAE_HOST/server/server.log` 中查看
`[single-agent-plugin]` 的上下文、发送回执及 `on_save` 记录。

## 2. Tool：用 table_demo 选择表格生成或折线图生成

`table_demo_config.json` 中的挂载配置为：

```json
{
  "model": {"model": "gpt-4o-mini"},
  "tools": ["fae_table_image__generate", "fae_table_image__line_chart"]
}
```

加载插件提供工具实现；Agent 的 `tools` 数组选择模型可调用的工具。
已有 Agent 也可把该工具名加入自己的 `tools`。
表格与折线图 Agent 使用支持 tool calling 的真实模型，需要配置其模型名和
`OPENAI_API_KEY`（以及所用 OpenAI 兼容服务的配置），并在启动服务前设置凭据。
已有模型配置可直接用于这个 Agent。

```bash
fae agent --agent-id table_demo --workspace /tmp \
  '请生成表格，path 为 plugin-table.png，x 为 ["Jan","Feb","Mar"]，y 为 [120,180,150]，title 为 Sales。'

fae agent --agent-id table_demo --workspace /tmp \
  '请生成折线图，path 为 plugin-line.png，x 为 ["Jan","Feb","Mar"]，y 为 [120,180,150]，title 为 Sales，x_label 为 Month，y_label 为 Revenue。'
```

模型能看到两个工具的独立描述和参数：需要明细时选择“表格生成”，需要趋势时
选择“折线图生成”。用户要求两种图时分别调用两个工具，并使用不同输出路径。
两个工具使用相同的参数名称，例如：

```json
{
  "path": "/tmp/plugin-table.png",
  "x": ["Jan", "Feb", "Mar"],
  "y": [120, 180, 150],
  "title": "Sales",
  "x_label": "Month",
  "y_label": "Revenue"
}
```

x/y 必须等长，最多 100 对。表格 x/y 都可以是文字或数字；
折线图 x 可以是文字或有限数字，y 必须为有限数字。文字 x 等距排列，
纯数字 x 按数值定位，连线保持输入顺序；支持单点、恒定值及负数。`path` 只接受 `.png`，
相对路径基于实际 Agent workspace，父目录自动创建，同名文件会覆盖。
每次工具调用只生成一张图，保存到指定的 `path`，并发送对应插件的 session 提示。
工具返回 JSON 字符串；表格结果包含 `path`、`rows`、`width`、`height`：

```json
{
  "path": "/tmp/plugin-table.png",
  "rows": 3,
  "width": 408,
  "height": 272
}
```

折线图结果包含 `path`、`points`、`width`、`height`：

```json
{"path": "/tmp/plugin-line.png", "points": 3, "width": 1000, "height": 600}
```

表格尺寸根据文字长度计算；折线图固定为 1000 × 600。
返回路径指向运行 FAE 服务的机器；示例不会自动上传文件。
Pillow 使用内置英文字体；中文标题/内容需传入支持中文的 TTF/OTF/TTC
绝对路径 `font_path`，例如安装 Noto Sans CJK 后的实际字体路径。

只验证 Python 绘图、不调用模型时，可在仓库根目录运行：

```bash
"$FAE_PLUGIN_PYTHON" - <<'PY'
import runpy
plugin = runpy.run_path("examples/plugin/table_image/plugin.py")
result = plugin["render_table"]({
    "path": "/tmp/plugin-table.png",
    "x": ["Jan", "Feb", "Mar"],
    "y": [120, 180, 150],
    "title": "Sales",
}, None)
print(result)
chart = runpy.run_path("examples/plugin/table_line_chart/plugin.py")
print(chart["render_line_chart"]({
    "path": "/tmp/plugin-line.png",
    "x": ["Jan", "Feb", "Mar"], "y": [120,180,150], "title": "Sales",
}, None))
PY
```

不使用真实模型凭据的完整自动测试：

```bash
cargo build -p fae
FAE_TEST_BINARY="$PWD/target/debug/fae" \
  "$FAE_PLUGIN_PYTHON" -B examples/plugin/test_table_demo.py
```

测试在临时 home 启动真实 FAE 服务，加载这两个插件，并通过 `table_demo` 调用工具。
本地 OpenAI 测试服务分别根据表格和折线图请求选择工具；验证两个工具均可见、
每次只执行所选插件、只产生对应的 session 提示及一张真实 PNG。
单元测试还验证两种 chain 加载顺序均可分派工具，随后停止服务并清理临时目录。
另一个本地服务用例加载 single_agent 和 echo_model，验证公共上下文读取、
独立插件输出、输入清理以及通知不写入历史。
未设置 `FAE_TEST_BINARY` 时只运行绘图及 chain 单元测试。

## 3. Model：带标识回显

```bash
fae agent --agent-id model_demo "hello model"
```

预期响应为 `[model-plugin] hello model`。这个模型本地运行，不需要模型凭据；
`EchoModel.match_model(ctx, model)` 判断名称是否为 `plugin:echo_model/default`，
挂载配置仅包含 `point` 和 `implementation`，不声明模型名称。
可以改判断方法来支持多个名称或一个前缀，并同步调整 Agent 的 `model.model`。
Agent 正常流式调用它，`request.stream=False` 时也返回合法完整响应。
它只回显最后一条用户文本，不执行推理、图片识别或 tool calling。
因此表格 Agent 应使用真实模型，而 `plugin_demo` 与 `model_demo` 可直接
用它体验 Hook 和模型挂载。

体验完后执行 `fae server stop` 停止这个独立 home 的服务。
完整 SDK API 见 [Python SDK](../../python/fae-plugin-py/README.md)。

更新已有模型示例时，执行 `fae plugin install examples/plugin/echo_model`。
旧版本 plugin.config 中的 model 字段已移除；判断逻辑改在 match_model 中实现。
