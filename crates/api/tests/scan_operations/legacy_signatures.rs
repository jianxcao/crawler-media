use super::PresenceFixture;

/// 无法证明等价的旧签名必须取消，绝不能升级成当前配置去扫新 scope。
///
/// 场景：旧根 `/old,movies`（签名 `movie:1:/old,movies`），根随后改成 `/new`；
/// 逗号切分 2 段 ≠ count 1。修复前会被判为「只是格式歧义」并升级成 `/new` 的签名，
/// 于是照扫新 scope 并把 `/new` 的文件登记进台账。
#[tokio::test]
async fn ambiguous_legacy_signature_after_scope_change_is_cancelled() {
    let fix = PresenceFixture::new();
    let old_root = fix.dir.path().join("old,movies");
    let new_root = fix.dir.path().join("new");
    std::fs::create_dir_all(&old_root).unwrap();
    std::fs::create_dir_all(&new_root).unwrap();
    std::fs::write(old_root.join("Old (2024).mkv"), b"old").unwrap();
    std::fs::write(new_root.join("New (2024).mkv"), b"new").unwrap();

    // 1. 旧配置：唯一根路径里含逗号 → 旧编码 `movie:1:<old_root>` 有歧义。
    {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .update_library(
                &fix.library_id,
                None,
                Some(&[old_root.to_str().unwrap()]),
                None,
            )
            .unwrap();
    }
    let legacy = fix.legacy_scope_signature();
    assert!(
        legacy.contains("old,movies"),
        "测试前提：旧签名来自含逗号的旧根: {legacy}"
    );
    assert_eq!(
        legacy.split(',').count(),
        2,
        "测试前提：旧编码逗号切分 2 段 ≠ count 1: {legacy}"
    );

    // 2. operation 入队前配置已经改成另一个根。
    {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .update_library(
                &fix.library_id,
                None,
                Some(&[new_root.to_str().unwrap()]),
                None,
            )
            .unwrap();
    }

    // 3. 遗留 operation 仍带着旧签名。
    let op = {
        let store = fix.state.store();
        let guard = store.as_ref();
        guard
            .enqueue_scan(&fix.library_id, &legacy, &[], 1000)
            .unwrap()
    };

    fix.state.scan_coordinator.trigger_next(&fix.state);
    let done = fix.wait_scan_terminal_op(&op.id).await;
    assert_eq!(
        done.status,
        store::ScanOperationStatus::Cancelled,
        "无法证明等价的旧签名必须取消，而不是升级到当前配置: {}",
        done.report
    );
    assert_eq!(done.report["error"], "library.scope_changed");
    assert_eq!(done.scope_signature, legacy, "取消时不得改写签名");
    assert!(
        fix.state.store().list_file_coverage().unwrap().is_empty(),
        "取消的 operation 不得登记任何文件（尤其不能扫新根）"
    );
}
