//! Hardware transport traits and connection metadata.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::{MicrodropError, Result};

/// Physical or virtual communication link category used to talk to a programmer or MCU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TransportKind {
    /// UART / USB-to-TTL serial link (e.g., CH340, CP2102, FTDI, CDC-ACM).
    Serial,
    /// ARM Serial Wire Debug (e.g., ST-Link, J-Link, CMSIS-DAP).
    Swd,
    /// JTAG debug interface.
    Jtag,
    /// USB Device Firmware Upgrade (DFU).
    UsbDfu,
    /// In-memory mock transport for automated testing without hardware.
    Mock,
}

impl fmt::Display for TransportKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Serial => write!(f, "Serial"),
            Self::Swd => write!(f, "SWD"),
            Self::Jtag => write!(f, "JTAG"),
            Self::UsbDfu => write!(f, "USB DFU"),
            Self::Mock => write!(f, "Mock"),
        }
    }
}

/// Configuration parameters for serial/UART transports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialConfig {
    /// Baud rate in bits per second (e.g., `115_200`, `57_600`).
    pub baud_rate: u32,
    /// Read/write timeout per I/O operation.
    pub timeout: Duration,
}

impl Default for SerialConfig {
    fn default() -> Self {
        Self {
            baud_rate: 115_200,
            timeout: Duration::from_millis(1_000),
        }
    }
}

/// Descriptive metadata for a discovered or configured hardware transport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportInfo {
    /// Platform-specific transport identifier (e.g., `/dev/ttyUSB0`, `COM3`, `mock://0`).
    pub id: String,
    /// Human-readable display name for UI/CLI presentation.
    pub name: String,
    /// Underlying transport protocol category.
    pub kind: TransportKind,
    /// Optional USB Vendor ID.
    pub vid: Option<u16>,
    /// Optional USB Product ID.
    pub pid: Option<u16>,
    /// Optional hardware serial number string.
    pub serial_number: Option<String>,
}

impl TransportInfo {
    /// Creates a new [`TransportInfo`] with no USB metadata populated.
    pub fn new(id: impl Into<String>, name: impl Into<String>, kind: TransportKind) -> Self {
        Self {
            id: id.into(),
            name: name.into(),
            kind,
            vid: None,
            pid: None,
            serial_number: None,
        }
    }
}

/// Abstraction over byte-oriented communication channels to a programmer or bootloader.
///
/// Protocol implementations (such as STK500) depend on this trait so they can run against both
/// physical hardware (`serialport`) and [`crate::mock::MockTransport`] in CI.
pub trait Transport: Send {
    /// Returns metadata describing this transport endpoint.
    fn info(&self) -> &TransportInfo;

    /// Opens the underlying connection. Calling `open` on an already open transport should succeed
    /// idempotently.
    fn open(&mut self) -> Result<()>;

    /// Closes the underlying connection. Calling `close` on an already closed transport should
    /// succeed idempotently.
    fn close(&mut self) -> Result<()>;

    /// Returns `true` if the transport is currently open and ready for I/O.
    fn is_open(&self) -> bool;

    /// Writes up to `data.len()` bytes and returns the number of bytes actually written.
    fn write(&mut self, data: &[u8]) -> Result<usize>;

    /// Reads up to `buf.len()` bytes into `buf` and returns the number of bytes read.
    fn read(&mut self, buf: &mut [u8]) -> Result<usize>;

    /// Flushes any buffered outbound bytes to the device.
    fn flush(&mut self) -> Result<()>;

    /// Updates the per-operation I/O timeout.
    fn set_timeout(&mut self, timeout: Duration) -> Result<()>;

    /// Returns the currently configured per-operation I/O timeout.
    fn timeout(&self) -> Duration;

    /// Writes the entire `data` slice, looping until all bytes are transmitted or an error occurs.
    fn write_all(&mut self, mut data: &[u8]) -> Result<()> {
        while !data.is_empty() {
            let written = self.write(data)?;
            if written == 0 {
                return Err(MicrodropError::Transport {
                    message: "write returned 0 bytes before buffer was drained".to_string(),
                });
            }
            data = &data[written..];
        }
        Ok(())
    }

    /// Reads the exact number of bytes required to fill `buf`, returning an error if EOF or a
    /// timeout occurs before `buf` is filled.
    fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<()> {
        while !buf.is_empty() {
            let read = self.read(buf)?;
            if read == 0 {
                return Err(MicrodropError::Timeout {
                    operation: "read_exact".to_string(),
                    timeout_ms: self.timeout().as_millis() as u64,
                });
            }
            buf = &mut buf[read..];
        }
        Ok(())
    }

    /// Controls the DTR (Data Terminal Ready) modem line when supported (e.g., Arduino auto-reset).
    fn set_dtr(&mut self, _level: bool) -> Result<()> {
        Ok(())
    }

    /// Controls the RTS (Request To Send) modem line when supported.
    fn set_rts(&mut self, _level: bool) -> Result<()> {
        Ok(())
    }

    /// Discards any unread input or unsent output bytes buffered in the transport layer.
    fn purge(&mut self) -> Result<()> {
        Ok(())
    }
}
