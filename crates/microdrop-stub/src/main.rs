//! `microdrop-stub` — Standalone 1-click microcontroller flasher executable.
//!
//! At runtime, this binary inspects its own executable tail for an appended `MDROP_V1` payload
//! (JSON [`microdrop_core::StubConfig`] + raw firmware bytes + CRC-32 footer). End-users can
//! launch the exported executable directly to auto-detect their cable/probe and flash their MCU
//! with 1 click without installing MicroDrop.

use std::process::ExitCode;

use microdrop_core::{
    discover_devices, list_debug_probes, list_serial_devices, read_payload_from_current_exe,
    EmbeddedPayload, FlashProgress, FlashStage, Flasher, MicrodropError, MockFlasher,
    ProbeRsConfig, ProbeRsFlasher, SerialConfig, SerialTransport, Stk500Flasher, TargetDevice,
    TargetFamily, TransportKind,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunMode {
    Flash,
    Inspect,
    DryRun,
}

fn parse_args() -> RunMode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--inspect") {
        RunMode::Inspect
    } else if args.iter().any(|a| a == "--dry-run") {
        RunMode::DryRun
    } else {
        RunMode::Flash
    }
}

fn print_payload_summary(
    payload: &EmbeddedPayload,
    total_bytes: usize,
    segment_count: usize,
    range: Option<(u64, u64)>,
) {
    println!(
        "MicroDrop Standalone Flasher v{}",
        env!("CARGO_PKG_VERSION")
    );
    println!("  App:      {}", payload.config.app_name);
    println!(
        "  Firmware: {} ({})",
        payload.config.firmware_filename, payload.config.firmware_format
    );
    println!(
        "  Target:   {}{}",
        payload.config.target_family,
        payload
            .config
            .target_chip
            .as_deref()
            .map_or_else(String::new, |chip| format!(" ({chip})"))
    );
    println!("  Size:     {total_bytes} bytes across {segment_count} segment(s)");
    if let Some((start, end)) = range {
        println!("  Range:    0x{start:08X}..0x{end:08X}");
    }
    println!("  CRC-32:   0x{:08X}", payload.payload_crc32);
}

fn render_progress(p: &FlashProgress) {
    match p.stage {
        FlashStage::Connecting
        | FlashStage::Erasing
        | FlashStage::Resetting
        | FlashStage::Complete => {
            if let Some(msg) = &p.message {
                println!("  [{}] {msg}", p.stage);
            }
        }
        FlashStage::Writing | FlashStage::Verifying => {
            let pct = (p.fraction() * 100.0).round() as u32;
            println!(
                "  [{}] {}/{} bytes ({pct}%)",
                p.stage, p.bytes_processed, p.total_bytes
            );
        }
    }
}

fn run_dry_flash(payload: &EmbeddedPayload) -> microdrop_core::Result<()> {
    let image = payload.parse_image()?;
    let (base_addr, flash_size) = match image.address_range() {
        Some((start, end)) => {
            let span = (end - start) as usize;
            (start, span.max(32 * 1024))
        }
        None => (0, 32 * 1024),
    };

    let mut target = TargetDevice::new(
        payload.config.target_family,
        payload
            .config
            .target_chip
            .clone()
            .unwrap_or_else(|| format!("Mock {}", payload.config.target_family)),
    );
    target.flash_size = Some(flash_size as u64);
    target.page_size = payload.config.flash_options.page_size.or(Some(128));

    let mut flasher = if payload.config.target_family == TargetFamily::Avr && base_addr == 0 {
        MockFlasher::atmega328p()
    } else {
        MockFlasher::new(target, base_addr, flash_size)
    };

    let mut cb = render_progress;
    let report = flasher.flash(&image, &payload.config.flash_options, Some(&mut cb))?;
    println!(
        "Dry-run flash succeeded: {} bytes written to {} (verified: {})",
        report.bytes_written, report.target.name, report.verified
    );
    Ok(())
}

fn select_hardware_flasher(payload: &EmbeddedPayload) -> microdrop_core::Result<Box<dyn Flasher>> {
    match payload.config.target_family {
        TargetFamily::Avr => {
            let serial_ports = list_serial_devices()?;
            let chosen = serial_ports
                .iter()
                .find(|d| d.suggested_family == Some(TargetFamily::Avr))
                .or_else(|| serial_ports.first())
                .ok_or_else(|| {
                    MicrodropError::DeviceNotFound(
                        "no USB-to-TTL or Arduino serial port detected".to_string(),
                    )
                })?;

            println!(
                "Detected serial programmer: {} ({})",
                chosen.transport.id, chosen.transport.name
            );
            let serial_cfg = SerialConfig {
                baud_rate: payload.config.baud_rate.unwrap_or(115_200),
                ..SerialConfig::default()
            };
            let transport = SerialTransport::new(&chosen.transport.id, serial_cfg);
            Ok(Box::new(Stk500Flasher::new(transport)))
        }
        TargetFamily::Stm32 | TargetFamily::Rp2040 => {
            let probes = list_debug_probes();
            let chosen = probes.first().ok_or_else(|| {
                MicrodropError::DeviceNotFound(
                    "no SWD/JTAG debug probe detected (connect ST-Link, CMSIS-DAP, or J-Link)"
                        .to_string(),
                )
            })?;
            println!(
                "Detected debug probe: {} ({})",
                chosen.transport.id, chosen.transport.name
            );
            Ok(Box::new(ProbeRsFlasher::new(ProbeRsConfig {
                probe_selector: Some(chosen.transport.id.clone()),
                chip: payload.config.target_chip.clone(),
                ..ProbeRsConfig::default()
            })))
        }
        TargetFamily::Esp32 | TargetFamily::Generic => {
            let devices = discover_devices()?;
            let chosen = devices.first().ok_or_else(|| {
                MicrodropError::DeviceNotFound(
                    "no connected serial cable or SWD debug probe detected".to_string(),
                )
            })?;
            println!(
                "Detected device: {} [{}] ({})",
                chosen.transport.id, chosen.transport.kind, chosen.transport.name
            );
            match chosen.transport.kind {
                TransportKind::Swd | TransportKind::Jtag => {
                    Ok(Box::new(ProbeRsFlasher::new(ProbeRsConfig {
                        probe_selector: Some(chosen.transport.id.clone()),
                        chip: payload.config.target_chip.clone(),
                        ..ProbeRsConfig::default()
                    })))
                }
                _ => {
                    let serial_cfg = SerialConfig {
                        baud_rate: payload.config.baud_rate.unwrap_or(115_200),
                        ..SerialConfig::default()
                    };
                    let transport = SerialTransport::new(&chosen.transport.id, serial_cfg);
                    Ok(Box::new(Stk500Flasher::new(transport)))
                }
            }
        }
    }
}

fn run_hardware_flash(payload: &EmbeddedPayload) -> microdrop_core::Result<()> {
    let image = payload.parse_image()?;
    let mut flasher = select_hardware_flasher(payload)?;
    let mut cb = render_progress;
    let report = flasher.flash(&image, &payload.config.flash_options, Some(&mut cb))?;
    println!(
        "Flash complete: {} bytes written to {} via {} in {:.2}s (verified: {})",
        report.bytes_written,
        report.target.name,
        flasher.protocol_name(),
        report.duration.as_secs_f64(),
        report.verified
    );
    Ok(())
}

fn main() -> ExitCode {
    let mode = parse_args();

    let payload = match read_payload_from_current_exe() {
        Ok(Some(payload)) => payload,
        Ok(None) => {
            println!(
                "MicroDrop Stub v{} — no embedded MDROP_V1 firmware payload found.",
                env!("CARGO_PKG_VERSION")
            );
            println!(
                "Use `mdrop export <firmware> --target <win|linux|macos>` to bundle a 1-click standalone flasher."
            );
            return ExitCode::SUCCESS;
        }
        Err(err) => {
            eprintln!("Error: embedded firmware payload is invalid or corrupted: {err}");
            return ExitCode::FAILURE;
        }
    };

    let image = match payload.parse_image() {
        Ok(img) => img,
        Err(err) => {
            eprintln!("Error: failed to parse embedded firmware image: {err}");
            return ExitCode::FAILURE;
        }
    };

    print_payload_summary(
        &payload,
        image.total_bytes(),
        image.segments().len(),
        image.address_range(),
    );

    match mode {
        RunMode::Inspect => ExitCode::SUCCESS,
        RunMode::DryRun => match run_dry_flash(&payload) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("Dry-run flash failed: {err}");
                ExitCode::FAILURE
            }
        },
        RunMode::Flash => match run_hardware_flash(&payload) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("Flash failed: {err}");
                ExitCode::FAILURE
            }
        },
    }
}
