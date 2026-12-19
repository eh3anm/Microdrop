//! STM32 / ARM Cortex-M SWD flashing backend powered by `probe-rs`.

use std::time::Instant;

use probe_rs::config::{MemoryRegion, TargetSelector};
use probe_rs::flashing::{
    erase_all, DownloadOptions, FlashProgress as ProbeFlashProgress, ProgressEvent,
    ProgressOperation,
};
use probe_rs::probe::list::Lister;
use probe_rs::probe::{DebugProbeSelector, WireProtocol};
use probe_rs::{MemoryInterface, Permissions, Session};

use crate::error::{MicrodropError, Result};
use crate::firmware::FirmwareImage;
use crate::flasher::{
    FlashOptions, FlashProgress, FlashReport, FlashStage, Flasher, ProgressCallback, TargetDevice,
    TargetFamily,
};

/// Connection settings for [`ProbeRsFlasher`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeRsConfig {
    /// Optional probe selector (`vid:pid` or `vid:pid:serial`). If `None`, the first detected
    /// debug probe is opened.
    pub probe_selector: Option<String>,
    /// Optional target chip name (e.g., `"STM32F103C8"`, `"STM32F401RE"`). If `None`, `probe-rs`
    /// attempts automatic target identification.
    pub chip: Option<String>,
    /// Assert hardware reset while attaching over SWD (useful when firmware disables SWD/sleeps).
    pub connect_under_reset: bool,
    /// Optional SWD clock frequency in kHz.
    pub speed_khz: Option<u32>,
}

/// Infers a [`TargetFamily`] from a `probe-rs` chip name string.
pub fn infer_target_family(chip_name: &str) -> TargetFamily {
    let upper = chip_name.to_ascii_uppercase();
    if upper.starts_with("STM32") {
        TargetFamily::Stm32
    } else if upper.starts_with("RP2040") || upper.starts_with("RP2350") {
        TargetFamily::Rp2040
    } else if upper.starts_with("ESP32") {
        TargetFamily::Esp32
    } else if upper.starts_with("ATMEGA") || upper.starts_with("ATTINY") || upper.starts_with("AVR")
    {
        TargetFamily::Avr
    } else {
        TargetFamily::Generic
    }
}

/// Parses a `probe-rs` selector string (`vid:pid` or `vid:pid:serial`) into a
/// [`DebugProbeSelector`].
pub fn parse_probe_selector(selector: &str) -> Result<DebugProbeSelector> {
    selector.parse::<DebugProbeSelector>().map_err(|err| {
        MicrodropError::InvalidConfig(format!("invalid debug probe selector '{selector}': {err}"))
    })
}

/// SWD microcontroller flasher (STM32 and ARM Cortex-M targets) backed by `probe-rs`.
pub struct ProbeRsFlasher {
    config: ProbeRsConfig,
    session: Option<Session>,
}

impl ProbeRsFlasher {
    /// Creates a new [`ProbeRsFlasher`] with the supplied configuration.
    ///
    /// The physical probe connection is established lazily on the first [`Flasher`] operation.
    pub fn new(config: ProbeRsConfig) -> Self {
        Self {
            config,
            session: None,
        }
    }

    /// Creates a [`ProbeRsFlasher`] targeting a specific STM32/ARM chip using the first detected
    /// debug probe.
    pub fn for_chip(chip: impl Into<String>) -> Self {
        Self::new(ProbeRsConfig {
            chip: Some(chip.into()),
            ..ProbeRsConfig::default()
        })
    }

    /// Returns the active [`ProbeRsConfig`].
    pub fn config(&self) -> &ProbeRsConfig {
        &self.config
    }

    fn ensure_session(&mut self) -> Result<&mut Session> {
        if self.session.is_none() {
            let lister = Lister::new();
            let mut probe = if let Some(selector_str) = self.config.probe_selector.as_deref() {
                let selector = parse_probe_selector(selector_str)?;
                lister.open(selector).map_err(|err| {
                    MicrodropError::DeviceNotFound(format!(
                        "failed to open debug probe '{selector_str}': {err}"
                    ))
                })?
            } else {
                let probes = lister.list_all();
                let first = probes.first().ok_or_else(|| {
                    MicrodropError::DeviceNotFound(
                        "no SWD/JTAG debug probe detected (connect an ST-Link, CMSIS-DAP, or J-Link)".to_string(),
                    )
                })?;
                first.open().map_err(|err| MicrodropError::Transport {
                    message: format!("failed to open debug probe '{}': {err}", first.identifier),
                })?
            };

            let _ = probe.select_protocol(WireProtocol::Swd);
            if let Some(khz) = self.config.speed_khz {
                let _ = probe.set_speed(khz);
            }

            let target_selector = match self.config.chip.as_deref() {
                Some(name) if !name.is_empty() => TargetSelector::from(name),
                _ => TargetSelector::Auto,
            };
            let permissions = Permissions::new().allow_erase_all();

            let session = if self.config.connect_under_reset {
                probe.attach_under_reset(target_selector, permissions)
            } else {
                probe.attach(target_selector, permissions)
            }
            .map_err(|err| MicrodropError::Protocol {
                protocol: "SWD",
                message: format!("failed to attach to target MCU: {err}"),
            })?;

            self.session = Some(session);
        }

        Ok(self.session.as_mut().expect("session initialized above"))
    }

    fn describe_target(session: &Session) -> TargetDevice {
        let target = session.target();
        let family = infer_target_family(&target.name);
        let flash_size: u64 = target
            .memory_map
            .iter()
            .filter_map(MemoryRegion::as_nvm_region)
            .filter(|region| !region.is_alias)
            .map(|region| region.range.end.saturating_sub(region.range.start))
            .sum();

        let mut dev = TargetDevice::new(family, target.name.clone());
        if flash_size > 0 {
            dev.flash_size = Some(flash_size);
        }
        dev
    }
}

impl Flasher for ProbeRsFlasher {
    fn protocol_name(&self) -> &'static str {
        "SWD (probe-rs)"
    }

    fn probe(&mut self) -> Result<TargetDevice> {
        let session = self.ensure_session()?;
        Ok(Self::describe_target(session))
    }

    fn erase(&mut self) -> Result<()> {
        let session = self.ensure_session()?;
        let mut progress = ProbeFlashProgress::empty();
        erase_all(session, &mut progress, false).map_err(|err| MicrodropError::Protocol {
            protocol: "SWD",
            message: format!("chip erase failed: {err}"),
        })
    }

    fn flash(
        &mut self,
        image: &FirmwareImage,
        options: &FlashOptions,
        mut progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<FlashReport> {
        let started = Instant::now();
        let total_bytes = image.total_bytes();

        if let Some(cb) = progress.as_deref_mut() {
            cb(&FlashProgress::new(
                FlashStage::Connecting,
                0,
                total_bytes,
                Some("Connecting via SWD (probe-rs)".to_string()),
            ));
        }

        let session = self.ensure_session()?;
        let target_device = Self::describe_target(session);

        let mut loader = session.target().flash_loader();
        for segment in image.segments() {
            let effective_addr = options.base_address.map_or(segment.address, |base| {
                if image.segments().len() == 1 && segment.address == 0 {
                    base
                } else {
                    segment.address
                }
            });
            loader
                .add_data(effective_addr, &segment.data)
                .map_err(|err| MicrodropError::Protocol {
                    protocol: "SWD",
                    message: format!(
                        "failed to stage segment at 0x{effective_addr:08X} ({} bytes): {err}",
                        segment.len()
                    ),
                })?;
        }

        let mut erase_done = 0usize;
        let mut program_done = 0usize;
        let mut verify_done = 0usize;
        let mut erase_total = total_bytes;
        let mut program_total = total_bytes;
        let mut verify_total = total_bytes;

        {
            let mut download_options = DownloadOptions::new();
            download_options.verify = options.verify;
            download_options.skip_erase = !options.erase_before_write;
            download_options.progress = ProbeFlashProgress::new(|event| {
                let Some(cb) = progress.as_deref_mut() else {
                    return;
                };
                match event {
                    ProgressEvent::AddProgressBar { operation, total } => {
                        if let Some(t) = total {
                            match operation {
                                ProgressOperation::Erase => erase_total = t as usize,
                                ProgressOperation::Program => program_total = t as usize,
                                ProgressOperation::Verify => verify_total = t as usize,
                                ProgressOperation::Fill => {}
                            }
                        }
                    }
                    ProgressEvent::Started(op) => match op {
                        ProgressOperation::Erase => {
                            erase_done = 0;
                            cb(&FlashProgress::new(
                                FlashStage::Erasing,
                                0,
                                erase_total,
                                Some("Erasing flash sectors".to_string()),
                            ));
                        }
                        ProgressOperation::Program => {
                            program_done = 0;
                            cb(&FlashProgress::new(
                                FlashStage::Writing,
                                0,
                                program_total,
                                Some("Programming flash".to_string()),
                            ));
                        }
                        ProgressOperation::Verify => {
                            verify_done = 0;
                            cb(&FlashProgress::new(
                                FlashStage::Verifying,
                                0,
                                verify_total,
                                Some("Verifying flash".to_string()),
                            ));
                        }
                        ProgressOperation::Fill => {}
                    },
                    ProgressEvent::Progress {
                        operation, size, ..
                    } => match operation {
                        ProgressOperation::Erase => {
                            erase_done = erase_done.saturating_add(size as usize);
                            cb(&FlashProgress::new(
                                FlashStage::Erasing,
                                erase_done.min(erase_total),
                                erase_total,
                                None,
                            ));
                        }
                        ProgressOperation::Program => {
                            program_done = program_done.saturating_add(size as usize);
                            cb(&FlashProgress::new(
                                FlashStage::Writing,
                                program_done.min(program_total),
                                program_total,
                                None,
                            ));
                        }
                        ProgressOperation::Verify => {
                            verify_done = verify_done.saturating_add(size as usize);
                            cb(&FlashProgress::new(
                                FlashStage::Verifying,
                                verify_done.min(verify_total),
                                verify_total,
                                None,
                            ));
                        }
                        ProgressOperation::Fill => {}
                    },
                    ProgressEvent::Finished(op) => match op {
                        ProgressOperation::Erase => {
                            cb(&FlashProgress::new(
                                FlashStage::Erasing,
                                erase_total,
                                erase_total,
                                None,
                            ));
                        }
                        ProgressOperation::Program => {
                            cb(&FlashProgress::new(
                                FlashStage::Writing,
                                program_total,
                                program_total,
                                None,
                            ));
                        }
                        ProgressOperation::Verify => {
                            cb(&FlashProgress::new(
                                FlashStage::Verifying,
                                verify_total,
                                verify_total,
                                None,
                            ));
                        }
                        ProgressOperation::Fill => {}
                    },
                    ProgressEvent::DiagnosticMessage { .. }
                    | ProgressEvent::FlashLayoutReady { .. }
                    | ProgressEvent::Failed(_) => {}
                }
            });

            loader
                .commit(session, download_options)
                .map_err(|err| MicrodropError::Protocol {
                    protocol: "SWD",
                    message: format!("flash download failed: {err}"),
                })?;
        }

        if options.reset_after_flash {
            if let Some(cb) = progress.as_deref_mut() {
                cb(&FlashProgress::new(
                    FlashStage::Resetting,
                    total_bytes,
                    total_bytes,
                    Some("Resetting target core".to_string()),
                ));
            }
            self.reset()?;
        }

        if let Some(cb) = progress {
            cb(&FlashProgress::new(
                FlashStage::Complete,
                total_bytes,
                total_bytes,
                Some(format!("Flashed {}", target_device.name)),
            ));
        }

        Ok(FlashReport {
            target: target_device,
            bytes_written: total_bytes,
            verified: options.verify,
            duration: started.elapsed(),
        })
    }

    fn verify(
        &mut self,
        image: &FirmwareImage,
        mut progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<()> {
        let session = self.ensure_session()?;
        let mut core = session.core(0).map_err(|err| MicrodropError::Protocol {
            protocol: "SWD",
            message: format!("failed to access core 0 for verification: {err}"),
        })?;

        let total_bytes = image.total_bytes();
        let mut verified = 0usize;

        for segment in image.segments() {
            let mut actual = vec![0u8; segment.len()];
            core.read_8(segment.address, &mut actual)
                .map_err(|err| MicrodropError::Protocol {
                    protocol: "SWD",
                    message: format!(
                        "failed to read flash at 0x{:08X} ({} bytes): {err}",
                        segment.address,
                        segment.len()
                    ),
                })?;

            for (idx, (&expected, &got)) in segment.data.iter().zip(actual.iter()).enumerate() {
                if expected != got {
                    return Err(MicrodropError::VerificationFailed {
                        address: segment.address + idx as u64,
                        expected,
                        actual: got,
                    });
                }
            }

            verified += segment.len();
            if let Some(cb) = progress.as_deref_mut() {
                cb(&FlashProgress::new(
                    FlashStage::Verifying,
                    verified,
                    total_bytes,
                    None,
                ));
            }
        }

        Ok(())
    }

    fn reset(&mut self) -> Result<()> {
        let session = self.ensure_session()?;
        let mut core = session.core(0).map_err(|err| MicrodropError::Protocol {
            protocol: "SWD",
            message: format!("failed to access core 0 for reset: {err}"),
        })?;
        core.reset().map_err(|err| MicrodropError::Protocol {
            protocol: "SWD",
            message: format!("core reset failed: {err}"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_target_families_from_chip_names() {
        assert_eq!(infer_target_family("STM32F103C8"), TargetFamily::Stm32);
        assert_eq!(infer_target_family("stm32g431rb"), TargetFamily::Stm32);
        assert_eq!(infer_target_family("RP2040"), TargetFamily::Rp2040);
        assert_eq!(infer_target_family("ATmega328P"), TargetFamily::Avr);
        assert_eq!(infer_target_family("nRF52840_xxAA"), TargetFamily::Generic);
    }

    #[test]
    fn parses_valid_and_rejects_invalid_probe_selectors() {
        let sel = parse_probe_selector("0483:374b:066EFF32").unwrap();
        assert_eq!(sel.vendor_id, 0x0483);
        assert_eq!(sel.product_id, 0x374B);
        assert_eq!(sel.serial_number.as_deref(), Some("066EFF32"));

        assert!(matches!(
            parse_probe_selector("not-a-probe-selector"),
            Err(MicrodropError::InvalidConfig(_))
        ));
    }

    #[test]
    fn probe_rs_flasher_is_object_safe() {
        let flasher: Box<dyn Flasher> = Box::new(ProbeRsFlasher::for_chip("STM32F103C8"));
        assert_eq!(flasher.protocol_name(), "SWD (probe-rs)");
    }
}
