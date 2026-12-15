# 第 29 轮 · 插件 UI 搜索的 Site 版本与 Hook 修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项执行，以 `- [ ]` 跟踪进度。

**目标**　Site 换地址或凭据后旧句柄和旧缓存失效，插件 UI 搜索遵循宿主的站点筛选和结果规则。

**架构**　签发、接收、执行和缓存读取共用同一份服务端 Site 观察值。使用现有搜索 Hook 的输入、结果和顺序，在最终结果上生成分页和候选句柄。

**技术栈**　Rust 2024、axum、SQLite、现有 UiHandle、WASM 测试策略。

**依据**　静态审查 `92eab65f...fd7f5b8f`。[UiHandle 契约](../../plugins/frontend.md#L201-L203)、[搜索 Hook](../../plugins/authoring.md#L329-L330)、[统一搜索设计](../specs/2026-11-03-plugin-system-design.md#L129-L134)。这里将管理员通过插件 UI 发起的 indexer.search 视为手动搜索，与已有宿主手动搜索采用同一策略。

## 共同约束

按 [AGENTS.md](../../../AGENTS.md) 使用本地 Provider 与现有策略包。维持 10 分钟句柄有效期、页码 1–100、单次结果最多 50 条以及主体、包代次、授权目标和 cause 检查。不得把 URL、Cookie 或服务端凭据加入返回值或日志。读快照仅用于读，离开快照后再执行网络操作。

## 复核重点

1. 获取句柄后修改同 ID 站点，旧句柄提交失败，见任务 1。
2. 排队时更换账号，任务不能用新账号查询，见任务 1。
3. 多站操作完成后一个站点换域，旧游标不能签发候选，见任务 1。
4. search.before 拒绝、缩小范围或修改关键词时，实际查询遵循结果，见任务 2。
5. 第一批 50 条被过滤，后续保留项能进入缓存且顺序正确，见任务 2。

## 任务 1　P2 旧 Site 句柄及结果跨站点变更继续有效

[句柄签发](../../../crates/api/src/plugins/ui_queries.rs#L509-L544)记录 revision，[转换为命令](../../../crates/api/src/plugins/admin_command_handles.rs#L27-L42)只留下 ID。[执行](../../../crates/api/src/plugins/ui_indexer.rs#L350-L370)重新读取当前站点，[缓存](../../../crates/api/src/plugins/ui_indexer.rs#L14-L61)没有比较站点观察值。普通插件可在站点配置变化后继续使用旧选择。

- [ ] 在 `crates/api/tests/plugin_ui_review_remediation/indexer_pages.rs` 注册 `indexer_pages/round29.rs`。写 `round29_site_binding`。拆开 Fixture.submit 的 handles.resolve 和 commands 请求，在签发后、提交后执行前、首个缓存页返回后三个时刻分别更新 URL 或手工替换凭据。断言旧句柄 `assert_eq!(body["error"]["code"], "plugin.stale_handle")`，排队任务不能发布新站点内容，旧缓存续页无新 handle。使用新句柄能正常搜索。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test api_suite_4 round29_site_binding -- --test-threads=4`，预期旧句柄仍获接收或旧缓存仍能读取。
- [ ] 改 `crates/api/src/plugins/ui_handles.rs`、`crates/api/src/plugins/ui_queries.rs` 和 `crates/api/src/plugins/admin_command_handles.rs`。增加宿主内部 `SiteBinding { site_id: SiteId, revision: i64, credential_epoch: String }`。签发时从同一个 `observe_site` 取值，用 `credential_epoch().storage_key()` 取得代次并绑定签名，解析单个及多个句柄时逐站重验。在 `crates/api/src/plugins/admin_ops.rs` 的 `accept_admin_command_in_store` 序列化前把服务端生成的绑定写入内部命令负载。拒绝客户端提供绑定字段。允许原始 ID 的管理员入口也在接收时获取当前绑定。
- [ ] 改 `crates/api/src/plugins/ui_indexer.rs`，增加 `checked_sites(state: &ApiState, bindings: &[SiteBinding]) -> Result<Vec<Site>, PluginServiceError>`。执行时直接用通过校验的 Site 快照。查询完成再核对，避免发布换域前的结果。在 `crates/store/src/plugins/operation_payloads.rs` 提供按 operation 读取内部绑定的受限只读接口，限定 indexer.search 并校验主体、Plugin 和安全域，不对外提供原始命令内容，缓存先验证主体、插件、代次、成功状态和全部绑定，再做游标解码和签发。保持服务端观察值不进入 UI 结果。
- [ ] 重跑本项并补同 ID 删除重建、多站中仅一个变化、无变化翻页对照。提交 `fix(plugins): bind search handles and cached results to observed sites`。

## 任务 2　P2 UI 搜索直接返回未经搜索策略处理的候选

[当前搜索](../../../crates/api/src/plugins/ui_indexer.rs#L369-L399)直接截断 Provider 返回值。相比[现有候选管线](../../../crates/api/src/plugins/search_candidates.rs#L12-L38)，这里未应用 search.before、search.site.after 和 search.after。管理员可在插件 UI 看到普通搜索已过滤的资源。

- [ ] 在同一 `indexer_pages/round29.rs` 写 `round29_search_policy`。复用 `crates/api/tests/plugin_hook_catalog.rs` 的策略包与 reject-me、标题 A 夹具。用同一关键词和站点分别走宿主搜索与 UI 命令，读取 operation 和缓存页。验证拒绝后没有可用结果，允许时 `assert!(items.iter().all(|v| v["title"] != "A"))`，同时断言 B 保留。
- [ ] 用任务 1 命令过滤 `round29_search_policy`，预期 A 出现在结果中。
- [ ] 修改 `crates/api/src/plugins/ui_indexer.rs` 的 `execute_indexer_search_command`。完成任务 1 的站点校验后按下列顺序调用现有接口，拒绝或无站点时直接返回，禁止回退到原站点列表。返回结果的首站 ID 取自准入集合。

```rust
let sb = super::hooks_runtime::run_search_before(
    state, sites, search_term.to_owned(), page, Vec::new(),
);
if sb.rejected_reason.is_some() || sb.sites.is_empty() {
    return ExternalEffectStep::Rejected { phase: "search-policy-rejected".into() };
}
let outcome = state.indexer.search_page_categories(
    &sb.sites, &sb.keyword, page, &sb.categories,
);
let approved = super::search_candidates::apply_search_results(
    state, &sb.sites, &sb.keyword, page, &sb.categories, outcome,
);
```

- [ ] 仅对 approved 执行 `into_iter().take(50)` 和现有字段映射。加测站点缩减、改词、第二页、前 50 项被过滤及跨站重排，校验候选句柄对应缓存绝对位置。重跑 `api_suite_4` 的 `indexer_pages` 和 `plugin_hook_catalog` 两个过滤组。
- [ ] 提交 `fix(plugins): apply host search hooks before caching UI candidates`。
