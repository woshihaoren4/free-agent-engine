# 飞书网关崩溃日志方案

上次网关在创建飞书话题期间发生 Tokio 工作线程栈溢出。Rust 输出了 `stack overflow, aborting`，但现有日志缺少网关进程和当时处理阶段的信息。此次补齐异常终止标记和关键步骤日志，方便下次用同一份日志缩小排查范围。

## 实现

- 在 `app/fae/src/lark` 下新增 `crash.rs`，在 `mod.rs` 中于网关取得进程锁后、启动后台任务前安装兜底。Unix 上只处理 `SIGABRT`：使用备用信号栈（若该线程已有），以单次 `write` 向标准错误写一条固定格式的崩溃标记，然后重新发出信号，保留原有退出语义。信号处理器内不分配内存、不加锁、不做格式化、不尝试回溯。Pid 等固定字段在安装时预先生成。其他平台保留 Rust 原有错误输出和下述阶段日志。
- 在 `thread.rs` 的话题创建请求前后写入简短的阶段日志，记录时间、PID、内部收件记录 ID、尝试次数及固定结果（开始、返回、失败）。日志不写消息正文、用户身份、凭据、请求或响应内容。多个请求并发时，可按记录 ID 对照开始和结束。
- 后台沿用 `<FAE_HOME>/lark/gateway.log` 和现有轮转；前台沿用标准错误。不新增配置字段、日志文件或依赖。正常停止、普通网络错误、消息恢复和主服务的行为保持不变。

示例：

```text
2026-12-13T00:57:06.408+08:00 lark topic_create pid=3970997 receipt=<内部收件记录ID> attempt=1 phase=start
lark fatal pid=3970997 signal=SIGABRT
```

`SIGABRT` 说明进程收到了终止信号。是否由栈溢出引起，以同一份日志中的 Rust 诊断为准。使用 `SIGKILL` 结束进程时，进程本身无法记录兜底日志。

## 文档与验证

- 更新 `docs/faeplan/lark.md`、`docs/skills/fae-agent/references/lark-gateway.md` 中的排查说明，以及 `app/fae/README.md` 的网关日志入口。
- 用隔离子进程触发 `abort()`，确认日志在退出前落到标准错误，退出信号仍为 `SIGABRT`；在 Linux 再用独立子进程触发真实线程栈溢出，确认原始 Rust 诊断与兜底标记同时出现。
- 用现有模拟飞书接口的用例覆盖话题创建成功和失败，运行 `cargo fmt --check`、`cargo check --locked -p fae` 和飞书网关相关测试。验证不连接真实飞书，不重启当前服务。
