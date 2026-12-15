# 标记发布、取消与轮询修复方案

受审版本为 `feat/marker-detection` 的 `8b45ee66`，比较基线为 `origin/main` 的 `92eab65f`。本方案对应六项审查发现。实施时可使用 `superpowers:executing-plans` 逐项验收。

**目标**　云端与人工标记只在请求所针对的文件状态上生效。声纹取消保留必要的媒体信息读取。显式云同步遵守条目限流，前端能观察到检测终态，插件 CLI 能正确构建 workspace 的默认成员。

**设计依据**　`docs/api-contracts/self.md` 的章节、检测和人工标记契约，`docs/api-contracts/probe-settings.md` 的声纹队列语义，以及 `AGENTS.md` 的单写者和锁纪律。Rust 使用现有 SQLite 事务、axum 路由和 Cargo 集成测试。React 使用现有单请求轮询器与可控时钟。

**顺序**　先处理 1 和 2，两项均在 Library writer 提交前校验标记。3 至 6 可独立实施。每项先跑新增用例观察指定失败，再修改实现，重跑同一用例及相关对照，测试与实现一起提交。以下命令均从仓库根运行。

## 1. 云端发布时核实文件仍属于发起请求的 Media

`crates/api/src/http/marker_control/cloud.rs` 的 `publish_direct_cloud_marker` 检查当前文件时长及旧 Media 的 TMDB ID，却没有比较文件当前所属的 `media_id`。`crates/store/src/library_write/reassign.rs` 的 `move_file_ownership` 可以仅改变归属。对于电影，`file_id`、`FileVersion`、`UnitKey::WHOLE` 和时长都可相同。A 仍有另一份文件时，其 Media 也会继续存在。

- [x] 在 `crates/api/tests/marker_standalone_control/review_fixes/cloud_sync.rs` 添加 `cloud_sync_rejects_reidentified_file`。创建两部电影 A、B，A 有两份文件。用可阻塞的本地 TheIntroDB 服务在收到 A 的请求后暂停响应，将所选文件用 `Store::reassign_files` 重新归属到 B，再返回仅属于 A 的有效时间戳。通过 `POST .../markers/detect`、B 的标记 GET 和提交后的数据验证。
- [x] RED 预期为旧请求报告更新一项，且 B 的文件读出 A 的标记。修复后对归属变化返回已有的 `409 chapters.source_changed`，B 原有标记保持原值。对照组中，归属稳定且未锁定的文件仍然更新一项。
- [x] 从请求保留预期的 `library_id`、`media_id`、文件版本、覆盖单元、TMDB ID 和用于匹配的时长。将发布前校验纳入 `crates/store/src/library/markers/connection.rs` 的实际 Library 写事务，与 UPSERT 共用连接。复用 `validate_marker_target` 核对预期文件覆盖，比较当前绑定和有效时长。网络请求及文件源观察在获写锁前完成。并发人工锁继续按 UPSERT 的实际写入结果处理。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 cloud_sync_rejects_reidentified_file -- --test-threads=4
```

## 2. 人工标记 PUT 在提交时校验最新时长

`crates/api/src/http/marker_control/manual.rs` 的最终时长检查通过读连接执行。`store_write` 设置写入准入策略，实际 Library writer 在随后调用 `put_file_marker_checked` 时才获得。此间媒体信息刷新可以在相同 `FileVersion` 上发布更短的时长。

- [x] 在 `crates/api/tests/marker_standalone_control/manual_async_obs.rs` 增加 `manual_put_revalidates_duration_at_commit`。用目前时长 120 秒的在位文件提交结束于 90 秒的锁定标记。用同步屏障让并发探测在 PUT 已通过读侧校验、正准备获取 writer 时，先在同一文件版本上发布 60 秒的有效时长。保留一份原有合法标记作为对照。在旧代码上运行测试，预期的 `400` 断言会收到 `200`。
- [x] 在 `crates/store/src/library/markers/connection.rs` 的人工写入事务内读取该版本的最新有效时长，遵循 `known_file_duration_ms` 的来源优先级。对已知正时长校验片头和片尾的结束时间，再执行写入及截图更新。DB 读取失败通过已有 Store 错误路径返回。HTTP 层仍可提前检查格式、次序、重叠和显然越界的请求。
- [x] GREEN 断言为 `400 markers.invalid`，GET 返回原合法标记。补充时长未知、边界正好等于时长和时长增加后仍合法的用例。核对判断与写入共用 Library writer，不将磁盘观察或异步等待移入事务。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 manual_put_revalidates_duration_at_commit -- --test-threads=4
```

## 3. 声纹取消保留普通媒体信息任务

`crates/api/src/probe_manager/admission.rs` 的 `request_probe` 在声纹已启用时也会将普通自动任务写成 `force_fingerprint=true`、`overwrite_markers=false`。`crates/store/src/probe_tasks/fingerprint_control.rs` 的 `select_fingerprint_targets` 只检查前一项，导致普通的排队 `metadata` 单元也被整个取消。

- [x] 在 `crates/api/tests/marker_standalone_control/review_round2/episode_admission.rs` 增加 `cancel_preserves_automatic_metadata_with_fingerprint_enabled`。用现有可控 `TracksProbe` 占住唯一媒体信息 worker，在启用声纹的 TV Library 中，通过 `request_probe` 的 `Detail` 入口为另一份冷缓存文件排队。按 `file_id` 发起声纹取消，随后释放 worker。
- [x] RED 为 `cancelled_units=1`，媒体信息任务消失。GREEN 为 `cancelled_units=0`，文件最终可读出探测所得的轨道。另以明确提交的单集 `recapture` 作对照，同处于排队 `metadata` 时应可被取消。覆盖 `include_running` 的两个值。
- [x] 将 SQL 的 `media_probe` 条件与 `ProbeJobUnit::is_explicit_marker_detection` 的持久化语义对齐，要求 `force_fingerprint <> 0 AND overwrite_markers <> 0`。保留既有 `marker_refresh`、`fingerprint` 和 `analysis` 阶段的取消逻辑。断言对外结果，不在测试中复制 SQL。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 cancel_preserves_automatic_metadata_with_fingerprint_enabled -- --test-threads=4
```

## 4. 让显式同步遵守 TheIntroDB 的单条目限流

`crates/api/src/theintrodb_lookup.rs` 将 `SpecificMedia` 的 429 写入普通负缓存。`crates/api/src/http/marker_control/cloud.rs` 每次显式请求都清除该文件的负缓存，并设置 `force_refresh=true`。在返回给管理员的 `Retry-After` 内再次点击同步会立即访问同一条目。

- [x] 在 `crates/api/tests/marker_standalone_control/review_fixes/cloud_sync.rs` 增加 `explicit_sync_honors_specific_media_retry_after`。利用现有 `StepClock`，让上游先返回 `429`、`x-usagelimit-specificmedia-remaining: 0`、`Retry-After: 120`，下一次可用响应预置为成功。在第 10 秒再次对相同目标发起显式同步。当前第二次会消费成功响应。
- [x] 为条目限流保留具名原因、上游查询目标和到期时间。目标键与实际请求坐标、配置的服务和凭据相匹配。先检查限流，再处理 `force_refresh` 与普通无匹配缓存。保留有界容量和过期清理。命中限流时用已有 `RateLimited` 分支返回剩余秒数。
- [x] 第二次请求应得到 `429 markers.theintrodb_rate_limited` 和剩余 `Retry-After`，到期后首次请求能消费成功响应。用另一独立条目验证它仍可同步，用 `no_submissions` 后的显式刷新验证管理员仍可主动查找新数据。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 explicit_sync_honors_specific_media_retry_after -- --test-threads=4
```

## 5. 手动刷新诊断后继续跟踪活动检测

`web/components/library-item/marker-control-panel.tsx` 在轮询请求序号过期时返回 `false`。`web/lib/single-flight-poll.ts` 将它解释成终止。同一季的手动刷新仍返回 `active=true` 时，React effect 的依赖未变，因而不会重新启动轮询。

- [x] 在 `web/test/marker-standalone-control.test.mjs` 新增组件用例。首次 GET 返回活动状态，挂起第一次自动轮询。点击“刷新诊断”，让手动请求返回 `active=true`，再释放旧轮询。让服务端进入终态并推进两个以上轮询周期。旧实现停在“进行中”，完成回调触发零次。
- [x] 在 `load` 的成功和异常分支分别处理三种情况。切季、卸载或收到当前轮询的取消信号时结束。仍在同季、仅被更新的请求取代时丢弃旧响应，并允许下一轮继续。最新有效响应使用其 `active` 决定下一轮。保留“活动变为结束”时刷新章节的现有逻辑。
- [x] 验收断言为面板显示终态且 `onChanged` 恰好触发一次。分别用旧轮询迟到成功和迟到拒绝运行相同时序，再运行已有慢请求、切季和卸载的对照。

```sh
python3 scripts/with-build-lock.py node --test web/test/marker-standalone-control.test.mjs
python3 scripts/with-build-lock.py pnpm --dir web typecheck
```

## 6. Cargo workspace 根 manifest 按默认成员匹配产物

`tools/plugin/src/build_cmd.rs` 的 `resolve_selected_cargo_package_ids` 遇到包含 `[package]` 的根 manifest 会立即返回根包 ID。如果同一个 manifest 还包含 `[workspace]` 和显式的 `default-members`，`cargo build` 可只构建子包。已用无网络、无第三方依赖的真实 Cargo workspace 重现，Cargo 产出了 `hook.wasm`，CLI 随后报 `cargo build produced no .wasm component artifacts`。

- [x] 在 `tools/plugin/tests/build_cmd_regressions.rs` 增加 `build_uses_default_members_of_nonvirtual_workspace`。根包 `driver` 同时声明 `[workspace]`、`members=["hook"]`、`default-members=["hook"]`，子包 `hook` 构建合法的 policy 组件。执行 `plugin build`，验证 manifest 声明的入口字节与 Cargo 的 `hook.wasm` 一致。加上显式指定某个成员 manifest 的对照。
- [x] 根据 metadata 的 `workspace_root` 判断命令指向根 manifest 还是成员 manifest。指向 workspace 根时使用 `workspace_default_members`，即使根也是包；指向成员时使用该 manifest 对应的包 ID。产物过滤继续精确匹配 `compiler-artifact.package_id`。
- [x] 重跑普通单包、虚拟 workspace、非虚拟 workspace、传递依赖同时输出 cdylib 的用例。真实多组件歧义仍应在写文件前报错，预构建入口的字节应保持正确。测试的模拟 Cargo 元数据需补齐 `workspace_root`。

```sh
python3 scripts/with-build-lock.py cargo test -j4 -p plugin-cli --test build_cmd_regressions -- --test-threads=4
```

## 合并前验收

关键断言直接检查公开响应。`common::json_body` 返回完整信封，`common::json_data` 返回成功响应的 `data`。

```rust
// 文件在云端查询期间重新识别。
assert_eq!(sync_status, StatusCode::CONFLICT);
assert_eq!(sync_body["error"]["code"], "chapters.source_changed");

// 只有自动媒体信息单元正在排队，按该文件取消声纹。
assert_eq!(cancel_data["cancelled_units"], 0);

// 从模拟时钟的第 0 秒到第 10 秒，上游给出 120 秒的条目冷却。
assert_eq!(second_sync.status(), StatusCode::TOO_MANY_REQUESTS);
assert_eq!(second_sync.headers()["retry-after"], "110");
```

```js
// 同季手动刷新完成后，等待终态。另用迟到的拒绝响应执行一次。
await act(async () => oldPoll.resolve(activeDiagnostics));
await act(async () => { clock.tick(2000); });
assert.equal(changedCount, 1);
assert.doesNotMatch(collectText(panel.toJSON()), /进行中/);
```

- [x] 检查新 API 测试均出现在 `api_suite_4`，运行整个 `marker_standalone_control` 测试模块以及受影响 crate 的定向套件（`marker_standalone_control` 29/29、`store` 标记与声纹取消单测 5/5、`plugin-cli build_cmd_regressions` 5/5、`web` 全部测试 + lint/typecheck/build 均通过）。
- [x] 六项集成后集中执行一次全量验证，记录任何失败的测试名和实际断言：`cargo fmt --all -- --check`、`cargo clippy --all-targets -- -D warnings`、`pnpm --dir web test` 全通过；全量 `--workspace` `nextest` 6006/6007 通过、28 skipped；唯一失败为与本次改动无关的既有基线用例 `marker::capture_quantized aac48::variable_laced_aac48_floor_and_nearest_preserve_payload_pcm_and_bounds`（断言 `left: Some(144219) == right: Some(144224)`，本轮未改动 `crates/marker/`，本机 `ffmpeg version 9.1`）。

```sh
python3 scripts/with-build-lock.py cargo fmt --all -- --check
python3 scripts/with-build-lock.py pnpm --dir web test
python3 scripts/with-build-lock.py --exclusive cargo nextest run --workspace --no-fail-fast --build-jobs 8 --test-threads 8 --show-progress=none --status-level=slow --final-status-level=fail
```
