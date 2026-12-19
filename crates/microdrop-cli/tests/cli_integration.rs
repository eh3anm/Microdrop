//! End-to-end integration tests for the `mdrop` CLI binary.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use microdrop_core::read_payload_from_path;

fn unique_temp_dir(label: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "microdrop-cli-test-{label}-{}-{nanos}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn mdrop_list_exits_cleanly() {
    let mdrop = env!("CARGO_BIN_EXE_mdrop");
    let out = Command::new(mdrop).arg("list").output().unwrap();
    assert!(
        out.status.success(),
        "mdrop list failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn mdrop_flash_mock_flashes_intel_hex() {
    let mdrop = env!("CARGO_BIN_EXE_mdrop");
    let temp_dir = unique_temp_dir("flash-mock");
    let hex_path = temp_dir.join("blink.hex");
    fs::write(&hex_path, ":04000000DEADBEEFC4\n:00000001FF\n").unwrap();

    let out = Command::new(mdrop)
        .args(["flash", hex_path.to_str().unwrap(), "--mock"])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "mdrop flash --mock failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Intel HEX, 4 bytes across 1 segment(s)"));
    assert!(stdout.contains("Flashed 4 bytes to ATmega328P via Mock"));

    let _ = fs::remove_dir_all(&temp_dir);
}

#[test]
fn mdrop_export_creates_valid_mdrop_v1_bundle() {
    let mdrop = env!("CARGO_BIN_EXE_mdrop");
    let temp_dir = unique_temp_dir("export");

    let stub_path = temp_dir.join("fake-stub.bin");
    fs::write(&stub_path, b"FAKE_STUB_EXECUTABLE_IMAGE_0123456789").unwrap();

    let hex_path = temp_dir.join("sensor.hex");
    fs::write(&hex_path, ":04000000DEADBEEFC4\n:00000001FF\n").unwrap();

    let out_path = temp_dir.join("sensor-flasher");
    let out = Command::new(mdrop)
        .args([
            "export",
            hex_path.to_str().unwrap(),
            "--target",
            "linux",
            "--stub",
            stub_path.to_str().unwrap(),
            "--output",
            out_path.to_str().unwrap(),
            "--name",
            "Sensor Node v1",
            "--family",
            "avr",
            "--chip",
            "ATmega328P",
            "--baud",
            "115200",
        ])
        .output()
        .unwrap();

    assert!(
        out.status.success(),
        "mdrop export failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out_path.is_file());

    let embedded = read_payload_from_path(&out_path)
        .unwrap()
        .expect("exported file should contain an MDROP_V1 payload");
    assert_eq!(embedded.config.app_name, "Sensor Node v1");
    assert_eq!(embedded.config.target_chip.as_deref(), Some("ATmega328P"));
    assert_eq!(embedded.config.baud_rate, Some(115_200));

    let img = embedded.parse_image().unwrap();
    assert_eq!(img.total_bytes(), 4);

    let _ = fs::remove_dir_all(&temp_dir);
}
