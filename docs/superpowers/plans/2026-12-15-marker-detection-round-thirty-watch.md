# 第 30 轮 · Watch 经库内目录别名落盘后的回执恢复修复方案

> **For agentic workers** — 使用 `superpowers:subagent-driven-development` 或 `superpowers:executing-plans` 逐项实施，以 `- [ ]` 跟踪进度。

**目标**　同一输入经 Library 内部的目录符号链接成功落盘后，重复运行与中断恢复均能确认原文件，且只产生一次完成事件。

**架构**　接收新目标前解析父目录，在相同 Library 和根目录内选定稳定的落盘路径。查重、预留、实际放置和发布统一使用该路径，重放继续校验归属、文件版本与落盘证据。

**技术栈**　Rust 2024、Unix 目录符号链接、SQLite、现有 Watch 集成夹具。

**依据**　静态审查 `92eab65f...4ba06fcc`。[默认目标](../../../crates/api/src/watch_intake.rs#L76-L91)、[按输入版本复用回执](../../../crates/api/src/watch_intake.rs#L282-L302)、[库内路径检查](../../../crates/library/src/watch.rs#L575-L609)。

## 共同约束

遵循 [AGENTS.md](../../../AGENTS.md)。只调整新 Watch 输入的目标选择。文件系统解析在数据库事务与锁外执行。不能放宽恢复证明，不能将目标文件符号链接当作普通文件，不能跨 Library 或复用其他代次的文件。测试使用临时目录。

## 复核重点

1. 源目录为普通目录，目标父目录是指向同根目录内的符号链接，重复运行成功。
2. 文件放置后发布失败，重开后从原预留恢复。
3. 多个别名指向同一目标，批次内不能重复放置。
4. 预留后别名改指，禁止将新位置的同名文件认作原回执。
5. 配置根自身是别名时仍能工作，跨库、目标文件符号链接、来源版本变化仍拒绝错误复用。

## 任务 1　P2 预留路径与恢复路径的键不同

[新目标](../../../crates/api/src/watch_intake/receipt.rs#L183-L201)按解析后的路径查重，却把原始 dest 传入预留。[文件行](../../../crates/store/src/library_write/publish/file_row.rs#L253)使用[已记录的根别名与词法路径](../../../crates/store/src/path_key.rs#L136-L175)，不解析根内子目录的链接。下一轮的[未发布恢复](../../../crates/api/src/watch_intake/receipt.rs#L250-L256)和[已发布确认](../../../crates/api/src/watch_intake/receipt.rs#L379-L385)均要求解析后的键与持久化键相等。故原文件未变化也可能被拒绝。

- [ ] 在 `crates/api/src/watch_intake/preplanned_tests.rs` 注册 `#[cfg(unix)] #[path = "preplanned_tests/round30.rs"] mod round30;`。创建 `crates/api/src/watch_intake/preplanned_tests/round30.rs`，复用 intake_fixture 与本地 EmptyFetcher。先写正常重复运行用例。

```rust
use super::*;

#[test]
fn round30_watch_reuses_in_root_directory_alias() {
    let tmp = tempfile::tempdir().unwrap();
    let (state, intake, root) = intake_fixture(tmp.path());
    let name = "The.Matrix.1999.2160p.BluRay.mkv";
    std::fs::create_dir_all(intake.join("alias")).unwrap();
    std::fs::create_dir_all(root.join("real")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("alias")).unwrap();
    std::fs::write(intake.join("alias").join(name), b"source").unwrap();
    run(&state).unwrap();
    assert_eq!(std::fs::read(root.join("real").join(name)).unwrap(), b"source");
    drop(state);
    let (state, _, _) = intake_fixture(tmp.path());
    run(&state).unwrap();
    assert_eq!(completed_watch_event_count(state.store.as_ref()), 1);
}
```

- [ ] 运行 `python3 scripts/with-build-lock.py cargo test -j4 -p api --lib round30_watch -- --test-threads=4`。预期第二次运行报“已记录的目标无法确认”。参照[中断夹具](../../../crates/api/src/watch_intake/preplanned_tests.rs#L362-L409)，在放置成功、发布未提交时中断，重新打开同一数据目录。预期恢复前报“已保留的目标无法确认”。用公开的 file_coverage_by_id 断言单个 LedgerId 最终进入 Published。
- [ ] 在 `crates/api/src/watch_intake.rs` 引入 `fn resolve_intake_destination(root: &Path, dest: &Path) -> Result<PathBuf, String>`。先验证原始相对分量，再解析根与目标父目录的最近已存在祖先，保留尚不存在的普通子目录和原始文件名。解析失败、越界或父目录不是目录则拒绝。将物理根下的相对结果拼回配置根，保留 valid_watch_destination 所需的前缀。最后一个分量使用 symlink_metadata 验证，不跟随文件链接。
- [ ] 在 `crates/api/src/watch_intake/receipt.rs` 的 approve_new 入口使用该结果，在查询 file_coverage_by_path 前核对解析后的 LibraryId 和 root_id。对默认与 Hook 目标执行相同检查。将选定路径贯穿 destinations、reserve_intake_destination、continue_pending、new_pins、start_watch_intake_placement、placements 与 bind_placements。在实际放置前再次核对根及父目录，变化时拒绝，不重新选择目的地。保留原有普通硬链证明条件。
- [ ] 在同一测试文件补齐上述复核重点。重启前将 alias 改指空目录并放入同名不同内容的文件，断言只确认原路径或拒绝，另一路径内容不变。使用同根的两个别名检验重复目标不会覆盖，另加跨库、失效链接、Hook 和配置根别名对照。
- [ ] 重跑定向命令及 `python3 scripts/with-build-lock.py cargo test -j4 -p api --lib watch_intake -- --test-threads=4`，核对输入不丢失、无重复事件、无额外文件行。提交 `fix(watch): pin in-root destinations before intake reservation`。
