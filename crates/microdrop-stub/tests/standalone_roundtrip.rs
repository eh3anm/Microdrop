//! End-to-end integration tests for the standalone `MDROP_V1` stub append-and-execute mechanism.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use microdrop_core::{
    export_standalone_flasher, FirmwareFormat, StubConfig, StubTarget, TargetFamily,
};

fn current_stub_target() -> StubTarget {
    if cfg!(target_os = "windows") {
        StubTarget::WindowsX64
    } else if cfg!(target_os = "macos") {
        StubTarget::MacosUniversal
    } else {
        StubTarget::LinuxX64
    }
}

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "microdrop-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn unbundled_stub_reports_no_embedded_payload() {
    let stub_bin = env!("CARGO_BIN_EXE_microdrop-stub");
    let output = Command::new(stub_bin).output().unwrap();
    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("no embedded MDROP_V1 firmware payload found"),
        "unexpected stdout: {stdout}"
    );
}

#[test]
fn exported_standalone_binary_reads_own_payload_and_flashes_dry_run() {
    let stub_bin = PathBuf::from(env!("CARGO_BIN_EXE_microdrop-stub"));
    let target = current_stub_target();
    let temp_dir = unique_temp_dir("roundtrip");

    let hex_path = temp_dir.join("blink.hex");
    // Valid Intel HEX payload: 8 bytes at address 0x0000 + EOF.
    let hex_content = ":080000000C9434000C944E0036\n:00000001FF\n";
    fs::write(&hex_path, hex_content).unwrap();

    let mut config = StubConfig::new("Arduino Blink", "blink.hex", FirmwareFormat::IntelHex);
    config.target_family = TargetFamily::Avr;
    config.target_chip = Some("ATmega328P".to_string());
    config.baud_rate = Some(115_200);

    let out_bin = temp_dir.join(target.default_output_filename("blink"));
    let report =
        export_standalone_flasher(&stub_bin, &hex_path, Some(config), &out_bin, target).unwrap();
    assert!(report.total_bytes > fs::metadata(&stub_bin).unwrap().len() as usize);
    assert_eq!(report.firmware_bytes, hex_content.len());

    // 1. Inspect the exported binary by running it directly.
    let inspect = Command::new(&out_bin).arg("--inspect").output().unwrap();
    assert!(
        inspect.status.success(),
        "inspect failed: {}",
        String::from_utf8_lossy(&inspect.stderr)
    );
    let inspect_stdout = String::from_utf8_lossy(&inspect.stdout);
    assert!(inspect_stdout.contains("App:      Arduino Blink"));
    assert!(inspect_stdout.contains("Firmware: blink.hex (Intel HEX)"));
    assert!(inspect_stdout.contains("Target:   AVR (ATmega328P)"));
    assert!(inspect_stdout.contains("Size:     8 bytes across 1 segment(s)"));

    // 2. Run dry-run flash against MockFlasher from the self-extracted firmware.
    let dry_run = Command::new(&out_bin).arg("--dry-run").output().unwrap();
    assert!(
        dry_run.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );
    let dry_stdout = String::from_utf8_lossy(&dry_run.stdout);
    assert!(
        dry_stdout
            .contains("Dry-run flash succeeded: 8 bytes written to ATmega328P (verified: true)"),
        "unexpected dry-run output: {dry_stdout}"
    );

    let _ = fs::remove_dir_all(&temp_dir);
}
