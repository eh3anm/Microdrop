//! Error types for `microdrop-core`.

use thiserror::Error;

/// Unified result alias for MicroDrop operations.
pub type Result<T> = std::result::Result<T, MicrodropError>;

/// Errors returned by MicroDrop firmware parsing, transport, and flashing operations.
#[derive(Debug, Error)]
pub enum MicrodropError {
    /// Underlying operating system I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Transport connection or data transfer error.
    #[error("transport error: {message}")]
    Transport {
        /// Human-readable description of the transport failure.
        message: String,
    },

    /// Operation exceeded the configured timeout.
    #[error("operation '{operation}' timed out after {timeout_ms} ms")]
    Timeout {
        /// Name of the operation that timed out.
        operation: String,
        /// Configured timeout duration in milliseconds.
        timeout_ms: u64,
    },

    /// Flashing protocol handshake, synchronization, or framing error.
    #[error("{protocol} protocol error: {message}")]
    Protocol {
        /// Protocol identifier (e.g., `"STK500"`, `"SWD"`).
        protocol: &'static str,
        /// Detailed protocol error description.
        message: String,
    },

    /// Failed to parse a firmware image file or byte buffer.
    #[error("failed to parse {format} firmware: {message}")]
    FirmwareParse {
        /// Firmware format name.
        format: String,
        /// Parser error details.
        message: String,
    },

    /// Firmware format or file extension is not supported.
    #[error("unsupported firmware format: {0}")]
    UnsupportedFormat(String),

    /// Requested target device, serial port, or debug probe could not be found.
    #[error("device not found: {0}")]
    DeviceNotFound(String),

    /// Read-back verification detected a byte mismatch.
    #[error(
        "verification failed at 0x{address:08X}: expected 0x{expected:02X}, got 0x{actual:02X}"
    )]
    VerificationFailed {
        /// Target memory address of the first mismatched byte.
        address: u64,
        /// Expected byte from the firmware image.
        expected: u8,
        /// Actual byte read back from the target device.
        actual: u8,
    },

    /// Segment overlaps an existing segment or exceeds target address limits.
    #[error(
        "memory address out of bounds or overlapping at 0x{address:08X} (length {length} bytes)"
    )]
    AddressOutOfBounds {
        /// Starting address of the offending region.
        address: u64,
        /// Byte length of the offending region.
        length: usize,
    },

    /// Invalid configuration or CLI/API parameter.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Feature placeholder for upcoming implementation phases.
    #[error("not yet implemented: {0}")]
    NotImplemented(&'static str),
}
