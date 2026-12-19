//! Automatic discovery of connected USB-to-TTL cables and SWD/JTAG debug probes.

use probe_rs::probe::list::Lister;
use serde::{Deserialize, Serialize};
use serialport::{SerialPortInfo, SerialPortType};

use crate::error::{MicrodropError, Result};
use crate::flasher::TargetFamily;
use crate::transport::{TransportInfo, TransportKind};

/// A programmer, serial adapter, or debug probe detected on the host machine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredDevice {
    /// Transport endpoint metadata (port name or probe selector, VID/PID, serial number).
    pub transport: TransportInfo,
    /// Human-friendly adapter/programmer classification (e.g., `"Arduino Uno"`, `"ST-Link"`).
    pub hint: Option<String>,
    /// Suggested target microcontroller family inferred from USB metadata, if recognizable.
    pub suggested_family: Option<TargetFamily>,
}

/// Lists all detected USB-to-TTL / UART serial ports and SWD/JTAG debug probes.
pub fn discover_devices() -> Result<Vec<DiscoveredDevice>> {
    let mut devices = list_debug_probes();
    let serial_devices = list_serial_devices()?;
    devices.extend(serial_devices);
    Ok(devices)
}

/// Lists all connected SWD/JTAG debug probes (ST-Link, J-Link, CMSIS-DAP, etc.) via `probe-rs`.
pub fn list_debug_probes() -> Vec<DiscoveredDevice> {
    let lister = Lister::new();
    lister
        .list_all()
        .into_iter()
        .map(|probe| {
            let selector_id = format_probe_selector(
                probe.vendor_id,
                probe.product_id,
                probe.serial_number.as_deref(),
            );
            let mut transport =
                TransportInfo::new(selector_id, probe.identifier.clone(), TransportKind::Swd);
            transport.vid = Some(probe.vendor_id);
            transport.pid = Some(probe.product_id);
            transport.serial_number = probe.serial_number.clone();

            let (hint, suggested_family) = classify_debug_probe(probe.vendor_id, &probe.identifier);
            DiscoveredDevice {
                transport,
                hint: Some(hint),
                suggested_family,
            }
        })
        .collect()
}

/// Lists all available serial ports (USB-to-TTL adapters, Arduino boards, VCP bridges).
pub fn list_serial_devices() -> Result<Vec<DiscoveredDevice>> {
    let ports = serialport::available_ports().map_err(|err| MicrodropError::Transport {
        message: format!("failed to enumerate serial ports: {err}"),
    })?;

    Ok(ports.into_iter().map(serial_port_to_device).collect())
}

/// Formats a `probe-rs`-compatible selector string (`vid:pid` or `vid:pid:serial`).
pub fn format_probe_selector(vid: u16, pid: u16, serial: Option<&str>) -> String {
    match serial {
        Some(sn) if !sn.is_empty() => format!("{vid:04x}:{pid:04x}:{sn}"),
        _ => format!("{vid:04x}:{pid:04x}"),
    }
}

/// Identifies common USB-to-TTL bridge chips and development boards from `(vid, pid)`.
pub fn classify_usb_serial(vid: u16, pid: u16) -> (Option<String>, Option<TargetFamily>) {
    match (vid, pid) {
        // Arduino SA (Uno, Mega, Leonardo, Nano Every, etc.)
        (0x2341, 0x0043) | (0x2341, 0x0001) | (0x2A03, 0x0043) => (
            Some("Arduino Uno (USB-Serial)".to_string()),
            Some(TargetFamily::Avr),
        ),
        (0x2341, 0x0042) | (0x2341, 0x0010) => (
            Some("Arduino Mega 2560".to_string()),
            Some(TargetFamily::Avr),
        ),
        (0x2341, _) | (0x2A03, _) => (
            Some("Arduino Board (USB-Serial)".to_string()),
            Some(TargetFamily::Avr),
        ),
        // STMicroelectronics ST-Link Virtual COM Port
        (0x0483, 0x374B) | (0x0483, 0x374E) | (0x0483, 0x374F) | (0x0483, 0x3753) => (
            Some("ST-Link Virtual COM Port".to_string()),
            Some(TargetFamily::Stm32),
        ),
        // QinHeng CH340 / CH341 (widely used on Arduino Nano/Uno clones & ESP boards)
        (0x1A86, 0x7523) | (0x1A86, 0x5523) | (0x1A86, 0x55D4) => {
            (Some("CH340/CH341 USB-to-TTL".to_string()), None)
        }
        // Silicon Labs CP210x
        (0x10C4, 0xEA60) | (0x10C4, 0xEA70) => (Some("CP210x USB-to-TTL".to_string()), None),
        // FTDI FT232R / FT2232 / FT231X
        (0x0403, 0x6001) | (0x0403, 0x6010) | (0x0403, 0x6014) | (0x0403, 0x6015) => {
            (Some("FTDI USB-to-TTL".to_string()), None)
        }
        // Espressif native USB-Serial/JTAG
        (0x303A, _) => (
            Some("Espressif USB-Serial/JTAG".to_string()),
            Some(TargetFamily::Esp32),
        ),
        // Raspberry Pi Pico / RP2040 CDC
        (0x2E8A, _) => (
            Some("Raspberry Pi RP2040/RP2350".to_string()),
            Some(TargetFamily::Rp2040),
        ),
        _ => (None, None),
    }
}

fn classify_debug_probe(vid: u16, identifier: &str) -> (String, Option<TargetFamily>) {
    let lower = identifier.to_ascii_lowercase();
    if vid == 0x0483 || lower.contains("stlink") || lower.contains("st-link") {
        ("ST-Link SWD Probe".to_string(), Some(TargetFamily::Stm32))
    } else if vid == 0x1366 || lower.contains("j-link") || lower.contains("jlink") {
        ("SEGGER J-Link Probe".to_string(), Some(TargetFamily::Stm32))
    } else if vid == 0x2E8A || lower.contains("picoprobe") || lower.contains("debugprobe") {
        (
            "Raspberry Pi Debug Probe (CMSIS-DAP)".to_string(),
            Some(TargetFamily::Rp2040),
        )
    } else if lower.contains("cmsis-dap") || lower.contains("daplink") {
        ("CMSIS-DAP SWD Probe".to_string(), Some(TargetFamily::Stm32))
    } else {
        (format!("Debug Probe ({identifier})"), None)
    }
}

fn serial_port_to_device(port: SerialPortInfo) -> DiscoveredDevice {
    let port_name = port.port_name;
    match port.port_type {
        SerialPortType::UsbPort(usb) => {
            let (hint, suggested_family) = classify_usb_serial(usb.vid, usb.pid);
            let display_name = usb
                .product
                .clone()
                .or_else(|| hint.clone())
                .unwrap_or_else(|| format!("USB Serial ({port_name})"));

            let mut transport = TransportInfo::new(port_name, display_name, TransportKind::Serial);
            transport.vid = Some(usb.vid);
            transport.pid = Some(usb.pid);
            transport.serial_number = usb.serial_number;

            DiscoveredDevice {
                transport,
                hint,
                suggested_family,
            }
        }
        SerialPortType::PciPort => DiscoveredDevice {
            transport: TransportInfo::new(
                port_name.clone(),
                format!("PCI Serial ({port_name})"),
                TransportKind::Serial,
            ),
            hint: Some("PCI UART".to_string()),
            suggested_family: None,
        },
        SerialPortType::BluetoothPort => DiscoveredDevice {
            transport: TransportInfo::new(
                port_name.clone(),
                format!("Bluetooth Serial ({port_name})"),
                TransportKind::Serial,
            ),
            hint: Some("Bluetooth SPP".to_string()),
            suggested_family: None,
        },
        SerialPortType::Unknown => DiscoveredDevice {
            transport: TransportInfo::new(
                port_name.clone(),
                format!("Serial Port ({port_name})"),
                TransportKind::Serial,
            ),
            hint: None,
            suggested_family: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_probe_selector_with_and_without_serial() {
        assert_eq!(
            format_probe_selector(0x0483, 0x374B, Some("066EFF32")),
            "0483:374b:066EFF32"
        );
        assert_eq!(format_probe_selector(0x0483, 0x3748, None), "0483:3748");
        assert_eq!(format_probe_selector(0x0483, 0x3748, Some("")), "0483:3748");
    }

    #[test]
    fn classifies_common_usb_adapters_and_probes() {
        let (hint, family) = classify_usb_serial(0x2341, 0x0043);
        assert_eq!(hint.as_deref(), Some("Arduino Uno (USB-Serial)"));
        assert_eq!(family, Some(TargetFamily::Avr));

        let (hint, family) = classify_usb_serial(0x1A86, 0x7523);
        assert_eq!(hint.as_deref(), Some("CH340/CH341 USB-to-TTL"));
        assert_eq!(family, None);

        let (hint, family) = classify_debug_probe(0x0483, "STLink V2-1");
        assert_eq!(hint, "ST-Link SWD Probe");
        assert_eq!(family, Some(TargetFamily::Stm32));
    }
}
