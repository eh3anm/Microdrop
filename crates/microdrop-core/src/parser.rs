//! Firmware parsers for Intel HEX (`.hex`), raw binary (`.bin`), and ELF (`.elf`) images.

use std::fs;
use std::path::Path;

use goblin::elf::{program_header::PT_LOAD, Elf};
use ihex::{Reader as IHexReader, Record};

use crate::error::{MicrodropError, Result};
use crate::firmware::{FirmwareFormat, FirmwareImage, MemorySegment};

/// Options controlling firmware file and byte-buffer parsing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseOptions {
    /// Base target address applied to raw binary (`.bin`) images.
    pub base_address: u64,
    /// Explicit format override; when `None`, format is inferred from extension or file contents.
    pub format: Option<FirmwareFormat>,
    /// Merge directly adjacent memory segments into larger contiguous blocks after parsing.
    pub coalesce_adjacent: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            base_address: 0,
            format: None,
            coalesce_adjacent: true,
        }
    }
}

/// Detects the firmware format from a file extension first, falling back to content sniffing.
pub fn detect_format(path: Option<&Path>, bytes: &[u8]) -> Option<FirmwareFormat> {
    if let Some(ext_format) = path
        .and_then(Path::extension)
        .and_then(|ext| ext.to_str())
        .and_then(FirmwareFormat::from_extension)
    {
        return Some(ext_format);
    }

    if bytes.starts_with(b"\x7fELF") {
        return Some(FirmwareFormat::Elf);
    }

    if let Ok(text) = std::str::from_utf8(bytes) {
        if let Some(first_non_ws) = text.lines().map(str::trim).find(|line| !line.is_empty()) {
            if first_non_ws.starts_with(':') {
                return Some(FirmwareFormat::IntelHex);
            }
        }
    }

    None
}

/// Loads and parses a firmware file from disk using [`ParseOptions`].
pub fn load_firmware_file(path: impl AsRef<Path>, options: &ParseOptions) -> Result<FirmwareImage> {
    let path = path.as_ref();
    let bytes = fs::read(path)?;

    let format = options
        .format
        .or_else(|| detect_format(Some(path), &bytes))
        .ok_or_else(|| {
            MicrodropError::UnsupportedFormat(
                path.extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("unknown")
                    .to_string(),
            )
        })?;

    parse_firmware_bytes(&bytes, format, options)
}

/// Parses an in-memory firmware byte slice according to `format` and `options`.
pub fn parse_firmware_bytes(
    bytes: &[u8],
    format: FirmwareFormat,
    options: &ParseOptions,
) -> Result<FirmwareImage> {
    match format {
        FirmwareFormat::IntelHex => {
            let text = std::str::from_utf8(bytes).map_err(|err| MicrodropError::FirmwareParse {
                format: FirmwareFormat::IntelHex.to_string(),
                message: format!("file is not valid UTF-8: {err}"),
            })?;
            parse_intel_hex(text, options.coalesce_adjacent)
        }
        FirmwareFormat::RawBinary => parse_raw_binary(bytes, options.base_address),
        FirmwareFormat::Elf => parse_elf(bytes, options.coalesce_adjacent),
    }
}

/// Parses an Intel HEX (`.hex`) string into a [`FirmwareImage`].
///
/// Supports standard 16-bit data records, extended segment addresses (`02`), extended linear
/// addresses (`04`, e.g., STM32 `0x0800_0000`), start segment/linear entry points (`03`/`05`),
/// and verifies record checksums and EOF termination.
pub fn parse_intel_hex(input: &str, coalesce_adjacent: bool) -> Result<FirmwareImage> {
    let mut image = FirmwareImage::new(FirmwareFormat::IntelHex);
    let mut upper_base: u64 = 0;
    let mut saw_eof = false;

    let reader = IHexReader::new_with_options(
        input,
        ihex::ReaderOptions {
            stop_after_first_error: true,
            stop_after_eof: true,
        },
    );

    for (line_idx, record_result) in reader.enumerate() {
        let record = record_result.map_err(|err| MicrodropError::FirmwareParse {
            format: FirmwareFormat::IntelHex.to_string(),
            message: format!("record {}: {err}", line_idx + 1),
        })?;

        match record {
            Record::Data { offset, value } => {
                let address = upper_base.checked_add(u64::from(offset)).ok_or(
                    MicrodropError::AddressOutOfBounds {
                        address: upper_base,
                        length: value.len(),
                    },
                )?;
                image.add_segment(MemorySegment::new(address, value))?;
            }
            Record::ExtendedSegmentAddress(segment) => {
                upper_base = u64::from(segment) << 4;
            }
            Record::ExtendedLinearAddress(upper) => {
                upper_base = u64::from(upper) << 16;
            }
            Record::StartSegmentAddress { cs, ip } => {
                let entry = (u64::from(cs) << 4) + u64::from(ip);
                image.set_entry_point(Some(entry));
            }
            Record::StartLinearAddress(addr) => {
                image.set_entry_point(Some(u64::from(addr)));
            }
            Record::EndOfFile => {
                saw_eof = true;
                break;
            }
        }
    }

    if !saw_eof {
        return Err(MicrodropError::FirmwareParse {
            format: FirmwareFormat::IntelHex.to_string(),
            message: "missing End-Of-File (01) record".to_string(),
        });
    }

    if coalesce_adjacent {
        image.coalesce_adjacent();
    }

    Ok(image)
}

/// Parses a raw flat binary buffer (`.bin`) placed at `base_address`.
pub fn parse_raw_binary(bytes: &[u8], base_address: u64) -> Result<FirmwareImage> {
    if base_address.checked_add(bytes.len() as u64).is_none() {
        return Err(MicrodropError::AddressOutOfBounds {
            address: base_address,
            length: bytes.len(),
        });
    }

    Ok(FirmwareImage::from_raw_bytes(base_address, bytes.to_vec()))
}

/// Parses a 32-bit or 64-bit ELF (`.elf`) executable by extracting all loadable (`PT_LOAD`)
/// program segments using their physical load memory address (`p_paddr`).
pub fn parse_elf(bytes: &[u8], coalesce_adjacent: bool) -> Result<FirmwareImage> {
    let elf = Elf::parse(bytes).map_err(|err| MicrodropError::FirmwareParse {
        format: FirmwareFormat::Elf.to_string(),
        message: err.to_string(),
    })?;

    let mut image = FirmwareImage::new(FirmwareFormat::Elf);
    image.set_entry_point(Some(elf.entry));

    for ph in &elf.program_headers {
        if ph.p_type != PT_LOAD || ph.p_filesz == 0 {
            continue;
        }

        let offset = usize::try_from(ph.p_offset).map_err(|_| MicrodropError::FirmwareParse {
            format: FirmwareFormat::Elf.to_string(),
            message: format!("invalid program header file offset {}", ph.p_offset),
        })?;
        let size = usize::try_from(ph.p_filesz).map_err(|_| MicrodropError::FirmwareParse {
            format: FirmwareFormat::Elf.to_string(),
            message: format!("invalid program header file size {}", ph.p_filesz),
        })?;

        let end = offset
            .checked_add(size)
            .ok_or_else(|| MicrodropError::FirmwareParse {
                format: FirmwareFormat::Elf.to_string(),
                message: "program header file range overflow".to_string(),
            })?;

        let data = bytes
            .get(offset..end)
            .ok_or_else(|| MicrodropError::FirmwareParse {
                format: FirmwareFormat::Elf.to_string(),
                message: format!(
                    "program header slice {offset}..{end} exceeds file size {}",
                    bytes.len()
                ),
            })?;

        image.add_segment(MemorySegment::new(ph.p_paddr, data.to_vec()))?;
    }

    if coalesce_adjacent {
        image.coalesce_adjacent();
    }

    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_intel_hex_with_extended_linear_address_and_coalesces() {
        let hex = ihex::create_object_file_representation(&[
            Record::ExtendedLinearAddress(0x0800),
            Record::Data {
                offset: 0x0000,
                value: vec![0x00, 0x50, 0x00, 0x20],
            },
            Record::Data {
                offset: 0x0004,
                value: vec![0xAD, 0x01, 0x00, 0x08],
            },
            Record::Data {
                offset: 0x0100,
                value: vec![0xDE, 0xAD],
            },
            Record::StartLinearAddress(0x0800_01AD),
            Record::EndOfFile,
        ])
        .unwrap();

        let image = parse_intel_hex(&hex, true).unwrap();
        assert_eq!(image.format(), FirmwareFormat::IntelHex);
        assert_eq!(image.entry_point(), Some(0x0800_01AD));
        assert_eq!(image.segments().len(), 2);
        assert_eq!(image.segments()[0].address, 0x0800_0000);
        assert_eq!(
            image.segments()[0].data,
            vec![0x00, 0x50, 0x00, 0x20, 0xAD, 0x01, 0x00, 0x08]
        );
        assert_eq!(image.segments()[1].address, 0x0800_0100);
        assert_eq!(image.segments()[1].data, vec![0xDE, 0xAD]);
    }

    #[test]
    fn rejects_corrupted_intel_hex_checksum_and_missing_eof() {
        // Bad checksum (last byte should be FF, changed to 00)
        let bad_checksum = ":0000000100\n";
        assert!(matches!(
            parse_intel_hex(bad_checksum, true),
            Err(MicrodropError::FirmwareParse { .. })
        ));

        // Valid data record, missing EOF record
        let no_eof = ":02000000AABB87\n";
        assert!(matches!(
            parse_intel_hex(no_eof, true),
            Err(MicrodropError::FirmwareParse { .. })
        ));
    }

    #[test]
    fn parses_raw_binary_with_custom_base_address() {
        let opts = ParseOptions {
            base_address: 0x0800_0000,
            format: Some(FirmwareFormat::RawBinary),
            coalesce_adjacent: true,
        };
        let image =
            parse_firmware_bytes(&[0x11, 0x22, 0x33], FirmwareFormat::RawBinary, &opts).unwrap();
        assert_eq!(image.format(), FirmwareFormat::RawBinary);
        assert_eq!(image.segments().len(), 1);
        assert_eq!(image.segments()[0].address, 0x0800_0000);
        assert_eq!(image.segments()[0].data, vec![0x11, 0x22, 0x33]);
    }

    #[test]
    fn parses_minimal_32bit_little_endian_elf() {
        // Construct a minimal valid ELF32 little-endian executable with 1 PT_LOAD segment
        // loaded at physical address 0x0800_0000 containing [0xAA, 0xBB, 0xCC, 0xDD].
        let mut elf = vec![0u8; 52 + 32 + 4];
        // e_ident: magic, ELFCLASS32(1), ELFDATA2LSB(1), EV_CURRENT(1)
        elf[0..4].copy_from_slice(b"\x7fELF");
        elf[4] = 1;
        elf[5] = 1;
        elf[6] = 1;
        // e_type = ET_EXEC (2), e_machine = EM_ARM (40), e_version = 1
        elf[16..18].copy_from_slice(&2u16.to_le_bytes());
        elf[18..20].copy_from_slice(&40u16.to_le_bytes());
        elf[20..24].copy_from_slice(&1u32.to_le_bytes());
        // e_entry = 0x0800_0001
        elf[24..28].copy_from_slice(&0x0800_0001u32.to_le_bytes());
        // e_phoff = 52
        elf[28..32].copy_from_slice(&52u32.to_le_bytes());
        // e_ehsize = 52, e_phentsize = 32, e_phnum = 1
        elf[40..42].copy_from_slice(&52u16.to_le_bytes());
        elf[42..44].copy_from_slice(&32u16.to_le_bytes());
        elf[44..46].copy_from_slice(&1u16.to_le_bytes());

        // Program header at offset 52:
        let ph = 52;
        // p_type = PT_LOAD (1)
        elf[ph..ph + 4].copy_from_slice(&1u32.to_le_bytes());
        // p_offset = 84
        elf[ph + 4..ph + 8].copy_from_slice(&84u32.to_le_bytes());
        // p_vaddr = 0x2000_0000 (SRAM), p_paddr = 0x0800_0000 (Flash LMA)
        elf[ph + 8..ph + 12].copy_from_slice(&0x2000_0000u32.to_le_bytes());
        elf[ph + 12..ph + 16].copy_from_slice(&0x0800_0000u32.to_le_bytes());
        // p_filesz = 4, p_memsz = 4
        elf[ph + 16..ph + 20].copy_from_slice(&4u32.to_le_bytes());
        elf[ph + 20..ph + 24].copy_from_slice(&4u32.to_le_bytes());

        // Segment payload at offset 84:
        elf[84..88].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);

        assert_eq!(detect_format(None, &elf), Some(FirmwareFormat::Elf));
        let image = parse_elf(&elf, true).unwrap();
        assert_eq!(image.format(), FirmwareFormat::Elf);
        assert_eq!(image.entry_point(), Some(0x0800_0001));
        assert_eq!(image.segments().len(), 1);
        assert_eq!(image.segments()[0].address, 0x0800_0000);
        assert_eq!(image.segments()[0].data, vec![0xAA, 0xBB, 0xCC, 0xDD]);
    }

    #[test]
    fn content_sniffing_detects_intel_hex() {
        let hex = b":00000001FF\n";
        assert_eq!(detect_format(None, hex), Some(FirmwareFormat::IntelHex));
    }
}
