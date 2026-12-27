# Transmission 回环测试与失败诊断 Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** 消除本地 RPC 测试服务在请求体尚未到达时提前响应的竞态，保留对标签能力的真实断言。

**Architecture:** 仅修改集成测试服务的 TCP 请求读取方式。将未能复现的媒体探测超时单独记录，避免据一次超时修改生产调度。

**Tech Stack:** Rust 2024、SQLite、Tokio、本地 TCP 回环、Nextest、标准库 TcpStream。

**Spec:** [审查总览](2026-12-27-marker-detection-review-048a49e3-index.md)、[仓库约束](../../../AGENTS.md)、[ADR-0008](../../../docs/adr/0008-sqlite-system-of-record.md)、[ADR-0012](../../../docs/adr/0012-library-removal.md)。

## Global Constraints

- 基于 `origin/main@92eab65f...feat/marker-detection@048a49e3`。本次仅提供方案。勾选框和提交说明供后续实施，当前未改产品代码或提交。
- 先按[附录](2026-12-27-marker-detection-review-048a49e3-reproductions.md)在隔离副本应用测试，再从副本根目录运行各任务的命令。每个筛选必须命中列出的测试。通过后按[总览](2026-12-27-marker-detection-review-048a49e3-index.md)做最终验收。
- 每库一个 writer，读使用读池，取得实际 writer 后复核准入。禁止嵌套 writer。任何锁不得跨 `.await`、网络或文件 IO。跨库更新必须可恢复。
- 不加兼容层和迁移垫片。生产 Rust 文件上限 800 行，函数上限 120 行，测试文件上限 3000 行。保持现有的远程读取并发 1、间隔 500ms 和媒体信息 worker 默认 1。

## Review Focus

1. T1 请求头和 JSON 分两次到达时，版本仍应返回 16。
2. T1 请求体切成多段、Content-Length 大小写不同，服务仍读取完整正文。
3. T1 请求体提前断开、声明长度不正确或 JSON 无效时，不能伪造成功响应。
4. T1 Session ID 变化与 409 重试仍遵守会话区分，不能影响新会话任务。
5. T1 等待请求体不得阻止夹具在现有有界超时内停止。

---

## 文件分工

- 修改 [crates/downloader/tests/transmission.rs](../../../crates/downloader/tests/transmission.rs#L646) 的 `round9_rpc_versions` 模块。`StatefulTxStub` 和 `SessionSwitchStub` 共用同一种读取实现。
- 保持 [crates/downloader/src/transmission.rs](../../../crates/downloader/src/transmission.rs#L79) 的版本探测和 `supports_labels` 判定不变。此次证据来自本机测试服务，没有访问实际下载器。
- 另见 [crates/api/tests/probe_source_races.rs](../../../crates/api/tests/probe_source_races.rs#L240) 的诊断建议。该项未计入缺陷数量。

### T1 · P2 · 本地 Transmission 测试服务将未读完整的请求误判为成功

[监听器](../../../crates/downloader/tests/transmission.rs#L648) 为非阻塞模式。两个 accept 分支只设置读取超时，[读循环](../../../crates/downloader/tests/transmission.rs#L869) 遇任意错误立即结束。请求头先到时，读到的正文可能为空，[解析](../../../crates/downloader/tests/transmission.rs#L673) 将它替换为 `{}`，未识别方法又返回成功和空 `arguments`。客户端从中读不到版本，于是 [标签能力断言](../../../crates/downloader/tests/transmission.rs#L918) 失败。本次没有抓到全量失败瞬间的原始网络报文，分段请求已独立重现相同的版本缺失症状。

**接口**　将私有测试函数收拢为 `fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<String>`。只改变 accept 得到的连接，保留监听器的非阻塞停止逻辑和 2 秒读超时。

- [ ] **1. 先加测试。** `review048a_split_rpc_body` 通过真实回环 socket 先写 Content-Length 和头结束符，60ms 后写 `session-get` 正文。附录中的耗时仅为制造分段输入。另用分片正文、请求体未完成就关闭写端、无效 JSON、停止期间空闲连接和现有会话轮换用例检查上方五项。

```rust
assert_eq!(json["arguments"]["rpc-version"], 16);
```

- [ ] **2. 运行以下命令。** 修复前分段发送返回 HTTP 200，内容为 `{"arguments":{},"result":"success"}`，断言 `Null != 16`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test transmission round9_rpc_versions -- --test-threads=4 --nocapture
```

- [ ] **3. 显式设置连接模式。** 在 [第一个 accept 分支](../../../crates/downloader/tests/transmission.rs#L669) 和 [第二个 accept 分支](../../../crates/downloader/tests/transmission.rs#L1099) 共用的读取入口执行如下初始化，去掉重复且忽略错误的超时设置。保持接收线程可退出。

```rust
stream.set_nonblocking(false)?;
stream.set_read_timeout(Some(std::time::Duration::from_secs(2)))?;
```

- [ ] **4. 区分完整消息和读取错误。** 按头结束符分离头与正文，仅拆一次，用 `eq_ignore_ascii_case` 比较字段名，解析必需的 Content-Length，直到读取指定字节数才返回成功。对 Interrupted 重读，提前 EOF 返回 UnexpectedEof，超时、非法长度和无效 JSON 返回失败。接收线程记录不含凭据的错误并结束该次请求，禁止用空 JSON 补全。两个桩都只在拿到完整 RPC 后处理方法。
- [ ] **5. 复跑步骤 2 和本文件全部测试。** 当前只在临时副本为两个连接各增加一行 `set_nonblocking(false)` 做对照。分段请求、RPC 版本与会话轮换三项全部通过。其他建议尚未实施。后续提交建议为 `test(downloader): read complete RPC bodies in Transmission fixtures`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p downloader --test transmission -- --test-threads=4
```

## 未定性观察 · 媒体探测测试一次超时

`partial_refresh_checks_comparison_inputs_outside_its_lease` 在全量运行时于 [第 267 行](../../../crates/api/tests/probe_source_races.rs#L267) 返回 `Elapsed(())`。同一 3 秒窗口依次等待 `engine.replaced` 和两个单元均为 `queued`。没有失败日志能确定停在哪一段，也没有执行到错误标记被写入的断言。该测试文件与 `origin/main` 一致，依赖的 [测试数据](../../../crates/api/tests/probe_retry_support.rs#L257) 和探测逻辑有改动。

在原版测试二进制单独复跑两个套件，24 项通过。再由仓库包装器用一个槽运行原编译产物，最多四个实例并行，仅选择这个测试，32 次全部通过。未调高超时，未确认产品缺陷。

如果再次出现，先把两个等待阶段分别标识，在同一总时限内记录替换标志、假时钟、job 状态、`probe_job_units` 的 stage/status 和 `pending_probe_analysis_keys`。若尚未替换，检查 [调度与时钟推进](../../../crates/api/src/probe_manager/analysis.rs#L585)。若已替换，检查 [旧输入被拒绝后的重新排队](../../../crates/api/src/probe_manager/analysis/compute.rs#L340)，并核对实际 marker、章节和最终成功单元数。取得可重复证据后再决定是测试观察窗口还是调度行为需要修改。

```sh
python3 scripts/with-build-lock.py cargo nextest run --build-jobs 4 --test-threads 4 --no-fail-fast --show-progress=none --status-level=pass --final-status-level=fail -p api -p downloader -E 'binary(=probe_source_races) | (package(=downloader) & binary(=transmission))'
```
