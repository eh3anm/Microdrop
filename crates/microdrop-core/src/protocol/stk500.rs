//! AVR / Arduino STK500v1 (Optiboot) serial flashing protocol implementation.
//!
//! Generic over [`Transport`], allowing the exact same state machine to flash real AVR boards
//! over [`crate::serial::SerialTransport`] and run deterministic protocol tests in cloud CI
//! using [`crate::mock::MockTransport`].

use std::thread;
use std::time::{Duration, Instant};

use crate::error::{MicrodropError, Result};
use crate::firmware::FirmwareImage;
use crate::flasher::{
    FlashOptions, FlashProgress, FlashReport, FlashStage, Flasher, ProgressCallback, TargetDevice,
    TargetFamily,
};
use crate::transport::Transport;

// STK500v1 protocol constants (Atmel AVR061).
pub const STK_OK: u8 = 0x10;
pub const STK_FAILED: u8 = 0x11;
pub const STK_INSYNC: u8 = 0x14;
pub const STK_NOSYNC: u8 = 0x15;
pub const CRC_EOP: u8 = 0x20;

pub const STK_GET_SYNC: u8 = 0x30;
pub const STK_ENTER_PROGMODE: u8 = 0x50;
pub const STK_LEAVE_PROGMODE: u8 = 0x51;
pub const STK_CHIP_ERASE: u8 = 0x52;
pub const STK_LOAD_ADDRESS: u8 = 0x55;
pub const STK_PROG_PAGE: u8 = 0x64;
pub const STK_READ_PAGE: u8 = 0x74;
pub const STK_READ_SIGN: u8 = 0x75;

const MEMTYPE_FLASH: u8 = b'F';

/// Timing and retry configuration for [`Stk500Flasher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stk500Config {
    /// Pulse DTR/RTS before synchronization to reset Arduino boards into their bootloader.
    pub auto_reset_dtr: bool,
    /// Duration of the DTR low reset pulse in milliseconds.
    pub reset_pulse_ms: u64,
    /// Wait time after releasing DTR so Optiboot finishes initializing before `STK_GET_SYNC`.
    pub post_reset_delay_ms: u64,
    /// Maximum number of `STK_GET_SYNC` attempts before failing.
    pub sync_attempts: u8,
    /// Fallback flash page size in bytes when the chip signature is unrecognized.
    pub default_page_size: usize,
}

impl Default for Stk500Config {
    fn default() -> Self {
        Self {
            auto_reset_dtr: true,
            reset_pulse_ms: 50,
            post_reset_delay_ms: 150,
            sync_attempts: 5,
            default_page_size: 128,
        }
    }
}

/// Maps a 3-byte AVR device signature to known device characteristics.
pub fn lookup_avr_signature(sig: [u8; 3], fallback_page_size: usize) -> TargetDevice {
    let (name, flash_size, page_size) = match sig {
        [0x1E, 0x95, 0x0F] => ("ATmega328P", Some(32 * 1024), Some(128)),
        [0x1E, 0x95, 0x16] => ("ATmega328PB", Some(32 * 1024), Some(128)),
        [0x1E, 0x94, 0x06] => ("ATmega168", Some(16 * 1024), Some(128)),
        [0x1E, 0x94, 0x0B] => ("ATmega168P", Some(16 * 1024), Some(128)),
        [0x1E, 0x95, 0x87] => ("ATmega32U4", Some(32 * 1024), Some(128)),
        [0x1E, 0x98, 0x01] => ("ATmega2560", Some(256 * 1024), Some(256)),
        [0x1E, 0x93, 0x0B] => ("ATtiny85", Some(8 * 1024), Some(64)),
        _ => ("Unknown AVR", None, Some(fallback_page_size)),
    };

    let mut device = TargetDevice::new(TargetFamily::Avr, name);
    device.flash_size = flash_size;
    device.page_size = page_size;
    device.signature = Some(sig.to_vec());
    device
}

/// STK500v1 (Arduino/AVR) flasher operating over any [`Transport`].
pub struct Stk500Flasher<T: Transport> {
    transport: T,
    config: Stk500Config,
    cached_target: Option<TargetDevice>,
}

impl<T: Transport> Stk500Flasher<T> {
    /// Creates a new [`Stk500Flasher`] wrapping `transport` with default Arduino timings.
    pub fn new(transport: T) -> Self {
        Self::with_config(transport, Stk500Config::default())
    }

    /// Creates a new [`Stk500Flasher`] with custom [`Stk500Config`] timings/retries.
    pub fn with_config(transport: T, config: Stk500Config) -> Self {
        Self {
            transport,
            config,
            cached_target: None,
        }
    }

    /// Returns a shared reference to the underlying transport.
    pub fn transport(&self) -> &T {
        &self.transport
    }

    /// Returns a mutable reference to the underlying transport.
    pub fn transport_mut(&mut self) -> &mut T {
        &mut self.transport
    }

    /// Consumes the flasher and returns the underlying transport.
    pub fn into_inner(self) -> T {
        self.transport
    }

    fn ensure_open(&mut self) -> Result<()> {
        if !self.transport.is_open() {
            self.transport.open()?;
        }
        Ok(())
    }

    fn pulse_dtr_reset(&mut self) -> Result<()> {
        self.ensure_open()?;
        self.transport.set_dtr(false)?;
        self.transport.set_rts(false)?;
        if self.config.reset_pulse_ms > 0 {
            thread::sleep(Duration::from_millis(self.config.reset_pulse_ms));
        }
        self.transport.set_dtr(true)?;
        self.transport.set_rts(true)?;
        if self.config.post_reset_delay_ms > 0 {
            thread::sleep(Duration::from_millis(self.config.post_reset_delay_ms));
        }
        self.transport.purge()?;
        Ok(())
    }

    fn expect_sync_ok(&mut self, context: &str) -> Result<()> {
        let mut resp = [0u8; 2];
        self.transport.read_exact(&mut resp)?;
        if resp[0] != STK_INSYNC || resp[1] != STK_OK {
            return Err(MicrodropError::Protocol {
                protocol: "STK500",
                message: format!(
                    "{context}: expected [0x{STK_INSYNC:02X}, 0x{STK_OK:02X}], got [0x{:02X}, 0x{:02X}]",
                    resp[0], resp[1]
                ),
            });
        }
        Ok(())
    }

    fn sync(&mut self) -> Result<()> {
        self.ensure_open()?;
        let attempts = self.config.sync_attempts.max(1);
        let mut last_err = None;

        for _ in 0..attempts {
            let _ = self.transport.purge();
            self.transport.write_all(&[STK_GET_SYNC, CRC_EOP])?;
            self.transport.flush()?;

            match self.expect_sync_ok("STK_GET_SYNC") {
                Ok(()) => return Ok(()),
                Err(err) => last_err = Some(err),
            }
        }

        Err(last_err.unwrap_or_else(|| MicrodropError::Protocol {
            protocol: "STK500",
            message: "failed to synchronize with STK500 bootloader".to_string(),
        }))
    }

    fn enter_progmode(&mut self) -> Result<()> {
        self.transport.write_all(&[STK_ENTER_PROGMODE, CRC_EOP])?;
        self.transport.flush()?;
        self.expect_sync_ok("STK_ENTER_PROGMODE")
    }

    fn leave_progmode(&mut self) -> Result<()> {
        self.transport.write_all(&[STK_LEAVE_PROGMODE, CRC_EOP])?;
        self.transport.flush()?;
        self.expect_sync_ok("STK_LEAVE_PROGMODE")
    }

    fn read_signature(&mut self) -> Result<[u8; 3]> {
        self.transport.write_all(&[STK_READ_SIGN, CRC_EOP])?;
        self.transport.flush()?;

        let mut resp = [0u8; 5];
        self.transport.read_exact(&mut resp)?;
        if resp[0] != STK_INSYNC || resp[4] != STK_OK {
            return Err(MicrodropError::Protocol {
                protocol: "STK500",
                message: format!(
                    "STK_READ_SIGN: unexpected framing [0x{:02X}, .., 0x{:02X}]",
                    resp[0], resp[4]
                ),
            });
        }
        Ok([resp[1], resp[2], resp[3]])
    }

    fn chip_erase(&mut self) -> Result<()> {
        self.transport.write_all(&[STK_CHIP_ERASE, CRC_EOP])?;
        self.transport.flush()?;
        self.expect_sync_ok("STK_CHIP_ERASE")
    }

    fn load_address(&mut self, byte_address: u64) -> Result<()> {
        if !byte_address.is_multiple_of(2) {
            return Err(MicrodropError::AddressOutOfBounds {
                address: byte_address,
                length: 1,
            });
        }
        let word_addr = byte_address / 2;
        let word_u16 =
            u16::try_from(word_addr).map_err(|_| MicrodropError::AddressOutOfBounds {
                address: byte_address,
                length: 0,
            })?;
        let [lo, hi] = word_u16.to_le_bytes();
        self.transport
            .write_all(&[STK_LOAD_ADDRESS, lo, hi, CRC_EOP])?;
        self.transport.flush()?;
        self.expect_sync_ok("STK_LOAD_ADDRESS")
    }

    fn prog_page(&mut self, byte_address: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() || data.len() > u16::MAX as usize {
            return Err(MicrodropError::InvalidConfig(format!(
                "invalid STK500 page length: {} bytes",
                data.len()
            )));
        }

        self.load_address(byte_address)?;
        let [hi, lo] = (data.len() as u16).to_be_bytes();

        let mut packet = Vec::with_capacity(5 + data.len());
        packet.push(STK_PROG_PAGE);
        packet.push(hi);
        packet.push(lo);
        packet.push(MEMTYPE_FLASH);
        packet.extend_from_slice(data);
        packet.push(CRC_EOP);

        self.transport.write_all(&packet)?;
        self.transport.flush()?;
        self.expect_sync_ok("STK_PROG_PAGE")
    }

    fn read_page(&mut self, byte_address: u64, length: usize) -> Result<Vec<u8>> {
        if length == 0 || length > u16::MAX as usize {
            return Err(MicrodropError::InvalidConfig(format!(
                "invalid STK500 read length: {length} bytes"
            )));
        }

        self.load_address(byte_address)?;
        let [hi, lo] = (length as u16).to_be_bytes();
        self.transport
            .write_all(&[STK_READ_PAGE, hi, lo, MEMTYPE_FLASH, CRC_EOP])?;
        self.transport.flush()?;

        let mut header = [0u8; 1];
        self.transport.read_exact(&mut header)?;
        if header[0] != STK_INSYNC {
            return Err(MicrodropError::Protocol {
                protocol: "STK500",
                message: format!(
                    "STK_READ_PAGE: expected STK_INSYNC (0x{STK_INSYNC:02X}), got 0x{:02X}",
                    header[0]
                ),
            });
        }

        let mut buf = vec![0u8; length];
        self.transport.read_exact(&mut buf)?;

        let mut trailer = [0u8; 1];
        self.transport.read_exact(&mut trailer)?;
        if trailer[0] != STK_OK {
            return Err(MicrodropError::Protocol {
                protocol: "STK500",
                message: format!(
                    "STK_READ_PAGE: expected STK_OK (0x{STK_OK:02X}), got 0x{:02X}",
                    trailer[0]
                ),
            });
        }

        Ok(buf)
    }

    fn verify_in_session(
        &mut self,
        image: &FirmwareImage,
        page_size: usize,
        mut progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<()> {
        let total_bytes = image.total_bytes();
        let mut verified = 0usize;

        for segment in image.segments() {
            let mut offset = 0usize;
            while offset < segment.data.len() {
                let chunk_len = (segment.data.len() - offset).min(page_size);
                // Ensure even-length reads for word-addressed flash when possible.
                let read_len = if chunk_len % 2 == 1 {
                    chunk_len + 1
                } else {
                    chunk_len
                };
                let addr = segment.address + offset as u64;
                let actual = self.read_page(addr, read_len)?;

                for (i, &expected) in segment.data[offset..offset + chunk_len].iter().enumerate() {
                    if actual[i] != expected {
                        return Err(MicrodropError::VerificationFailed {
                            address: addr + i as u64,
                            expected,
                            actual: actual[i],
                        });
                    }
                }

                offset += chunk_len;
                verified += chunk_len;
                if let Some(cb) = progress.as_deref_mut() {
                    cb(&FlashProgress::new(
                        FlashStage::Verifying,
                        verified,
                        total_bytes,
                        None,
                    ));
                }
            }
        }

        Ok(())
    }
}

impl<T: Transport> Flasher for Stk500Flasher<T> {
    fn protocol_name(&self) -> &'static str {
        "STK500v1"
    }

    fn probe(&mut self) -> Result<TargetDevice> {
        self.ensure_open()?;
        if self.config.auto_reset_dtr {
            self.pulse_dtr_reset()?;
        }
        self.sync()?;
        self.enter_progmode()?;
        let sig_result = self.read_signature();
        let leave_result = self.leave_progmode();

        let sig = sig_result?;
        leave_result?;

        let target = lookup_avr_signature(sig, self.config.default_page_size);
        self.cached_target = Some(target.clone());
        Ok(target)
    }

    fn erase(&mut self) -> Result<()> {
        self.ensure_open()?;
        if self.config.auto_reset_dtr {
            self.pulse_dtr_reset()?;
        }
        self.sync()?;
        self.enter_progmode()?;
        let erase_result = self.chip_erase();
        let leave_result = self.leave_progmode();
        erase_result?;
        leave_result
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
                Some("Synchronizing with STK500 bootloader".to_string()),
            ));
        }

        self.ensure_open()?;
        if self.config.auto_reset_dtr {
            self.pulse_dtr_reset()?;
        }
        self.sync()?;
        self.enter_progmode()?;

        let flash_result: Result<(TargetDevice, usize)> = (|| {
            let sig = self.read_signature()?;
            let target = lookup_avr_signature(sig, self.config.default_page_size);
            self.cached_target = Some(target.clone());

            let page_size = options
                .page_size
                .or(target.page_size)
                .unwrap_or(self.config.default_page_size)
                .max(2);

            if options.erase_before_write {
                if let Some(cb) = progress.as_deref_mut() {
                    cb(&FlashProgress::new(
                        FlashStage::Erasing,
                        0,
                        total_bytes,
                        Some(format!("Erasing {}", target.name)),
                    ));
                }
                self.chip_erase()?;
            }

            let mut bytes_written = 0usize;
            for segment in image.segments() {
                // Align writes to page boundaries, filling leading/trailing padding with 0xFF.
                let seg_start = segment.address;
                let seg_end = seg_start + segment.data.len() as u64;
                let aligned_start = (seg_start / page_size as u64) * page_size as u64;
                let mut page_addr = aligned_start;

                while page_addr < seg_end {
                    let page_end = page_addr + page_size as u64;
                    let mut page_buf = vec![0xFFu8; page_size];

                    let copy_start = seg_start.max(page_addr);
                    let copy_end = seg_end.min(page_end);
                    let src_start = (copy_start - seg_start) as usize;
                    let src_len = (copy_end - copy_start) as usize;
                    let dst_start = (copy_start - page_addr) as usize;
                    page_buf[dst_start..dst_start + src_len]
                        .copy_from_slice(&segment.data[src_start..src_start + src_len]);

                    self.prog_page(page_addr, &page_buf)?;
                    bytes_written += src_len;

                    if let Some(cb) = progress.as_deref_mut() {
                        cb(&FlashProgress::new(
                            FlashStage::Writing,
                            bytes_written,
                            total_bytes,
                            None,
                        ));
                    }

                    page_addr = page_end;
                }
            }

            if options.verify {
                self.verify_in_session(image, page_size, progress.as_deref_mut())?;
            }

            Ok((target, bytes_written))
        })();

        // Always attempt to exit programming mode cleanly so the bootloader can boot the app.
        let leave_result = self.leave_progmode();
        let (target, bytes_written) = flash_result?;
        leave_result?;

        if options.reset_after_flash {
            if let Some(cb) = progress.as_deref_mut() {
                cb(&FlashProgress::new(
                    FlashStage::Resetting,
                    total_bytes,
                    total_bytes,
                    Some("Restarting target MCU".to_string()),
                ));
            }
            // Leaving Optiboot progmode starts the application; optionally pulse DTR only if needed.
        }

        if let Some(cb) = progress {
            cb(&FlashProgress::new(
                FlashStage::Complete,
                total_bytes,
                total_bytes,
                Some(format!("Flashed {}", target.name)),
            ));
        }

        Ok(FlashReport {
            target,
            bytes_written,
            verified: options.verify,
            duration: started.elapsed(),
        })
    }

    fn verify(
        &mut self,
        image: &FirmwareImage,
        progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<()> {
        self.ensure_open()?;
        if self.config.auto_reset_dtr {
            self.pulse_dtr_reset()?;
        }
        self.sync()?;
        self.enter_progmode()?;
        let page_size = self
            .cached_target
            .as_ref()
            .and_then(|t| t.page_size)
            .unwrap_or(self.config.default_page_size);
        let verify_result = self.verify_in_session(image, page_size, progress);
        let leave_result = self.leave_progmode();
        verify_result?;
        leave_result
    }

    fn reset(&mut self) -> Result<()> {
        self.pulse_dtr_reset()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::mock::{ControlLineEvent, MockTransport};

    /// Stateful in-memory Optiboot/STK500v1 simulator attached to [`MockTransport`].
    struct FakeOptiboot {
        flash: Vec<u8>,
        signature: [u8; 3],
        word_address: u16,
        fail_first_sync: bool,
        corrupt_read_at: Option<usize>,
        erased: bool,
    }

    impl FakeOptiboot {
        fn atmega328p() -> Self {
            Self {
                flash: vec![0xFF; 32 * 1024],
                signature: [0x1E, 0x95, 0x0F],
                word_address: 0,
                fail_first_sync: false,
                corrupt_read_at: None,
                erased: false,
            }
        }

        fn handle_packet(&mut self, tx: &[u8]) -> Vec<u8> {
            if tx.is_empty() {
                return vec![];
            }
            match tx[0] {
                STK_GET_SYNC => {
                    if self.fail_first_sync {
                        self.fail_first_sync = false;
                        return vec![STK_NOSYNC, STK_FAILED];
                    }
                    vec![STK_INSYNC, STK_OK]
                }
                STK_ENTER_PROGMODE | STK_LEAVE_PROGMODE => vec![STK_INSYNC, STK_OK],
                STK_CHIP_ERASE => {
                    self.flash.fill(0xFF);
                    self.erased = true;
                    vec![STK_INSYNC, STK_OK]
                }
                STK_READ_SIGN => vec![
                    STK_INSYNC,
                    self.signature[0],
                    self.signature[1],
                    self.signature[2],
                    STK_OK,
                ],
                STK_LOAD_ADDRESS => {
                    self.word_address = u16::from_le_bytes([tx[1], tx[2]]);
                    vec![STK_INSYNC, STK_OK]
                }
                STK_PROG_PAGE => {
                    let len = u16::from_be_bytes([tx[1], tx[2]]) as usize;
                    assert_eq!(tx[3], MEMTYPE_FLASH);
                    let byte_addr = usize::from(self.word_address) * 2;
                    let payload = &tx[4..4 + len];
                    self.flash[byte_addr..byte_addr + len].copy_from_slice(payload);
                    vec![STK_INSYNC, STK_OK]
                }
                STK_READ_PAGE => {
                    let len = u16::from_be_bytes([tx[1], tx[2]]) as usize;
                    assert_eq!(tx[3], MEMTYPE_FLASH);
                    let byte_addr = usize::from(self.word_address) * 2;
                    let mut out = Vec::with_capacity(len + 2);
                    out.push(STK_INSYNC);
                    out.extend_from_slice(&self.flash[byte_addr..byte_addr + len]);
                    if let Some(corrupt_addr) = self.corrupt_read_at {
                        if corrupt_addr >= byte_addr && corrupt_addr < byte_addr + len {
                            out[1 + (corrupt_addr - byte_addr)] ^= 0xFF;
                        }
                    }
                    out.push(STK_OK);
                    out
                }
                _ => vec![STK_NOSYNC, STK_FAILED],
            }
        }
    }

    fn fast_config() -> Stk500Config {
        Stk500Config {
            auto_reset_dtr: true,
            reset_pulse_ms: 0,
            post_reset_delay_ms: 0,
            sync_attempts: 3,
            default_page_size: 128,
        }
    }

    #[test]
    fn stk500_probes_flashes_and_verifies_over_mock_transport() {
        let mcu = Arc::new(Mutex::new(FakeOptiboot::atmega328p()));
        mcu.lock().unwrap().fail_first_sync = true; // Verify retry recovery!

        let mcu_responder = Arc::clone(&mcu);
        let mut transport = MockTransport::new("mock://ttyUSB0");
        transport.set_responder(move |tx| mcu_responder.lock().unwrap().handle_packet(tx));

        let mut flasher = Stk500Flasher::with_config(transport, fast_config());

        // 300 bytes spans 3 x 128-byte ATmega328P pages (last page partially filled + 0xFF padded).
        let firmware_bytes: Vec<u8> = (0..300u16).map(|i| ((i * 7) & 0xFF) as u8).collect();
        let image = FirmwareImage::from_raw_bytes(0x0000, firmware_bytes.clone());

        let mut stages = Vec::new();
        let mut on_progress = |p: &FlashProgress| stages.push(p.stage);

        let report = flasher
            .flash(&image, &FlashOptions::default(), Some(&mut on_progress))
            .unwrap();

        assert_eq!(report.target.name, "ATmega328P");
        assert_eq!(report.target.family, TargetFamily::Avr);
        assert_eq!(report.bytes_written, 300);
        assert!(report.verified);

        let state = mcu.lock().unwrap();
        assert!(state.erased);
        assert_eq!(&state.flash[..300], firmware_bytes.as_slice());
        // Trailing bytes of the 3rd page must remain erased (0xFF).
        assert!(state.flash[300..384].iter().all(|&b| b == 0xFF));

        assert_eq!(stages.first(), Some(&FlashStage::Connecting));
        assert!(stages.contains(&FlashStage::Erasing));
        assert!(stages.contains(&FlashStage::Writing));
        assert!(stages.contains(&FlashStage::Verifying));
        assert_eq!(stages.last(), Some(&FlashStage::Complete));

        // Verify DTR auto-reset pulse was emitted.
        let events = flasher.transport().control_events();
        assert!(events.contains(&ControlLineEvent::Dtr(false)));
        assert!(events.contains(&ControlLineEvent::Dtr(true)));
    }

    #[test]
    fn stk500_detects_verification_mismatch_at_exact_address() {
        let mcu = Arc::new(Mutex::new(FakeOptiboot::atmega328p()));
        mcu.lock().unwrap().corrupt_read_at = Some(135); // Inside page 2

        let mcu_responder = Arc::clone(&mcu);
        let mut transport = MockTransport::new("mock://ttyUSB0");
        transport.set_responder(move |tx| mcu_responder.lock().unwrap().handle_packet(tx));

        let mut flasher = Stk500Flasher::with_config(transport, fast_config());
        let image = FirmwareImage::from_raw_bytes(0x0000, vec![0xA5; 200]);

        let err = flasher
            .flash(&image, &FlashOptions::default(), None)
            .unwrap_err();

        assert!(matches!(
            err,
            MicrodropError::VerificationFailed {
                address: 135,
                expected: 0xA5,
                actual: 0x5A
            }
        ));
    }
}
