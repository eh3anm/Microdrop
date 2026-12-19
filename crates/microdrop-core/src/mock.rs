//! In-memory mock transport and flasher implementations for hardware-free unit and CI testing.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::error::{MicrodropError, Result};
use crate::firmware::FirmwareImage;
use crate::flasher::{
    FlashOptions, FlashProgress, FlashReport, FlashStage, Flasher, ProgressCallback, TargetDevice,
    TargetFamily,
};
use crate::transport::{Transport, TransportInfo, TransportKind};

/// Control-line or lifecycle events recorded by [`MockTransport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlLineEvent {
    /// Transport opened.
    Open,
    /// Transport closed.
    Close,
    /// Outbound buffer flushed.
    Flush,
    /// Input/output buffers purged.
    Purge,
    /// DTR modem line asserted (`true`) or de-asserted (`false`).
    Dtr(bool),
    /// RTS modem line asserted (`true`) or de-asserted (`false`).
    Rts(bool),
}

type ResponderFn = Box<dyn FnMut(&[u8]) -> Vec<u8> + Send>;

/// Deterministic in-memory [`Transport`] for testing protocols without physical hardware.
///
/// Supports pre-queued inbound responses, dynamic write-triggered responders (ideal for testing
/// request/response protocols like STK500), TX byte capture, control-line recording (DTR/RTS),
/// and fault/timeout injection.
pub struct MockTransport {
    info: TransportInfo,
    open: bool,
    timeout: Duration,
    rx_queue: VecDeque<u8>,
    tx_log: Vec<u8>,
    tx_writes: Vec<Vec<u8>>,
    control_events: Vec<ControlLineEvent>,
    responder: Option<ResponderFn>,
    fail_next_write: Option<String>,
    fail_next_read: Option<String>,
    max_read_chunk: Option<usize>,
    timeout_on_empty_read: bool,
}

impl MockTransport {
    /// Creates a new closed [`MockTransport`] with default metadata (`mock://default`).
    pub fn new(id: impl Into<String>) -> Self {
        let id_str = id.into();
        let name = format!("Mock Transport ({id_str})");
        Self {
            info: TransportInfo::new(id_str, name, TransportKind::Mock),
            open: false,
            timeout: Duration::from_millis(250),
            rx_queue: VecDeque::new(),
            tx_log: Vec::new(),
            tx_writes: Vec::new(),
            control_events: Vec::new(),
            responder: None,
            fail_next_write: None,
            fail_next_read: None,
            max_read_chunk: None,
            timeout_on_empty_read: true,
        }
    }

    /// Creates a [`MockTransport`] that starts in the open state.
    pub fn opened(id: impl Into<String>) -> Self {
        let mut transport = Self::new(id);
        let _ = transport.open();
        transport
    }

    /// Appends bytes to the mock receive buffer to be returned by subsequent [`Transport::read`]
    /// calls.
    pub fn queue_rx(&mut self, data: &[u8]) {
        self.rx_queue.extend(data);
    }

    /// Installs a dynamic responder callback invoked on every [`Transport::write`] call.
    ///
    /// Any bytes returned by `responder` are immediately enqueued onto the RX buffer.
    pub fn set_responder<F>(&mut self, responder: F)
    where
        F: FnMut(&[u8]) -> Vec<u8> + Send + 'static,
    {
        self.responder = Some(Box::new(responder));
    }

    /// Limits each [`Transport::read`] call to at most `max_bytes` to test partial reads.
    pub fn set_max_read_chunk(&mut self, max_bytes: Option<usize>) {
        self.max_read_chunk = max_bytes;
    }

    /// Configures whether reading from an empty RX buffer returns [`MicrodropError::Timeout`]
    /// (`true`, default) or `Ok(0)` (`false`).
    pub fn set_timeout_on_empty_read(&mut self, enabled: bool) {
        self.timeout_on_empty_read = enabled;
    }

    /// Injects a one-shot failure on the next [`Transport::write`] call.
    pub fn fail_next_write(&mut self, message: impl Into<String>) {
        self.fail_next_write = Some(message.into());
    }

    /// Injects a one-shot failure on the next [`Transport::read`] call.
    pub fn fail_next_read(&mut self, message: impl Into<String>) {
        self.fail_next_read = Some(message.into());
    }

    /// Returns all bytes written to this transport so far.
    pub fn written_bytes(&self) -> &[u8] {
        &self.tx_log
    }

    /// Returns individual write payloads preserving call boundaries.
    pub fn write_calls(&self) -> &[Vec<u8>] {
        &self.tx_writes
    }

    /// Clears and returns all accumulated written bytes.
    pub fn take_written_bytes(&mut self) -> Vec<u8> {
        self.tx_writes.clear();
        std::mem::take(&mut self.tx_log)
    }

    /// Returns all recorded lifecycle and modem control-line events.
    pub fn control_events(&self) -> &[ControlLineEvent] {
        &self.control_events
    }

    /// Returns the number of unread bytes currently waiting in the RX queue.
    pub fn pending_rx_len(&self) -> usize {
        self.rx_queue.len()
    }

    fn ensure_open(&self) -> Result<()> {
        if !self.open {
            return Err(MicrodropError::Transport {
                message: format!("transport '{}' is not open", self.info.id),
            });
        }
        Ok(())
    }
}

impl Transport for MockTransport {
    fn info(&self) -> &TransportInfo {
        &self.info
    }

    fn open(&mut self) -> Result<()> {
        if !self.open {
            self.open = true;
            self.control_events.push(ControlLineEvent::Open);
        }
        Ok(())
    }

    fn close(&mut self) -> Result<()> {
        if self.open {
            self.open = false;
            self.control_events.push(ControlLineEvent::Close);
        }
        Ok(())
    }

    fn is_open(&self) -> bool {
        self.open
    }

    fn write(&mut self, data: &[u8]) -> Result<usize> {
        self.ensure_open()?;

        if let Some(message) = self.fail_next_write.take() {
            return Err(MicrodropError::Transport { message });
        }

        self.tx_log.extend_from_slice(data);
        self.tx_writes.push(data.to_vec());

        if let Some(responder) = self.responder.as_mut() {
            let reply = responder(data);
            self.rx_queue.extend(reply);
        }

        Ok(data.len())
    }

    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.ensure_open()?;

        if let Some(message) = self.fail_next_read.take() {
            return Err(MicrodropError::Transport { message });
        }

        if buf.is_empty() {
            return Ok(0);
        }

        if self.rx_queue.is_empty() {
            if self.timeout_on_empty_read {
                return Err(MicrodropError::Timeout {
                    operation: "read".to_string(),
                    timeout_ms: self.timeout.as_millis() as u64,
                });
            }
            return Ok(0);
        }

        let limit = self
            .max_read_chunk
            .map_or(buf.len(), |max_chunk| buf.len().min(max_chunk));
        let to_read = limit.min(self.rx_queue.len());

        for slot in buf.iter_mut().take(to_read) {
            if let Some(byte) = self.rx_queue.pop_front() {
                *slot = byte;
            }
        }

        Ok(to_read)
    }

    fn flush(&mut self) -> Result<()> {
        self.ensure_open()?;
        self.control_events.push(ControlLineEvent::Flush);
        Ok(())
    }

    fn set_timeout(&mut self, timeout: Duration) -> Result<()> {
        self.timeout = timeout;
        Ok(())
    }

    fn timeout(&self) -> Duration {
        self.timeout
    }

    fn set_dtr(&mut self, level: bool) -> Result<()> {
        self.ensure_open()?;
        self.control_events.push(ControlLineEvent::Dtr(level));
        Ok(())
    }

    fn set_rts(&mut self, level: bool) -> Result<()> {
        self.ensure_open()?;
        self.control_events.push(ControlLineEvent::Rts(level));
        Ok(())
    }

    fn purge(&mut self) -> Result<()> {
        self.ensure_open()?;
        self.rx_queue.clear();
        self.control_events.push(ControlLineEvent::Purge);
        Ok(())
    }
}

/// In-memory [`Flasher`] implementation simulating flash memory, erasing, programming, and
/// read-back verification for tests and dry-run workflows.
pub struct MockFlasher {
    target: TargetDevice,
    base_address: u64,
    memory: Vec<u8>,
    erase_count: usize,
    reset_count: usize,
    corrupt_offset: Option<usize>,
}

impl MockFlasher {
    /// Creates a new [`MockFlasher`] simulating a target with `flash_size` bytes starting at
    /// `base_address` (initialized to erased `0xFF` state).
    pub fn new(target: TargetDevice, base_address: u64, flash_size: usize) -> Self {
        Self {
            target,
            base_address,
            memory: vec![0xFF; flash_size],
            erase_count: 0,
            reset_count: 0,
            corrupt_offset: None,
        }
    }

    /// Creates a pre-configured mock ATmega328P flasher (32 KiB flash, 128-byte pages).
    pub fn atmega328p() -> Self {
        let mut target = TargetDevice::new(TargetFamily::Avr, "ATmega328P");
        target.flash_size = Some(32 * 1024);
        target.page_size = Some(128);
        target.signature = Some(vec![0x1E, 0x95, 0x0F]);
        Self::new(target, 0x0000, 32 * 1024)
    }

    /// Returns a slice of the simulated flash memory contents.
    pub fn memory(&self) -> &[u8] {
        &self.memory
    }

    /// Returns the number of times [`Flasher::erase`] was invoked.
    pub fn erase_count(&self) -> usize {
        self.erase_count
    }

    /// Returns the number of times [`Flasher::reset`] was invoked.
    pub fn reset_count(&self) -> usize {
        self.reset_count
    }

    /// Causes verification to flip a bit at `offset` (relative to `base_address`) to test
    /// [`MicrodropError::VerificationFailed`] handling.
    pub fn inject_verification_corruption(&mut self, offset: Option<usize>) {
        self.corrupt_offset = offset;
    }

    fn resolve_offset(&self, address: u64, len: usize) -> Result<usize> {
        let rel =
            address
                .checked_sub(self.base_address)
                .ok_or(MicrodropError::AddressOutOfBounds {
                    address,
                    length: len,
                })?;
        let start = usize::try_from(rel).map_err(|_| MicrodropError::AddressOutOfBounds {
            address,
            length: len,
        })?;
        let end = start
            .checked_add(len)
            .ok_or(MicrodropError::AddressOutOfBounds {
                address,
                length: len,
            })?;

        if end > self.memory.len() {
            return Err(MicrodropError::AddressOutOfBounds {
                address,
                length: len,
            });
        }
        Ok(start)
    }
}

impl Flasher for MockFlasher {
    fn protocol_name(&self) -> &'static str {
        "Mock"
    }

    fn probe(&mut self) -> Result<TargetDevice> {
        Ok(self.target.clone())
    }

    fn erase(&mut self) -> Result<()> {
        self.memory.fill(0xFF);
        self.erase_count += 1;
        Ok(())
    }

    fn flash(
        &mut self,
        image: &FirmwareImage,
        options: &FlashOptions,
        mut progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<FlashReport> {
        let started = Instant::now();
        let total_bytes = image.total_bytes();
        let page_size = options
            .page_size
            .or(self.target.page_size)
            .unwrap_or(128)
            .max(1);

        if let Some(cb) = progress.as_deref_mut() {
            cb(&FlashProgress::new(
                FlashStage::Connecting,
                0,
                total_bytes,
                Some(format!("Connected to {}", self.target.name)),
            ));
        }

        if options.erase_before_write {
            if let Some(cb) = progress.as_deref_mut() {
                cb(&FlashProgress::new(
                    FlashStage::Erasing,
                    0,
                    total_bytes,
                    Some("Erasing target flash".to_string()),
                ));
            }
            self.erase()?;
        }

        let mut written = 0usize;
        for segment in image.segments() {
            let effective_addr = options.base_address.map_or(segment.address, |base| {
                if image.segments().len() == 1 && segment.address == 0 {
                    base
                } else {
                    segment.address
                }
            });

            let base_offset = self.resolve_offset(effective_addr, segment.len())?;
            for (chunk_idx, chunk) in segment.data.chunks(page_size).enumerate() {
                let offset = base_offset + chunk_idx * page_size;
                self.memory[offset..offset + chunk.len()].copy_from_slice(chunk);
                written += chunk.len();

                if let Some(cb) = progress.as_deref_mut() {
                    cb(&FlashProgress::new(
                        FlashStage::Writing,
                        written,
                        total_bytes,
                        None,
                    ));
                }
            }
        }

        if options.verify {
            if let Some(corrupt_offset) = self.corrupt_offset {
                if let Some(byte) = self.memory.get_mut(corrupt_offset) {
                    *byte ^= 0xFF;
                }
            }
            self.verify(image, progress.as_deref_mut())?;
        }

        if options.reset_after_flash {
            if let Some(cb) = progress.as_deref_mut() {
                cb(&FlashProgress::new(
                    FlashStage::Resetting,
                    total_bytes,
                    total_bytes,
                    Some("Resetting target".to_string()),
                ));
            }
            self.reset()?;
        }

        if let Some(cb) = progress {
            cb(&FlashProgress::new(
                FlashStage::Complete,
                total_bytes,
                total_bytes,
                Some("Flash complete".to_string()),
            ));
        }

        Ok(FlashReport {
            target: self.target.clone(),
            bytes_written: written,
            verified: options.verify,
            duration: started.elapsed(),
        })
    }

    fn verify(
        &mut self,
        image: &FirmwareImage,
        mut progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<()> {
        let total_bytes = image.total_bytes();
        let mut verified = 0usize;

        for segment in image.segments() {
            let offset = self.resolve_offset(segment.address, segment.len())?;
            for (idx, &expected) in segment.data.iter().enumerate() {
                let actual = self.memory[offset + idx];
                if actual != expected {
                    return Err(MicrodropError::VerificationFailed {
                        address: segment.address + idx as u64,
                        expected,
                        actual,
                    });
                }
                verified += 1;
            }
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
        self.reset_count += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traits_are_object_safe() {
        let transport: Box<dyn Transport> = Box::new(MockTransport::opened("mock://dyn"));
        assert!(transport.is_open());

        let mut flasher: Box<dyn Flasher> = Box::new(MockFlasher::atmega328p());
        assert_eq!(flasher.protocol_name(), "Mock");
        assert_eq!(flasher.probe().unwrap().name, "ATmega328P");
    }

    #[test]
    fn mock_transport_records_tx_rx_and_control_lines() {
        let mut transport = MockTransport::new("mock://avr0");
        assert!(!transport.is_open());

        // Operations on a closed transport must fail.
        assert!(transport.write(b"hi").is_err());

        transport.open().unwrap();
        assert!(transport.is_open());

        // Simulate Arduino DTR auto-reset pulse.
        transport.set_dtr(false).unwrap();
        transport.set_dtr(true).unwrap();
        transport.purge().unwrap();

        // Simulate STK500 GET_SYNC responder: [0x30, 0x20] -> [0x14, 0x10].
        transport.set_responder(|tx| {
            if tx == [0x30, 0x20] {
                vec![0x14, 0x10]
            } else {
                vec![]
            }
        });

        transport.write_all(&[0x30, 0x20]).unwrap();
        transport.flush().unwrap();

        let mut reply = [0u8; 2];
        transport.read_exact(&mut reply).unwrap();
        assert_eq!(reply, [0x14, 0x10]);
        assert_eq!(transport.written_bytes(), &[0x30, 0x20]);

        transport.close().unwrap();
        assert!(!transport.is_open());
        assert_eq!(
            transport.control_events(),
            &[
                ControlLineEvent::Open,
                ControlLineEvent::Dtr(false),
                ControlLineEvent::Dtr(true),
                ControlLineEvent::Purge,
                ControlLineEvent::Flush,
                ControlLineEvent::Close,
            ]
        );
    }

    #[test]
    fn mock_transport_handles_partial_reads_and_timeouts() {
        let mut transport = MockTransport::opened("mock://chunked");
        transport.set_max_read_chunk(Some(2));
        transport.queue_rx(b"abcdef");

        let mut buf = [0u8; 6];
        transport.read_exact(&mut buf).unwrap();
        assert_eq!(&buf, b"abcdef");

        let err = transport.read(&mut buf).unwrap_err();
        assert!(matches!(err, MicrodropError::Timeout { .. }));
    }

    #[test]
    fn mock_transport_supports_fault_injection() {
        let mut transport = MockTransport::opened("mock://fault");
        transport.fail_next_write("cable unplugged");
        let err = transport.write(b"ping").unwrap_err();
        assert!(matches!(err, MicrodropError::Transport { .. }));

        // Subsequent write succeeds.
        assert_eq!(transport.write(b"ping").unwrap(), 4);
    }

    #[test]
    fn mock_flasher_flashes_verifies_and_reports_progress() {
        let mut flasher = MockFlasher::atmega328p();
        let target = flasher.probe().unwrap();
        assert_eq!(target.name, "ATmega328P");

        let payload: Vec<u8> = (0..300u16).map(|i| (i & 0xFF) as u8).collect();
        let image = FirmwareImage::from_raw_bytes(0x0000, payload.clone());

        let mut stages = Vec::new();
        let mut cb = |p: &FlashProgress| {
            stages.push(p.stage);
        };

        let report = flasher
            .flash(&image, &FlashOptions::default(), Some(&mut cb))
            .unwrap();

        assert_eq!(report.bytes_written, 300);
        assert!(report.verified);
        assert_eq!(flasher.erase_count(), 1);
        assert_eq!(flasher.reset_count(), 1);
        assert_eq!(&flasher.memory()[..300], payload.as_slice());
        assert_eq!(stages.first(), Some(&FlashStage::Connecting));
        assert_eq!(stages.last(), Some(&FlashStage::Complete));
    }

    #[test]
    fn mock_flasher_detects_verification_mismatch() {
        let mut flasher = MockFlasher::atmega328p();
        flasher.inject_verification_corruption(Some(42));

        let image = FirmwareImage::from_raw_bytes(0x0000, vec![0x5A; 64]);
        let err = flasher
            .flash(&image, &FlashOptions::default(), None)
            .unwrap_err();

        assert!(matches!(
            err,
            MicrodropError::VerificationFailed {
                address: 42,
                expected: 0x5A,
                actual: 0xA5
            }
        ));
    }
}
