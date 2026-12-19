//! `microdrop-core`: Core library for the MicroDrop microcontroller flashing suite.
//!
//! Provides target-independent firmware image models, transport traits, flashing protocol
//! abstractions, and hardware-free mocks for cloud CI testing.

pub mod discovery;
pub mod error;
pub mod firmware;
pub mod flasher;
pub mod mock;
pub mod parser;
pub mod protocol;
pub mod serial;
pub mod stub;
pub mod transport;

/// Magic footer marker appended to standalone 1-click flasher binaries built from `microdrop-stub`.
pub const STUB_FOOTER_MAGIC: &[u8; 8] = b"MDROP_V1";

pub use discovery::{
    classify_usb_serial, discover_devices, format_probe_selector, list_debug_probes,
    list_serial_devices, DiscoveredDevice,
};
pub use error::{MicrodropError, Result};
pub use firmware::{crc32_bytes, FirmwareFormat, FirmwareImage, MemorySegment};
pub use flasher::{
    FlashOptions, FlashProgress, FlashReport, FlashStage, Flasher, ProgressCallback, TargetDevice,
    TargetFamily,
};
pub use mock::{ControlLineEvent, MockFlasher, MockTransport};
pub use parser::{
    detect_format, load_firmware_file, parse_elf, parse_firmware_bytes, parse_intel_hex,
    parse_raw_binary, ParseOptions,
};
pub use protocol::{
    infer_target_family, lookup_avr_signature, parse_probe_selector, ProbeRsConfig, ProbeRsFlasher,
    Stk500Config, Stk500Flasher,
};
pub use serial::SerialTransport;
pub use stub::{
    append_payload, export_standalone_flasher, find_stub_binary, has_embedded_payload,
    read_payload_from_current_exe, read_payload_from_path, read_payload_from_reader,
    EmbeddedPayload, ExportReport, StubConfig, StubTarget, STUB_FOOTER_SIZE, STUB_FORMAT_VERSION,
};
pub use transport::{SerialConfig, Transport, TransportInfo, TransportKind};
