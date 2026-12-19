//! Standalone 1-click flasher (`MDROP_V1`) payload trailer reader and exporter.
//!
//! ## Binary Trailer Layout
//!
//! A standalone flasher is created by appending a metadata JSON blob, the raw firmware bytes,
//! and a fixed 32-byte little-endian footer onto a compiled `microdrop-stub` executable:
//!
//! ```text
//! ┌──────────────────────────────────────────────────────────┐
//! │ Original `microdrop-stub` executable                     │
//! ├──────────────────────────────────────────────────────────┤
//! │ UTF-8 JSON `StubConfig` (`config_len` bytes)             │
//! ├──────────────────────────────────────────────────────────┤
//! │ Raw firmware bytes (`firmware_len` bytes)                │
//! ├──────────────────────────────────────────────────────────┤
//! │ Fixed 32-byte Footer (little-endian):                    │
//! │   [0..8]   config_len:    u64                            │
//! │   [8..16]  firmware_len:  u64                            │
//! │   [16..20] payload_crc32: u32 (CRC-32 of config||fw)     │
//! │   [20..22] version:       u16 (1)                        │
//! │   [22..24] flags:         u16 (0, reserved)              │
//! │   [24..32] magic:         [u8; 8] = b"MDROP_V1"          │
//! └──────────────────────────────────────────────────────────┘
//! ```

use std::fmt;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{MicrodropError, Result};
use crate::firmware::{crc32_update, FirmwareFormat, FirmwareImage};
use crate::flasher::{FlashOptions, TargetFamily};
use crate::parser::{detect_format, parse_firmware_bytes, ParseOptions};
use crate::STUB_FOOTER_MAGIC;

/// Fixed byte length of the `MDROP_V1` trailer footer.
pub const STUB_FOOTER_SIZE: usize = 32;

/// Current binary trailer schema version.
pub const STUB_FORMAT_VERSION: u16 = 1;

const MAX_CONFIG_SIZE: u64 = 1024 * 1024; // 1 MiB
const MAX_FIRMWARE_SIZE: u64 = 128 * 1024 * 1024; // 128 MiB

/// Target operating system / architecture for exported standalone flashers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum StubTarget {
    /// Windows x86_64 executable (`.exe`).
    WindowsX64,
    /// Linux x86_64 ELF executable.
    LinuxX64,
    /// macOS Universal (ARM64 + x86_64) Mach-O executable.
    MacosUniversal,
}

impl StubTarget {
    /// Returns the canonical release artifact filename for this target's stub binary.
    pub fn stub_filename(&self) -> &'static str {
        match self {
            Self::WindowsX64 => "microdrop-stub-windows-x86_64.exe",
            Self::LinuxX64 => "microdrop-stub-linux-x86_64",
            Self::MacosUniversal => "microdrop-stub-macos-universal",
        }
    }

    /// Returns the platform's executable filename suffix (`.exe` on Windows, empty elsewhere).
    pub fn exe_extension(&self) -> &'static str {
        match self {
            Self::WindowsX64 => ".exe",
            Self::LinuxX64 | Self::MacosUniversal => "",
        }
    }

    /// Returns `true` if `self` matches the host OS running this process.
    pub fn is_current_host(&self) -> bool {
        match self {
            Self::WindowsX64 => cfg!(target_os = "windows"),
            Self::LinuxX64 => cfg!(target_os = "linux"),
            Self::MacosUniversal => cfg!(target_os = "macos"),
        }
    }

    /// Builds a default output filename from a firmware file stem (e.g., `blink-flasher.exe`).
    pub fn default_output_filename(&self, firmware_stem: &str) -> String {
        format!("{firmware_stem}-flasher{}", self.exe_extension())
    }
}

impl fmt::Display for StubTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WindowsX64 => write!(f, "windows-x86_64"),
            Self::LinuxX64 => write!(f, "linux-x86_64"),
            Self::MacosUniversal => write!(f, "macos-universal"),
        }
    }
}

/// Embedded configuration stored inside a standalone 1-click flasher binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StubConfig {
    /// Human-readable application/firmware title shown to end-users.
    pub app_name: String,
    /// Original firmware filename (e.g., `"blink.hex"`).
    pub firmware_filename: String,
    /// Format of the embedded firmware payload.
    pub firmware_format: FirmwareFormat,
    /// Target MCU family.
    pub target_family: TargetFamily,
    /// Optional specific target chip name (e.g., `"ATmega328P"`, `"STM32F103C8"`).
    pub target_chip: Option<String>,
    /// Optional serial baud rate override (e.g., `115_200` for AVR STK500).
    pub baud_rate: Option<u32>,
    /// Base flash address applied when `firmware_format` is [`FirmwareFormat::RawBinary`].
    pub base_address: u64,
    /// Flashing options (verify, erase, reset, page size).
    pub flash_options: FlashOptions,
}

impl StubConfig {
    /// Creates a [`StubConfig`] with sensible defaults for the given firmware metadata.
    pub fn new(
        app_name: impl Into<String>,
        firmware_filename: impl Into<String>,
        firmware_format: FirmwareFormat,
    ) -> Self {
        Self {
            app_name: app_name.into(),
            firmware_filename: firmware_filename.into(),
            firmware_format,
            target_family: TargetFamily::Generic,
            target_chip: None,
            baud_rate: None,
            base_address: 0,
            flash_options: FlashOptions::default(),
        }
    }
}

/// Extracted and integrity-verified payload read from a standalone `microdrop-stub` binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddedPayload {
    /// Deserialized flasher configuration.
    pub config: StubConfig,
    /// Raw embedded firmware bytes.
    pub raw_firmware: Vec<u8>,
    /// Verified IEEE 802.3 CRC-32 digest over `config_json || raw_firmware`.
    pub payload_crc32: u32,
}

impl EmbeddedPayload {
    /// Parses [`Self::raw_firmware`] into a ready-to-flash [`FirmwareImage`] using the embedded
    /// [`StubConfig`] settings.
    pub fn parse_image(&self) -> Result<FirmwareImage> {
        let opts = ParseOptions {
            base_address: self.config.base_address,
            format: Some(self.config.firmware_format),
            coalesce_adjacent: true,
        };
        parse_firmware_bytes(&self.raw_firmware, self.config.firmware_format, &opts)
    }
}

/// Summary returned after exporting a standalone 1-click flasher binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    /// Destination path of the generated executable.
    pub output_path: PathBuf,
    /// Target platform of the generated executable.
    pub target: StubTarget,
    /// Total byte size of the generated executable.
    pub total_bytes: usize,
    /// Byte size of the embedded raw firmware payload.
    pub firmware_bytes: usize,
    /// CRC-32 checksum recorded in the `MDROP_V1` footer.
    pub payload_crc32: u32,
}

/// Returns `true` if `bytes` ends with the [`STUB_FOOTER_MAGIC`] marker and is at least
/// [`STUB_FOOTER_SIZE`] bytes long.
pub fn has_embedded_payload(bytes: &[u8]) -> bool {
    bytes.len() >= STUB_FOOTER_SIZE && bytes.ends_with(STUB_FOOTER_MAGIC)
}

/// Computes the combined IEEE 802.3 CRC-32 over `config_json` followed by `firmware_bytes`.
fn compute_payload_crc32(config_json: &[u8], firmware_bytes: &[u8]) -> u32 {
    let state = crc32_update(0xFFFF_FFFFu32, config_json);
    let state = crc32_update(state, firmware_bytes);
    !state
}

/// Appends `config` and `firmware_bytes` with a verified 32-byte `MDROP_V1` footer onto
/// `stub_bytes`, returning the complete standalone executable buffer.
pub fn append_payload(
    stub_bytes: &[u8],
    config: &StubConfig,
    firmware_bytes: &[u8],
) -> Result<Vec<u8>> {
    if stub_bytes.is_empty() {
        return Err(MicrodropError::InvalidConfig(
            "stub binary is empty".to_string(),
        ));
    }

    if has_embedded_payload(stub_bytes) {
        return Err(MicrodropError::InvalidConfig(
            "template stub already contains an MDROP_V1 payload".to_string(),
        ));
    }

    if firmware_bytes.is_empty() {
        return Err(MicrodropError::InvalidConfig(
            "cannot embed an empty firmware payload".to_string(),
        ));
    }

    if firmware_bytes.len() as u64 > MAX_FIRMWARE_SIZE {
        return Err(MicrodropError::InvalidConfig(format!(
            "firmware payload ({} bytes) exceeds maximum limit ({MAX_FIRMWARE_SIZE} bytes)",
            firmware_bytes.len()
        )));
    }

    let config_json = serde_json::to_vec(config).map_err(|err| {
        MicrodropError::InvalidConfig(format!("failed to serialize stub config: {err}"))
    })?;

    if config_json.len() as u64 > MAX_CONFIG_SIZE {
        return Err(MicrodropError::InvalidConfig(format!(
            "stub config ({} bytes) exceeds maximum limit ({MAX_CONFIG_SIZE} bytes)",
            config_json.len()
        )));
    }

    let crc = compute_payload_crc32(&config_json, firmware_bytes);

    let mut footer = [0u8; STUB_FOOTER_SIZE];
    footer[0..8].copy_from_slice(&(config_json.len() as u64).to_le_bytes());
    footer[8..16].copy_from_slice(&(firmware_bytes.len() as u64).to_le_bytes());
    footer[16..20].copy_from_slice(&crc.to_le_bytes());
    footer[20..22].copy_from_slice(&STUB_FORMAT_VERSION.to_le_bytes());
    footer[22..24].copy_from_slice(&0u16.to_le_bytes());
    footer[24..32].copy_from_slice(STUB_FOOTER_MAGIC);

    let mut output = Vec::with_capacity(
        stub_bytes.len() + config_json.len() + firmware_bytes.len() + STUB_FOOTER_SIZE,
    );
    output.extend_from_slice(stub_bytes);
    output.extend_from_slice(&config_json);
    output.extend_from_slice(firmware_bytes);
    output.extend_from_slice(&footer);
    Ok(output)
}

/// Reads and verifies an appended `MDROP_V1` payload from any seekable reader.
///
/// Returns `Ok(None)` if the stream does not end with the `MDROP_V1` magic footer (indicating an
/// unconfigured template stub). Returns `Err` if the magic footer is present but corrupt or
/// incompatible.
pub fn read_payload_from_reader<R: Read + Seek>(reader: &mut R) -> Result<Option<EmbeddedPayload>> {
    let total_len = reader.seek(SeekFrom::End(0))?;
    if total_len < STUB_FOOTER_SIZE as u64 {
        return Ok(None);
    }

    reader.seek(SeekFrom::End(-(STUB_FOOTER_SIZE as i64)))?;
    let mut footer = [0u8; STUB_FOOTER_SIZE];
    reader.read_exact(&mut footer)?;

    if &footer[24..32] != STUB_FOOTER_MAGIC {
        return Ok(None);
    }

    let config_len = u64::from_le_bytes(footer[0..8].try_into().expect("8-byte slice"));
    let firmware_len = u64::from_le_bytes(footer[8..16].try_into().expect("8-byte slice"));
    let expected_crc = u32::from_le_bytes(footer[16..20].try_into().expect("4-byte slice"));
    let version = u16::from_le_bytes(footer[20..22].try_into().expect("2-byte slice"));
    let _flags = u16::from_le_bytes(footer[22..24].try_into().expect("2-byte slice"));

    if version != STUB_FORMAT_VERSION {
        return Err(MicrodropError::InvalidConfig(format!(
            "unsupported MDROP payload version {version} (expected {STUB_FORMAT_VERSION})"
        )));
    }

    if config_len == 0 || config_len > MAX_CONFIG_SIZE {
        return Err(MicrodropError::InvalidConfig(format!(
            "invalid embedded config length: {config_len}"
        )));
    }

    if firmware_len == 0 || firmware_len > MAX_FIRMWARE_SIZE {
        return Err(MicrodropError::InvalidConfig(format!(
            "invalid embedded firmware length: {firmware_len}"
        )));
    }

    let trailer_total = config_len
        .checked_add(firmware_len)
        .and_then(|v| v.checked_add(STUB_FOOTER_SIZE as u64))
        .ok_or_else(|| {
            MicrodropError::InvalidConfig("embedded payload length overflow".to_string())
        })?;

    if trailer_total > total_len {
        return Err(MicrodropError::InvalidConfig(format!(
            "truncated MDROP_V1 payload: trailer claims {trailer_total} bytes but file is only {total_len} bytes"
        )));
    }

    let payload_start = total_len - trailer_total;
    reader.seek(SeekFrom::Start(payload_start))?;

    let mut config_bytes = vec![0u8; config_len as usize];
    reader.read_exact(&mut config_bytes)?;

    let mut raw_firmware = vec![0u8; firmware_len as usize];
    reader.read_exact(&mut raw_firmware)?;

    let actual_crc = compute_payload_crc32(&config_bytes, &raw_firmware);
    if actual_crc != expected_crc {
        return Err(MicrodropError::InvalidConfig(format!(
            "MDROP_V1 payload CRC-32 mismatch: expected 0x{expected_crc:08X}, computed 0x{actual_crc:08X}"
        )));
    }

    let config: StubConfig = serde_json::from_slice(&config_bytes).map_err(|err| {
        MicrodropError::InvalidConfig(format!("failed to deserialize embedded stub config: {err}"))
    })?;

    Ok(Some(EmbeddedPayload {
        config,
        raw_firmware,
        payload_crc32: actual_crc,
    }))
}

/// Reads and verifies an appended `MDROP_V1` payload from a binary file on disk.
pub fn read_payload_from_path(path: impl AsRef<Path>) -> Result<Option<EmbeddedPayload>> {
    let mut file = File::open(path)?;
    read_payload_from_reader(&mut file)
}

/// Reads and verifies an appended `MDROP_V1` payload from the currently running executable.
pub fn read_payload_from_current_exe() -> Result<Option<EmbeddedPayload>> {
    let exe_path = std::env::current_exe()?;
    read_payload_from_path(exe_path)
}

/// Searches standard local locations for a template `microdrop-stub` binary matching `target`.
///
/// Lookup order:
/// 1. `explicit_stub` if provided.
/// 2. `$MICRODROP_STUB_DIR/<stub_filename>` if the environment variable is set.
/// 3. Same directory as the current executable (`<stub_filename>`, and for the host OS also
///    `microdrop-stub` / `microdrop-stub.exe` produced by `cargo build`).
pub fn find_stub_binary(target: StubTarget, explicit_stub: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit_stub {
        if path.is_file() {
            return Ok(path.to_path_buf());
        }
        return Err(MicrodropError::DeviceNotFound(format!(
            "specified stub binary not found at '{}'",
            path.display()
        )));
    }

    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Ok(stub_dir) = std::env::var("MICRODROP_STUB_DIR") {
        candidates.push(PathBuf::from(&stub_dir).join(target.stub_filename()));
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            candidates.push(exe_dir.join(target.stub_filename()));
            if target.is_current_host() {
                candidates.push(exe_dir.join(format!("microdrop-stub{}", target.exe_extension())));
            }
        }
    }

    for candidate in &candidates {
        if candidate.is_file() {
            return Ok(candidate.clone());
        }
    }

    let searched = candidates
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    Err(MicrodropError::DeviceNotFound(format!(
        "could not locate stub binary for {target} (searched: {searched}). Pass --stub <PATH> or set MICRODROP_STUB_DIR."
    )))
}

/// Exports a standalone 1-click flasher executable by validating `firmware_path` and appending its
/// bytes + configuration trailer onto `stub_path`, writing the result to `output_path`.
pub fn export_standalone_flasher(
    stub_path: impl AsRef<Path>,
    firmware_path: impl AsRef<Path>,
    config: Option<StubConfig>,
    output_path: impl AsRef<Path>,
    target: StubTarget,
) -> Result<ExportReport> {
    let stub_bytes = fs::read(stub_path.as_ref())?;
    let firmware_path = firmware_path.as_ref();
    let firmware_bytes = fs::read(firmware_path)?;

    let config = match config {
        Some(cfg) => cfg,
        None => {
            let format = detect_format(Some(firmware_path), &firmware_bytes).ok_or_else(|| {
                MicrodropError::UnsupportedFormat(
                    firmware_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("unknown")
                        .to_string(),
                )
            })?;
            let filename = firmware_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("firmware")
                .to_string();
            let app_name = firmware_path
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or("MicroDrop Firmware")
                .to_string();
            StubConfig::new(app_name, filename, format)
        }
    };

    // Validate that the firmware parses cleanly before generating a distributable binary.
    let parse_opts = ParseOptions {
        base_address: config.base_address,
        format: Some(config.firmware_format),
        coalesce_adjacent: true,
    };
    let parsed = parse_firmware_bytes(&firmware_bytes, config.firmware_format, &parse_opts)?;
    if parsed.is_empty() {
        return Err(MicrodropError::InvalidConfig(
            "firmware image contains no loadable bytes".to_string(),
        ));
    }

    let combined = append_payload(&stub_bytes, &config, &firmware_bytes)?;
    let crc = u32::from_le_bytes(
        combined[combined.len() - 16..combined.len() - 12]
            .try_into()
            .expect("4-byte crc slice"),
    );

    let output_path = output_path.as_ref();
    if let Some(parent) = output_path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    fs::write(output_path, &combined)?;

    #[cfg(unix)]
    if matches!(target, StubTarget::LinuxX64 | StubTarget::MacosUniversal) {
        use std::os::unix::fs::PermissionsExt;
        let perms = fs::Permissions::from_mode(0o755);
        fs::set_permissions(output_path, perms)?;
    }

    Ok(ExportReport {
        output_path: output_path.to_path_buf(),
        target,
        total_bytes: combined.len(),
        firmware_bytes: firmware_bytes.len(),
        payload_crc32: crc,
    })
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn append_and_read_payload_roundtrip() {
        let fake_stub = b"\x7fELF__FAKE_STUB_BINARY_BYTES__1234567890";
        let hex_fw = b":04000000DEADBEEFC4\n:00000001FF\n";
        let mut config = StubConfig::new("Blink", "blink.hex", FirmwareFormat::IntelHex);
        config.target_family = TargetFamily::Avr;
        config.target_chip = Some("ATmega328P".to_string());
        config.baud_rate = Some(115_200);

        let bundled = append_payload(fake_stub, &config, hex_fw).unwrap();
        assert!(has_embedded_payload(&bundled));

        // Double-appending onto an already bundled stub must fail.
        assert!(matches!(
            append_payload(&bundled, &config, hex_fw),
            Err(MicrodropError::InvalidConfig(_))
        ));

        let mut cursor = Cursor::new(&bundled);
        let extracted = read_payload_from_reader(&mut cursor)
            .unwrap()
            .expect("payload should be present");

        assert_eq!(extracted.config, config);
        assert_eq!(extracted.raw_firmware, hex_fw);

        let image = extracted.parse_image().unwrap();
        assert_eq!(image.segments().len(), 1);
        assert_eq!(image.segments()[0].data, vec![0xDE, 0xAD, 0xBE, 0xEF]);
    }

    #[test]
    fn clean_stub_without_footer_returns_none() {
        let fake_stub = b"PLAIN_EXECUTABLE_WITHOUT_FOOTER_MAGIC_1234567890";
        let mut cursor = Cursor::new(fake_stub);
        assert_eq!(read_payload_from_reader(&mut cursor).unwrap(), None);
    }

    #[test]
    fn corrupted_payload_triggers_crc_error() {
        let fake_stub = b"STUB_HEADER_BYTES";
        let fw = b"\x01\x02\x03\x04";
        let config = StubConfig::new("App", "app.bin", FirmwareFormat::RawBinary);

        let mut bundled = append_payload(fake_stub, &config, fw).unwrap();
        // Flip a bit inside the embedded firmware payload.
        let fw_byte_idx = bundled.len() - STUB_FOOTER_SIZE - 1;
        bundled[fw_byte_idx] ^= 0x01;

        let mut cursor = Cursor::new(&bundled);
        let err = read_payload_from_reader(&mut cursor).unwrap_err();
        assert!(matches!(err, MicrodropError::InvalidConfig(msg) if msg.contains("CRC-32")));
    }

    #[test]
    fn unsupported_version_in_footer_is_rejected() {
        let fake_stub = b"STUB";
        let fw = b"\xAA\xBB";
        let config = StubConfig::new("App", "app.bin", FirmwareFormat::RawBinary);

        let mut bundled = append_payload(fake_stub, &config, fw).unwrap();
        // Overwrite version (bytes -12..-10) with version 99.
        let ver_idx = bundled.len() - 12;
        bundled[ver_idx..ver_idx + 2].copy_from_slice(&99u16.to_le_bytes());

        let mut cursor = Cursor::new(&bundled);
        let err = read_payload_from_reader(&mut cursor).unwrap_err();
        assert!(matches!(err, MicrodropError::InvalidConfig(msg) if msg.contains("version 99")));
    }
}
