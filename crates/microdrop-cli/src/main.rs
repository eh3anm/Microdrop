//! `mdrop` — MicroDrop command-line interface and interactive Terminal UI (`mdrop tui`).

mod tui;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};
use microdrop_core::{
    detect_format, discover_devices, export_standalone_flasher, find_stub_binary,
    infer_target_family, list_debug_probes, list_serial_devices, load_firmware_file,
    DiscoveredDevice, FlashOptions, FlashProgress, FlashStage, Flasher, MicrodropError,
    MockFlasher, ParseOptions, ProbeRsConfig, ProbeRsFlasher, SerialConfig, SerialTransport,
    Stk500Flasher, StubConfig, StubTarget, TargetFamily, TransportKind,
};

/// MicroDrop: Cross-platform, all-in-one microcontroller flashing tool.
#[derive(Debug, Parser)]
#[command(name = "mdrop", version, about, long_about = None)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

/// Top-level `mdrop` subcommands.
#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Launch the interactive Terminal User Interface (TUI) dashboard.
    Tui {
        /// Optional firmware file (`.hex`, `.bin`, `.elf`) to pre-load on startup.
        file: Option<PathBuf>,
    },

    /// Detect connected USB-to-TTL serial cables and SWD/JTAG debug probes.
    List,

    /// Flash a firmware image (`.hex`, `.bin`, `.elf`) to a connected microcontroller.
    Flash {
        /// Path to the firmware image file.
        file: PathBuf,

        /// Serial port path (e.g., `/dev/ttyUSB0`, `COM3`) or debug probe selector (`vid:pid`).
        #[arg(short, long)]
        port: Option<String>,

        /// Target microcontroller chip name (e.g., `ATmega328P`, `STM32F103C8`).
        #[arg(short, long)]
        target: Option<String>,

        /// Flashing protocol backend (`auto`, `stk500`, `swd`).
        #[arg(long, value_enum, default_value_t = ProtocolChoice::Auto)]
        protocol: ProtocolChoice,

        /// Serial baud rate for STK500 / UART flashing.
        #[arg(short, long, default_value_t = 115_200)]
        baud: u32,

        /// Base flash address for raw `.bin` files (accepts decimal or `0x` hex).
        #[arg(long, value_parser = parse_address, default_value_t = 0)]
        base_address: u64,

        /// Assert hardware reset while attaching over SWD (`probe-rs`).
        #[arg(long)]
        connect_under_reset: bool,

        /// Skip flash erase before writing.
        #[arg(long)]
        no_erase: bool,

        /// Skip read-back verification after writing.
        #[arg(long)]
        no_verify: bool,

        /// Do not reset the microcontroller after flashing.
        #[arg(long)]
        no_reset: bool,

        /// Run against the in-memory MockFlasher instead of physical hardware.
        #[arg(long)]
        mock: bool,
    },

    /// Export a standalone 1-click flasher executable with the firmware embedded.
    Export {
        /// Path to the firmware image file to embed.
        file: PathBuf,

        /// Target operating system for the generated standalone flasher.
        #[arg(short, long, value_enum)]
        target: ExportTarget,

        /// Destination path for the generated executable.
        #[arg(short, long)]
        output: Option<PathBuf>,

        /// Path to a template `microdrop-stub` executable (auto-located if omitted).
        #[arg(long)]
        stub: Option<PathBuf>,

        /// Human-readable application name embedded in the standalone flasher.
        #[arg(long)]
        name: Option<String>,

        /// Target MCU family (`avr`, `stm32`, `esp32`, `rp2040`, `generic`).
        #[arg(long, value_enum, default_value_t = CliTargetFamily::Generic)]
        family: CliTargetFamily,

        /// Optional specific MCU chip identifier (e.g., `ATmega328P`, `STM32F103C8`).
        #[arg(long)]
        chip: Option<String>,

        /// Optional serial baud rate embedded in the standalone flasher config.
        #[arg(long)]
        baud: Option<u32>,

        /// Base flash address for raw `.bin` files (accepts decimal or `0x` hex).
        #[arg(long, value_parser = parse_address, default_value_t = 0)]
        base_address: u64,
    },
}

/// Flashing protocol selector for `mdrop flash`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ProtocolChoice {
    /// Automatically choose between SWD (`probe-rs`) and STK500 based on target/port.
    Auto,
    /// AVR / Arduino STK500v1 over USB-to-TTL serial.
    Stk500,
    /// ARM Cortex-M / STM32 SWD via `probe-rs`.
    Swd,
}

/// Supported standalone exporter target operating systems.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExportTarget {
    /// Windows x86_64 executable (`.exe`).
    Win,
    /// Linux x86_64 executable.
    Linux,
    /// macOS Universal (ARM64 + x86_64) executable.
    Macos,
}

impl From<ExportTarget> for StubTarget {
    fn from(value: ExportTarget) -> Self {
        match value {
            ExportTarget::Win => Self::WindowsX64,
            ExportTarget::Linux => Self::LinuxX64,
            ExportTarget::Macos => Self::MacosUniversal,
        }
    }
}

/// CLI target MCU family selector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum CliTargetFamily {
    Avr,
    Stm32,
    Esp32,
    Rp2040,
    Generic,
}

impl From<CliTargetFamily> for TargetFamily {
    fn from(value: CliTargetFamily) -> Self {
        match value {
            CliTargetFamily::Avr => Self::Avr,
            CliTargetFamily::Stm32 => Self::Stm32,
            CliTargetFamily::Esp32 => Self::Esp32,
            CliTargetFamily::Rp2040 => Self::Rp2040,
            CliTargetFamily::Generic => Self::Generic,
        }
    }
}

fn parse_address(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|e| format!("invalid hex address '{raw}': {e}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|e| format!("invalid address '{raw}': {e}"))
    }
}

fn print_devices(devices: &[DiscoveredDevice]) {
    if devices.is_empty() {
        println!("No connected debug probes or serial cables detected.");
        return;
    }

    println!(
        "{:<24} {:<8} {:<11} {:<10} NAME / HINT",
        "ID / PORT", "TYPE", "VID:PID", "FAMILY"
    );
    println!("{}", "-".repeat(78));
    for dev in devices {
        let vid_pid = match (dev.transport.vid, dev.transport.pid) {
            (Some(v), Some(p)) => format!("{v:04x}:{p:04x}"),
            _ => "-".to_string(),
        };
        let family = dev
            .suggested_family
            .map_or_else(|| "-".to_string(), |f| f.to_string());
        let label = match &dev.hint {
            Some(hint) if hint != &dev.transport.name => {
                format!("{} ({hint})", dev.transport.name)
            }
            _ => dev.transport.name.clone(),
        };
        println!(
            "{:<24} {:<8} {:<11} {:<10} {}",
            dev.transport.id, dev.transport.kind, vid_pid, family, label
        );
    }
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

fn build_flasher(
    protocol: ProtocolChoice,
    port: Option<&str>,
    target: Option<&str>,
    baud: u32,
    connect_under_reset: bool,
) -> microdrop_core::Result<Box<dyn Flasher>> {
    let resolved_protocol = match protocol {
        ProtocolChoice::Stk500 => ProtocolChoice::Stk500,
        ProtocolChoice::Swd => ProtocolChoice::Swd,
        ProtocolChoice::Auto => {
            if let Some(chip) = target {
                match infer_target_family(chip) {
                    TargetFamily::Avr => ProtocolChoice::Stk500,
                    TargetFamily::Stm32 | TargetFamily::Rp2040 => ProtocolChoice::Swd,
                    _ => infer_protocol_from_port_or_discovery(port)?,
                }
            } else {
                infer_protocol_from_port_or_discovery(port)?
            }
        }
    };

    match resolved_protocol {
        ProtocolChoice::Stk500 => {
            let port_name = match port {
                Some(p) => p.to_string(),
                None => {
                    let serial = list_serial_devices()?;
                    let chosen = serial
                        .iter()
                        .find(|d| d.suggested_family == Some(TargetFamily::Avr))
                        .or_else(|| serial.first())
                        .ok_or_else(|| {
                            MicrodropError::DeviceNotFound(
                                "no serial port detected; connect a USB-to-TTL adapter or specify --port"
                                    .to_string(),
                            )
                        })?;
                    println!(
                        "Auto-selected serial port: {} ({})",
                        chosen.transport.id, chosen.transport.name
                    );
                    chosen.transport.id.clone()
                }
            };
            let serial_cfg = SerialConfig {
                baud_rate: baud,
                ..SerialConfig::default()
            };
            Ok(Box::new(Stk500Flasher::new(SerialTransport::new(
                port_name, serial_cfg,
            ))))
        }
        ProtocolChoice::Swd => {
            let selector = port.map(ToOwned::to_owned).or_else(|| {
                let probes = list_debug_probes();
                probes.first().map(|p| {
                    println!(
                        "Auto-selected SWD probe: {} ({})",
                        p.transport.id, p.transport.name
                    );
                    p.transport.id.clone()
                })
            });

            Ok(Box::new(ProbeRsFlasher::new(ProbeRsConfig {
                probe_selector: selector,
                chip: target.map(ToOwned::to_owned),
                connect_under_reset,
                ..ProbeRsConfig::default()
            })))
        }
        ProtocolChoice::Auto => unreachable!("Auto resolved above"),
    }
}

fn infer_protocol_from_port_or_discovery(
    port: Option<&str>,
) -> microdrop_core::Result<ProtocolChoice> {
    if let Some(p) = port {
        if microdrop_core::parse_probe_selector(p).is_ok() {
            return Ok(ProtocolChoice::Swd);
        }
        return Ok(ProtocolChoice::Stk500);
    }

    let devices = discover_devices()?;
    let first = devices.first().ok_or_else(|| {
        MicrodropError::DeviceNotFound(
            "no connected SWD probe or serial port found; pass --port or --mock".to_string(),
        )
    })?;
    match first.transport.kind {
        TransportKind::Swd | TransportKind::Jtag => Ok(ProtocolChoice::Swd),
        _ => Ok(ProtocolChoice::Stk500),
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();

    match cli.command {
        Commands::Tui { file } => match tui::run_tui(file) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("TUI error: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::List => match discover_devices() {
            Ok(devices) => {
                print_devices(&devices);
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Error discovering devices: {err}");
                ExitCode::FAILURE
            }
        },
        Commands::Flash {
            file,
            port,
            target,
            protocol,
            baud,
            base_address,
            connect_under_reset,
            no_erase,
            no_verify,
            no_reset,
            mock,
        } => {
            let parse_opts = ParseOptions {
                base_address,
                ..ParseOptions::default()
            };
            let image = match load_firmware_file(&file, &parse_opts) {
                Ok(img) => img,
                Err(err) => {
                    eprintln!("Error loading firmware '{}': {err}", file.display());
                    return ExitCode::FAILURE;
                }
            };

            println!(
                "Loaded '{}' ({}, {} bytes across {} segment(s), CRC-32: 0x{:08X})",
                file.display(),
                image.format(),
                image.total_bytes(),
                image.segments().len(),
                image.crc32()
            );

            let options = FlashOptions {
                verify: !no_verify,
                erase_before_write: !no_erase,
                reset_after_flash: !no_reset,
                page_size: None,
                base_address: Some(base_address),
            };

            let mut flasher: Box<dyn Flasher> = if mock {
                Box::new(MockFlasher::atmega328p())
            } else {
                match build_flasher(
                    protocol,
                    port.as_deref(),
                    target.as_deref(),
                    baud,
                    connect_under_reset,
                ) {
                    Ok(f) => f,
                    Err(err) => {
                        eprintln!("Error: {err}");
                        return ExitCode::FAILURE;
                    }
                }
            };

            let mut cb = render_progress;
            match flasher.flash(&image, &options, Some(&mut cb)) {
                Ok(report) => {
                    println!(
                        "Flashed {} bytes to {} via {} in {:.2}s (verified: {})",
                        report.bytes_written,
                        report.target.name,
                        flasher.protocol_name(),
                        report.duration.as_secs_f64(),
                        report.verified
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Flash failed: {err}");
                    ExitCode::FAILURE
                }
            }
        }
        Commands::Export {
            file,
            target,
            output,
            stub,
            name,
            family,
            chip,
            baud,
            base_address,
        } => {
            let stub_target: StubTarget = target.into();
            let stub_path = match find_stub_binary(stub_target, stub.as_deref()) {
                Ok(path) => path,
                Err(err) => {
                    eprintln!("Error: {err}");
                    return ExitCode::FAILURE;
                }
            };

            let fw_bytes = match std::fs::read(&file) {
                Ok(bytes) => bytes,
                Err(err) => {
                    eprintln!("Error reading firmware '{}': {err}", file.display());
                    return ExitCode::FAILURE;
                }
            };

            let Some(format) = detect_format(Some(&file), &fw_bytes) else {
                eprintln!(
                    "Error: could not determine firmware format for '{}'",
                    file.display()
                );
                return ExitCode::FAILURE;
            };

            let filename = file
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("firmware")
                .to_string();
            let stem = file
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("firmware");
            let app_name = name.unwrap_or_else(|| stem.to_string());

            let mut config = StubConfig::new(app_name, filename, format);
            config.target_family = family.into();
            config.target_chip = chip;
            config.baud_rate = baud;
            config.base_address = base_address;

            let output_path =
                output.unwrap_or_else(|| PathBuf::from(stub_target.default_output_filename(stem)));

            match export_standalone_flasher(
                &stub_path,
                &file,
                Some(config),
                &output_path,
                stub_target,
            ) {
                Ok(report) => {
                    println!(
                        "Exported standalone flasher '{}' ({}, {} bytes total, {} firmware bytes, CRC-32: 0x{:08X})",
                        report.output_path.display(),
                        report.target,
                        report.total_bytes,
                        report.firmware_bytes,
                        report.payload_crc32
                    );
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    eprintln!("Error exporting standalone flasher: {err}");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_flash_command() {
        let cli = Cli::try_parse_from([
            "mdrop",
            "flash",
            "blink.hex",
            "--port",
            "/dev/ttyUSB0",
            "--protocol",
            "stk500",
            "--baud",
            "57600",
            "--base-address",
            "0x08000000",
            "--no-verify",
            "--mock",
        ])
        .unwrap();

        match cli.command {
            Commands::Flash {
                file,
                port,
                target,
                protocol,
                baud,
                base_address,
                no_verify,
                mock,
                ..
            } => {
                assert_eq!(file, PathBuf::from("blink.hex"));
                assert_eq!(port.as_deref(), Some("/dev/ttyUSB0"));
                assert_eq!(target, None);
                assert_eq!(protocol, ProtocolChoice::Stk500);
                assert_eq!(baud, 57_600);
                assert_eq!(base_address, 0x0800_0000);
                assert!(no_verify);
                assert!(mock);
            }
            _ => panic!("expected Flash subcommand"),
        }
    }

    #[test]
    fn parses_export_command() {
        let cli = Cli::try_parse_from([
            "mdrop",
            "export",
            "app.bin",
            "--target",
            "win",
            "--family",
            "stm32",
            "--chip",
            "STM32F103C8",
            "--base-address",
            "0x08000000",
        ])
        .unwrap();
        match cli.command {
            Commands::Export {
                file,
                target,
                output,
                family,
                chip,
                base_address,
                ..
            } => {
                assert_eq!(file, PathBuf::from("app.bin"));
                assert_eq!(target, ExportTarget::Win);
                assert_eq!(output, None);
                assert_eq!(family, CliTargetFamily::Stm32);
                assert_eq!(chip.as_deref(), Some("STM32F103C8"));
                assert_eq!(base_address, 0x0800_0000);
            }
            _ => panic!("expected Export subcommand"),
        }
    }

    #[test]
    fn parses_list_command() {
        let cli = Cli::try_parse_from(["mdrop", "list"]).unwrap();
        assert!(matches!(cli.command, Commands::List));
    }

    #[test]
    fn parses_tui_command() {
        let cli = Cli::try_parse_from(["mdrop", "tui", "blink.hex"]).unwrap();
        match cli.command {
            Commands::Tui { file } => assert_eq!(file, Some(PathBuf::from("blink.hex"))),
            _ => panic!("expected Tui subcommand"),
        }
    }
}
