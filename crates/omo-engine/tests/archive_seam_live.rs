use std::process::Command;

#[test]
#[ignore = "requires the pinned Duckomo artifact and live Open-Meteo archive access"]
fn feature_004_archive_seams_match_direct_reader_oracles() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let worker = std::env::var_os("CARGO_BIN_EXE_omo-worker")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| root.join("target/debug/omo-worker"));
    let status = Command::new("python3")
        .current_dir(&root)
        .arg("scripts/ci-verify-era5.py")
        .arg("--worker")
        .arg(worker)
        .arg("--timeout")
        .arg("1800")
        .status()
        .expect("start the feature 004 live archive oracle runner");
    assert!(
        status.success(),
        "feature 004 live archive oracle runner failed"
    );
}
