//! Verify the installed command's mutation, sealing and undo round trip.

#![forbid(unsafe_code)]

use std::process::Command;

#[test]
fn doctor_selftest_passes_all_chokepoint_checks() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let key = root.join("operator.key");
    let ledger = root.join("operator.ledger");
    let output = Command::new(env!("CARGO_BIN_EXE_am"))
        .args(["doctor", "selftest", "--format", "json"])
        .current_dir(root)
        .env("AM_INTERFACE_MODE", "cli")
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("STORAGE_ROOT", root)
        .env("DATABASE_URL", format!("sqlite:///{}/db", root.display()))
        .env("AM_DOCTOR_UNDO_KEY_FILE", &key)
        .env("AM_DOCTOR_UNDO_LEDGER_FILE", &ledger)
        .output()
        .expect("invoke doctor selftest");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(!stderr.contains("replaying unverified"), "{stderr}");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    let checks = report["checks"].as_array().unwrap();
    assert_eq!(checks.len(), 6);
    assert!(checks.iter().all(|check| check["ok"] == true), "{report}");
    let undo = checks
        .iter()
        .find(|check| check["name"] == "undo_round_trip_byte_identical")
        .unwrap();
    assert_eq!(undo["manifest_status"], "verified");
    assert_eq!(undo["actions_replayed"], 4);
    assert!(!key.exists() && !ledger.exists());
}
