# 远程子 Agent

在父 Agent 的 `sub_agents` 中声明本地或远程子 Agent。模型继续调用 `agent({"agent_id":"…","input":"…"})`。本地调用沿用现有执行链路；远程调用使用 FAE 的公共会话 WebSocket，沿用父 Session 的 `session_id`，并可指定远端工作区。

## 配置与校验

```json
{
  "sub_agents": [
    {"type": "local", "id": "reviewer"},
    {
      "type": "cloud",
      "id": "researcher",
      "addr": "ws://192.0.2.10:80",
      "token": "",
      "desc": "查询资料并返回有来源的结论",
      "workspace": "/srv/research"
    }
  ]
}
```

| 字段 | `local` | `cloud` |
| --- | --- | --- |
| `id` | 本地 Agent 配置 ID | 远端 Agent 配置 ID，也是模型调用时使用的 ID |
| `desc` | 从本地子 Agent 的 `agent.desc` 读取 | 必填，去掉首尾空白后不能为空；构建父 Agent 时无需连接远端 |
| `addr` | 不适用 | 必填。支持 `ws://host:port` 和 `wss://host:port`，显式指定端口，不接受自定义路径、查询、片段或用户信息 |
| `token` | 不适用 | 非空时用配置值；省略或 `""` 时读取运行父 Agent 的进程环境变量 `FAE_TUI_TOKEN` |
| `workspace` | 不适用 | 可选。填写远端服务上的绝对目录，只覆盖本次委派执行的工作区；省略、`null` 或留空时使用远端会话的默认工作区 |

`sub_agents` 采用以 `type` 区分变体的 Rust enum。同一父 Agent 下 `id` 必须唯一，两个类型间也不例外；本地继续拒绝挂载自身。远端 `id` 在目标服务上解析，可以和父服务上的 Agent 同名。保留旧字符串配置的读取兼容：`"reviewer"` 等价于 `{"type":"local","id":"reviewer"}`，示例和新写出的配置统一使用对象格式。

凭证在实际调用时解析，沿用当前 Bearer token 的可见 ASCII 字符校验。环境变量缺失、为空或凭证非法时返回调用错误；不读取本地 token 文件，也不在鉴权失败后更换凭证重试。`addr` 和 `token` 属于内部路由，工具参数和 Prompt 只公开子 Agent 的 `id`、`desc`；凭证在调试输出和错误中脱敏。

## 会话与协议

远程子 Agent 连接 `<addr>/api/0.1.0/session`，通过 `Authorization: Bearer <token>` 鉴权。沿用已有路由、事件、响应信封、内容类型和 `api_version: "0.1.0"`。

公共 `session/create` 要求信封中的 `session` 为 `null`。为让首次委派也能保持同一 ID，远程客户端在 `payload` 传可选 `session_id`，沿用现有 ID 类型和校验。省略时服务按原有规则分配 ID。显式指定仅用于公共会话路由的 Agent 目标；飞书和本地 TUI 默认会话入口仍由服务按各自现有规则确定身份。首次调用示例：

```json
{
  "api_version": "0.1.0",
  "request_id": "remote-create-1",
  "event": "/request/session/create",
  "session": null,
  "plan": {"plan_id": "single_agent"},
  "payload": {"agent_id": "researcher", "session_id": "parent-session-id"}
}
```

指定 ID 的创建请求按「打开或创建」处理：同一目标、远端有效用户和 ID 的活跃 Session 直接复用；只有快照时按同一身份恢复；否则才创建。服务在会话注册时检查冲突，避免并发打开时生成两个实例。公共会话后续仅凭 `session_id` 查找，因此同一远端服务当前不能为不同目标或有效用户同时挂载相同的公共 Session ID。若 ID 已被其他目标或用户占用，调用返回冲突；不改绑现有 Session，不另造 ID。远端用户仍由远端服务从目标 Agent 配置解析，不转发父会话的用户身份。

创建会话时省略 `workspace`：已有会话使用远端保存的目录，新会话按 `SessionWorkspace` 的现有逻辑使用远端服务进程的当前目录。配置了非空 `workspace` 时，远程客户端在 `execution/start` 中传入该目录，由远端校验它是否为存在的绝对目录。该覆盖不会修改会话保存的工作区。父工作区、客户端当前目录和对话历史均不随请求传输，必要的任务上下文通过 `input` 提供。

旧服务不认识新字段，不能按指定 ID 打开或创建会话，因此远端服务需要先升级。原有客户端省略该字段时行为不变。

## 调用与取消

1. 父 Agent 从当前执行绑定读取 `session_id`，通过可信的工具调用元数据选择 `local` 或 `cloud`。`local` 继续走 `Engine::fork_call` 和现有递归检查；`cloud` 缺少父会话 ID 时返回工具错误，不生成替代 ID。
2. 远程客户端用上述 `session/create` 打开会话，核对响应中的 ID 和 Agent 目标。随后以同一个 `session.session_id` 发送 `/request/session/execution/start`，将 `input` 封装为标准文本内容块。开始请求使用独立 `request_id`，有非空 `workspace` 配置时覆盖本次执行的工作区。
3. 得到远端 `execution_id` 后，通过 `/request/session/execution/get` 按该 ID 查询终态，不拉取中间流。成功时按现有 `ExecutionOutcome` 规则将最终内容转成 `agent` 工具结果，失败、取消和会话忙分别返回对应的工具错误。同一远端 Session 同时最多运行一次执行，并发请求由现有会话忙规则处理。
4. 父执行取消或远程调用达到 10 分钟等待上限时，已拿到远端 `execution_id` 的调用使用同一 Session ID 显式发送 `/request/session/execution/stop`，最多等待 5 秒。若开始请求已经发出但未收到回包，可用 `execution/get` 的 `input_request_id` 查询受理事实，确认执行 ID 后再停止。网络异常时尝试只读恢复，不自动重发 `execution/start`；无法确认结果时返回状态未知。

本地子 Agent 仍是父 Execution 的子 Invocation。远程子 Agent 在目标服务上运行独立的根 Execution；共享的仅是 Session ID 的值。关闭 WebSocket 不会终止远端执行。两端不传输祖先调用链；如果远程委派绕回仍在执行的同一会话，现有会话忙规则会拒绝再次启动。

## 实现位置

| 位置 | 改动 |
| --- | --- |
| [`crates/fae-agent`](../../crates/fae-agent/src/plan/single_agent/sub_agent.rs) | 子 Agent 配置、解析和可信工具调用元数据 |
| [`crates/fae-engine`](../../crates/fae-engine/src/tools/agent/remote.rs) | 远程会话客户端，与 CLI 共享 WebSocket 传输和结果解码 |
| [`app/fae`](../../app/fae/src/server/registry.rs) | 按指定 ID 打开或创建会话；飞书网关只遍历本地子 Agent 依赖 |
