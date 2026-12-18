# 第 34 轮 · 媒体匹配与翻译回退修复方案

> **For agentic workers** — 实施时必须使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans`，用 `- [ ]` 逐项跟踪。

**目标**　同名同年时保留证据不足的歧义，保证简介和标语能回退到可用翻译。

**架构**　保留 CatalogHit 中未知值的含义，在自动匹配决策处收紧判定。在 media 的翻译选取处先清洗每条候选，再按照现有语言顺序选择。

**技术栈**　Rust 2024、api、media、离线 CatalogGet 夹具。

**依据**　审查 `92eab65f...79a16d59`。[匹配决策](../../../crates/api/src/auto_resolve/matching.rs#L186-L216)、[可选评分字段](../../../crates/media/src/parse.rs#L103-L113)、[详情清洗](../../../crates/media/src/metadata.rs#L291-L307)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。每个任务先在公开行为边界复现失败，再实施并回归。仅提交该任务相关改动。保持已有搜索顺序、年份约束和语言偏好。测试使用独立临时缓存，无需访问外网。

## 复核重点

1. 票数未知与明确为零分别覆盖，见任务 1。
2. 双方有背景图时，热度缺失、五倍临界值分别验证，见任务 1。
3. 同名不同年及两边均有投票时保持保守判断，见任务 1。
4. 精确地区翻译为空时先找同语言有效值，见任务 2。
5. 简介、标语独立回退，不覆盖有效顶层文本，见任务 2。

## 任务 1　P2 缺失票数和热度的候选被当成零票冷门作品

独立夹具加载实际匹配模块，构造同名、同年、不同 ID、海报和背景图均完整的两个候选。A 有 25 票、评分 8、热度 20，B 缺失票数和热度。实际返回 Matched，预期为 Ambiguous。[判定代码](../../../crates/api/src/auto_resolve/matching.rs#L201-L214)将两个未知值都补成零，[自动识别入口](../../../crates/api/src/auto_resolve.rs#L79-L89)因此可能为媒体选择错误的 TMDB ID。

- [ ] 在 [auto_resolve_matching.rs](../../../crates/api/tests/auto_resolve_matching.rs#L254-L319) 复用 `rich_hit` 和 `resolve`，用两组顺序测试上述输入及两个独立变体。B 无背景图且票数未知，或 B 票数明确为 0、有背景图且热度未知，均应满足 `assert!(resolve(&wanted, vec![a, b]).is_none())`。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --test auto_resolve_matching -- --test-threads=4`，确认缺失字段时发生误选。加入零票无背景图、零票且热度 4 与 4.1 的对照。
- [ ] 修改 `crates/api/src/auto_resolve/matching.rs` 的 `select_dominant_primary`。所有竞争者必须满足 `other.vote_count == Some(0)`。若其有背景图，使用 `primary.popularity.zip(other.popularity).is_some_and(|(p, q)| p.is_finite() && q.is_finite() && p > 0.0 && q >= 0.0 && p >= q * MIN_POPULARITY_RATIO)`。保留唯一主候选、最低票数和图像要求，不改变相同 ID 去重规则。
- [ ] 重跑上述测试。明确的零票且无背景图，或明确达到五倍热度时仍可选择 A。热度 4.1、多个有票作品、年份冲突均不自动绑定。
- [ ] 提交 `fix(api): preserve unknown signals during catalog disambiguation`。

## 任务 2　P2 只有零宽字符的翻译挡住后续有效简介或标语

以真实 Tmdb 客户端和内存响应复现。顶层 overview 为空，zh-CN 仅含 U+200B，en-US 为 English。[translated_text](../../../crates/media/src/metadata.rs#L405-L436)用 trim 接受中文文本并提前返回，外层清洗后得到 None。相同语言分支的 find_map 也会在过滤前停在第一条空字符串。

- [ ] 在 `crates/media/tests/tmdb_language.rs` 参考 RichSearch 实现 CatalogGet，以 `Tmdb::new_at` 和临时缓存读取 `details_with_meta(domain::MediaKind::Movie, "1")`。断言 `assert_eq!(meta.overview.as_deref(), Some("English"))`。为 tagline 增加首条空、后一条同语言有效、再后一条英文的样例，断言选中同语言文本。
- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p media --test tmdb_language -- --test-threads=4`，确认丢失有效值。加入所有翻译均为空和顶层非空两种对照。
- [ ] 修改 `crates/media/src/metadata.rs`。在 `translated_text` 内将单条候选的选取写成 `clean_opt_text(translation_value(&row.data, field).map(str::to_owned))`。每个优先语言先过滤精确地区，再过滤同语言，两次都对清洗结果执行 find_map。第一轮精确地区没有有效文本时继续第二轮。顶层字段仍先清洗，移除对已清洗翻译的重复处理。
- [ ] 重跑上述命令和 `python3 scripts/with-build-lock.py cargo test -j4 -p media -- --test-threads=4`。核实空值为 None，有效顶层文本优先，跨语言时也遵守偏好顺序。
- [ ] 提交 `fix(media): clean each translation before choosing a fallback`。
