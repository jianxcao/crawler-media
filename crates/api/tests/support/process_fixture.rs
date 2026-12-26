use std::path::PathBuf;

pub fn fixture_binary_path() -> PathBuf {
    if let Some(raw) = std::env::var_os("CM_TEST_PROCESS_FIXTURE")
        && !raw.is_empty()
    {
        let path = PathBuf::from(raw);
        assert!(
            path.is_file(),
            "CM_TEST_PROCESS_FIXTURE points to missing binary {}; run tests via `python3 scripts/with-build-lock.py` or build `sdk/Cargo.toml -p process-fixture`",
            path.display()
        );
        return path;
    }
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../sdk/target/debug/process-fixture");
    assert!(
        path.is_file(),
        "missing SDK process-fixture binary at {}; run tests via `python3 scripts/with-build-lock.py` or run `cargo build --locked --manifest-path sdk/Cargo.toml -p process-fixture --target-dir sdk/target`",
        path.display()
    );
    path
}
