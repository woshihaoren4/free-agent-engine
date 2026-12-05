# 本地 TUI 连接远端 FAE

交互式 TUI 可使用显式地址连接远端 FAE；未指定远端地址时仍由本机 `FAE_HOME` 发现服务。远端服务可以从环境变量读取双方约定的 token。两种连接都使用 WebSocket 协议 `0.1.0`。

## 使用方式

在远端机器上，通过环境注入双方约定的值，再启动 FAE：

```bash
export FAE_SERVER_TOKEN='<shared-token>'
fae server start --address 0.0.0.0 --port 6666
```

在本机启动 TUI。`--server` 一次指定协议、地址和端口，支持域名、IPv4 和带方括号的 IPv6：

```bash
export FAE_TUI_TOKEN='<shared-token>'
fae agent --server ws://10.0.0.20:6666 --agent-id reviewer
```

TUI 按 **`--token` → `FAE_TUI_TOKEN` → `<FAE_HOME>/server/server.token`** 取值，本地与远程模式顺序一致。用文件连接远端时，可通过 `--fae-home` 选一个单独目录，把双方约定的 token 存入该目录的 `server/server.token`；无需复制远端的服务发现文件。跨不可信网络时，在远端用 TLS 反向代理终止连接，本地改用 `--server wss://fae.example.com:8443`。代理转发 WebSocket Upgrade 和 `Authorization`，按需只开放下文的两个会话路由。FAE 服务本身仍监听普通 WS。

| 输入 | 规则 |
| --- | --- |
| `fae agent --server <ws(s)://地址:端口>` | 进入远程 TUI 模式。只接受 WebSocket 源地址及可选的末尾 `/`，不接受账号密码、业务路径、查询参数或片段。端口应在 `1–65535`。 |
| `--token <值>` / `FAE_TUI_TOKEN` / token 文件 | 按上述顺序选择第一个已提供的来源。只在参数未传、环境变量未设置时读取文件；文件值沿用现有的首尾空白去除规则。选中的值为空、含内部空白或格式非法，文件缺失或不可读，或握手返回 `401`，都直接报错，不尝试其他凭证。 |
| 服务端 `FAE_SERVER_TOKEN` | 服务实际启动时读取。未设置则随机生成；已设置时，服务端和 TUI 都接受任意非空的可见 ASCII 字符序列（包括 `@`），拒绝空白和控制字符。 |
| `--agent-id` / `--session-id` | 在远端查找 Agent 和会话。不传 Session ID 时，沿用 TUI 的 `default` 会话语义。 |
| `--workspace` | 远程模式下解释为远端绝对路径，由远端校验，不在本机展开 `~` 或做 `canonicalize`。未指定时不发送覆盖值：已有会话复用已保存的工作区，新会话默认使用服务端进程的当前目录。 |

远端 Agent 在服务所在机器上配置。远程 `fae agent` 仅支持交互模式，不接受 `--agent-config`、`--agent-prompt` 或尾随的一次性 Prompt。`server`、`restart`、`init`、`workflow` 等命令管理或使用本地服务。

## 服务端 token

[`server/mod.rs`](../../app/fae/src/server/mod.rs) 在服务进程启动时解析 `FAE_SERVER_TOKEN`，非法值在初始化引擎、发布服务发现文件前报错，错误不带原值。后台启动和 `restart` 通过子进程环境继承该值。

解析后的同一值同时用于 WebSocket 握手和 [`lifecycle::publish`](../../app/fae/src/server/lifecycle.rs) 写入的 `server/server.token`。保留原有私有文件权限（Unix 为 `0600`），`server.config` 不包含 token。这样远端主机上的本地 CLI 仍能完成就绪探测并管理服务。服务继续用 `Authorization: Bearer <token>`，不在日志或错误里输出 token 或完整请求头。

环境变量只在新服务进程启动时生效：复用运行中的服务不改 token；要轮换 token，给重启命令注入新值并更新客户端配置。重启时若没有再次提供环境变量，就使用新生成的随机值，不从旧 token 文件反读。普通 token 仍同时适用于 control 和会话路由；飞书路由继续使用独立的 `lark/lark.token` 和现有回环限制。

## 客户端实现

1. **区分连接来源。** [`app/args.rs`](../../app/fae/src/app/args.rs) 和 [`app/mod.rs`](../../app/fae/src/app/mod.rs) 在初始化本机 FAE home 之前分流。远程模式仅在回退到 token 文件时解析本机 FAE home 路径，不创建目录。远端地址不可达或鉴权失败时报错，不探测、不启动本地服务。
2. **共用握手与会话传输。** [`app/client.rs`](../../app/fae/src/app/client.rs) 按源地址、路由和凭证构造 WebSocket 请求。`wss://` 使用 Rustls 与预置的 WebPKI 根证书，校验证书和主机名。首次打开 `default` 使用 `/api/0.1.0/tui/session`；指定 ID、创建其他会话、查询及重连使用 `/api/0.1.0/session`。
3. **会话动作使用同一连接来源。** [`app/agent.rs`](../../app/fae/src/app/agent.rs) 和 [`session_command.rs`](../../app/fae/src/session_command.rs) 将 `/session list`、`state`、`new`、`id=`、`clean`、`/stop` 和 `/steer` 路由到选定服务。仅空闲会话可以更新已保存的工作区；活动执行的工作区不改变。
4. **从远端读取会话历史。** 远程标题显示远端地址与 Agent ID。历史使用 `conversation/list` 的 `offset` / `limit`（每页至多 100 条）：先探测尾部再取最近一页，向前翻页使用当前页的起始 offset，不显示压缩摘要。切换或清理会话时重置游标，`/clear` 只清屏并将历史位置对齐远端末尾。远程输入允许 URL 和 `data:` 图片资源；本机路径附件在提交前报错。
5. **重连保持原会话和执行。** 远程 `Client::resubscribe` 使用同一个地址和已选定的凭证来源，不读本机 `server.config`。显式或环境 token 以脱敏类型保存在进程内；文件来源在每次握手时重读同一路径。用现有 `session_id`、`stream_id` 和 `after_seq` 续订；`resume_gap` 继续按现有快照回退，流标识变化或会话已失效时提示用户重新打开会话。已完成的执行按现有终态逻辑收尾，断线期间不取消服务器任务，也不自动重发请求启动新的执行。
