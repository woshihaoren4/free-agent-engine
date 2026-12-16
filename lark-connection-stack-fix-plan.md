# 飞书网关建连栈溢出修复方案

## 问题和证据

飞书网关在话题外收到消息后，会先用飞书 SDK 发送话题回复。SDK 的租户令牌缓存未命中时，会在回复请求的调用链内先取新令牌。两类请求都通过 `aioduct`；连接池无可用连接时会进入新建连接分支。

线上事故中，网关记录 `reply_request_start` 后，Tokio 工作线程栈溢出并以 `SIGABRT` 退出，FAE 主服务继续运行。本地 HTTP/1.1 对照能重现相同日志位置的栈溢出：工作线程栈设为 1728 KiB 时，只有“令牌过期 + 新建连接”一组失败；设为 1664 KiB 时，缓存命中后的新建连接也会失败。1728 KiB 的调试栈指向 `aioduct 0.2.6` 的建连 future，位置在令牌 HTTP 请求到达模拟服务之前。默认 2 MiB 下，本地 HTTP 对照全部通过，因此还不能认定线上 2 MiB 下的堆栈与这次复现完全一致。

## 实现

1. 在 `app/fae/src/main.rs` 中先解析一次 CLI 参数，再创建 Tokio runtime。按类型匹配 `Command::Lark` 下的 `LarkCommand::Start { foreground: true }`，仅为实际运行网关的进程设置 `thread_stack_size(4 * 1024 * 1024)`。其余命令沿用 Tokio 默认配置。
2. 后台 `fae lark start` 和 `fae restart` 已通过子进程执行 `lark start --foreground`，沿同一入口生效。复用当前进程的单个 runtime，不引入第二套 runtime、专用线程池或全局环境变量。
3. 不新增配置字段或 CLI 参数。4 MiB 是网关 runtime 的线程栈容量，增加相应的虚拟地址空间预留；线程数与调度行为保持原样。该改动为已知高栈耗路径增加余量，不改变底层 SDK 的栈开销。令牌缓存、HTTP 重试、话题去重和恢复逻辑不需要修改。

方案预检：在已有的隔离 HTTP 测试中显式设为 4 MiB，四组各连续通过 3 次，模拟服务也验证了实际请求顺序、令牌和连接。该预检不包含正式 CLI 入口改动或 HTTPS。

## 验证和验收

- 验证参数分支：`lark start --foreground` 使用增大的线程栈；`lark start` 的启动器、`lark status`、`server start` 和其他命令仍走默认配置。核对后台子进程参数确实是 `lark start --foreground`。
- 在隔离测试进程中用实际网关分发路径跑四组对照：缓存命中或过期 × 连接复用或重建。继续按请求顺序、假令牌编号和连接编号断言，验证 4 MiB 下话题回复成功，且过期组拿到新令牌后才发送 `/reply`。保留缩栈复现作为对照。
- 补本地 HTTPS 复测，优先验证“缓存过期 + 新建连接”。测试信任根只装进隔离副本，不改系统证书、生产 SDK 配置，也不接触线上飞书。分别测 2 MiB 和 4 MiB；如果 2 MiB 仍未复现，结论写明 4 MiB 通过了隔离验证，线上崩溃尚未复现。
- 执行 `cargo fmt --all -- --check`、`cargo check --locked -p fae` 和飞书网关相关测试。实现、编译和隔离验证阶段不启动或重启现有网关及 FAE 主服务。

## 同步文档

- `app/fae/README.md`：在飞书运行说明中补充实际网关进程的栈配置和覆盖的启动方式。
- `docs/faeplan/lark.md`：只记录实现后的现行行为，说明后台子进程与前台入口使用同一设置。
- `docs/skills/fae-agent/references/lark-gateway.md`：同步启动和诊断说明，不新增用户配置项。

## 实施结果

已修改 CLI 入口和上述三份文档。命令分支测试通过；隔离程序复用正式 runtime 创建逻辑，并在 Linux 工作线程上测得 4,194,304 字节。4 MiB 下，HTTP 和 HTTPS 的四组对照各通过 3 次；作为基线，2 MiB 下的本地 HTTPS 四组也各通过 3 次，未复现线上事故。

`cargo fmt --all -- --check`、`cargo check --locked -p fae` 和 `git diff --check` 通过。网关库测试 54 项通过，原有合成栈溢出测试 1 项失败：该测试自行指定 128 KiB 栈，子进程收到 `SIGSEGV`，断言预期 `SIGABRT`，未经过本次修改的 CLI 入口。正式网关和 FAE 主服务均未重启。
