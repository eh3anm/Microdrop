//! Firmware image data structures and memory segment utilities.

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::error::{MicrodropError, Result};

/// Supported firmware container formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FirmwareFormat {
    /// Intel HEX (`.hex`, `.ihex`).
    IntelHex,
    /// Raw flat binary (`.bin`).
    RawBinary,
    /// Executable and Linkable Format (`.elf`, `.axf`).
    Elf,
}

impl FirmwareFormat {
    /// Infers a [`FirmwareFormat`] from a file extension (case-insensitive, with or without leading dot).
    pub fn from_extension(ext: &str) -> Option<Self> {
        match ext.trim_start_matches('.').to_ascii_lowercase().as_str() {
            "hex" | "ihex" | "ihx" => Some(Self::IntelHex),
            "bin" => Some(Self::RawBinary),
            "elf" | "axf" => Some(Self::Elf),
            _ => None,
        }
    }
}

impl fmt::Display for FirmwareFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IntelHex => write!(f, "Intel HEX"),
            Self::RawBinary => write!(f, "Raw Binary"),
            Self::Elf => write!(f, "ELF"),
        }
    }
}

/// A contiguous block of firmware bytes placed at a specific target memory address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySegment {
    /// Base address in the target microcontroller's address space.
    pub address: u64,
    /// Raw payload bytes for this segment.
    pub data: Vec<u8>,
}

impl MemorySegment {
    /// Creates a new memory segment at `address` with `data`.
    pub fn new(address: u64, data: Vec<u8>) -> Self {
        Self { address, data }
    }

    /// Returns the number of bytes in this segment.
    pub fn len(&self) -> usize {
        self.data.len()
    }

    /// Returns `true` if this segment contains no bytes.
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// Returns the exclusive end address (`address + data.len()`), or `None` on overflow.
    pub fn end_address(&self) -> Option<u64> {
        self.address.checked_add(self.data.len() as u64)
    }

    /// Returns `true` if this segment shares at least one address with `other`.
    pub fn overlaps(&self, other: &Self) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        let Some(self_end) = self.end_address() else {
            return true;
        };
        let Some(other_end) = other.end_address() else {
            return true;
        };
        self.address < other_end && other.address < self_end
    }

    /// Iterates over fixed-size `(address, slice)` chunks suitable for page-based flashing.
    ///
    /// # Panics
    /// Panics if `chunk_size == 0`.
    pub fn chunks_with_address(&self, chunk_size: usize) -> impl Iterator<Item = (u64, &[u8])> {
        assert!(chunk_size > 0, "chunk_size must be greater than zero");
        self.data
            .chunks(chunk_size)
            .enumerate()
            .map(move |(idx, chunk)| {
                let offset = (idx * chunk_size) as u64;
                (self.address + offset, chunk)
            })
    }
}

/// Parsed, target-independent representation of a microcontroller firmware image.
///
/// Segments are stored sorted by ascending start address and guaranteed to be non-overlapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirmwareImage {
    format: FirmwareFormat,
    segments: Vec<MemorySegment>,
    entry_point: Option<u64>,
}

impl FirmwareImage {
    /// Creates an empty firmware image with the given source format.
    pub fn new(format: FirmwareFormat) -> Self {
        Self {
            format,
            segments: Vec::new(),
            entry_point: None,
        }
    }

    /// Constructs a single-segment [`FirmwareFormat::RawBinary`] image at `base_address`.
    pub fn from_raw_bytes(base_address: u64, data: Vec<u8>) -> Self {
        let mut image = Self::new(FirmwareFormat::RawBinary);
        if !data.is_empty() {
            image.segments.push(MemorySegment::new(base_address, data));
        }
        image
    }

    /// Adds a non-overlapping memory segment, maintaining ascending address order.
    ///
    /// Empty segments are ignored.
    pub fn add_segment(&mut self, segment: MemorySegment) -> Result<()> {
        if segment.is_empty() {
            return Ok(());
        }

        if segment.end_address().is_none() {
            return Err(MicrodropError::AddressOutOfBounds {
                address: segment.address,
                length: segment.len(),
            });
        }

        for existing in &self.segments {
            if existing.overlaps(&segment) {
                return Err(MicrodropError::AddressOutOfBounds {
                    address: segment.address,
                    length: segment.len(),
                });
            }
        }

        let insert_idx = self
            .segments
            .partition_point(|existing| existing.address < segment.address);
        self.segments.insert(insert_idx, segment);
        Ok(())
    }

    /// Merges directly adjacent segments (`prev.end_address() == next.address`) into larger
    /// contiguous blocks to minimize flash programming overhead.
    pub fn coalesce_adjacent(&mut self) {
        if self.segments.len() < 2 {
            return;
        }

        let mut merged: Vec<MemorySegment> = Vec::with_capacity(self.segments.len());
        for segment in self.segments.drain(..) {
            if let Some(last) = merged.last_mut() {
                if last.end_address() == Some(segment.address) {
                    last.data.extend_from_slice(&segment.data);
                    continue;
                }
            }
            merged.push(segment);
        }
        self.segments = merged;
    }

    /// Returns the source format of this firmware image.
    pub fn format(&self) -> FirmwareFormat {
        self.format
    }

    /// Returns all non-overlapping memory segments in ascending address order.
    pub fn segments(&self) -> &[MemorySegment] {
        &self.segments
    }

    /// Returns the optional execution entry point (e.g., from Intel HEX or ELF headers).
    pub fn entry_point(&self) -> Option<u64> {
        self.entry_point
    }

    /// Sets the execution entry point address.
    pub fn set_entry_point(&mut self, entry_point: Option<u64>) {
        self.entry_point = entry_point;
    }

    /// Returns the sum of byte lengths across all segments.
    pub fn total_bytes(&self) -> usize {
        self.segments.iter().map(MemorySegment::len).sum()
    }

    /// Returns `true` if the image contains no payload bytes.
    pub fn is_empty(&self) -> bool {
        self.total_bytes() == 0
    }

    /// Returns the overall `(start_address, end_address_exclusive)` span across all segments.
    pub fn address_range(&self) -> Option<(u64, u64)> {
        let first = self.segments.first()?;
        let last = self.segments.last()?;
        let end = last.end_address()?;
        Some((first.address, end))
    }

    /// Flattens all segments into a single contiguous byte buffer starting at the lowest segment
    /// address, filling any gaps between segments with `fill_byte` (typically `0xFF` for erased
    /// flash).
    pub fn flatten(&self, fill_byte: u8) -> Result<(u64, Vec<u8>)> {
        let Some((start, end)) = self.address_range() else {
            return Ok((0, Vec::new()));
        };

        let span = end
            .checked_sub(start)
            .ok_or(MicrodropError::AddressOutOfBounds {
                address: start,
                length: 0,
            })?;
        let total_len = usize::try_from(span).map_err(|_| MicrodropError::AddressOutOfBounds {
            address: start,
            length: usize::MAX,
        })?;

        let mut buffer = vec![fill_byte; total_len];
        for segment in &self.segments {
            let offset = (segment.address - start) as usize;
            buffer[offset..offset + segment.data.len()].copy_from_slice(&segment.data);
        }

        Ok((start, buffer))
    }

    /// Computes a deterministic IEEE 802.3 CRC-32 digest over all segments (including each
    /// segment's little-endian address, length, and payload bytes).
    pub fn crc32(&self) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for segment in &self.segments {
            crc = crc32_update(crc, &segment.address.to_le_bytes());
            crc = crc32_update(crc, &(segment.data.len() as u64).to_le_bytes());
            crc = crc32_update(crc, &segment.data);
        }
        !crc
    }
}

/// Computes the standard IEEE 802.3 CRC-32 checksum of `bytes`.
pub fn crc32_bytes(bytes: &[u8]) -> u32 {
    !crc32_update(0xFFFF_FFFFu32, bytes)
}

/// Updates an inverted IEEE 802.3 CRC-32 state with `bytes`.
pub(crate) fn crc32_update(mut crc: u32, bytes: &[u8]) -> u32 {
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_detection_handles_case_and_leading_dot() {
        assert_eq!(
            FirmwareFormat::from_extension(".HEX"),
            Some(FirmwareFormat::IntelHex)
        );
        assert_eq!(
            FirmwareFormat::from_extension("bin"),
            Some(FirmwareFormat::RawBinary)
        );
        assert_eq!(
            FirmwareFormat::from_extension("elf"),
            Some(FirmwareFormat::Elf)
        );
        assert_eq!(FirmwareFormat::from_extension("txt"), None);
    }

    #[test]
    fn add_segment_keeps_order_and_rejects_overlap() {
        let mut image = FirmwareImage::new(FirmwareFormat::IntelHex);
        image
            .add_segment(MemorySegment::new(0x0800_0100, vec![0xAA, 0xBB]))
            .unwrap();
        image
            .add_segment(MemorySegment::new(0x0800_0000, vec![0x01, 0x02, 0x03]))
            .unwrap();

        assert_eq!(image.segments().len(), 2);
        assert_eq!(image.segments()[0].address, 0x0800_0000);
        assert_eq!(image.segments()[1].address, 0x0800_0100);
        assert_eq!(image.total_bytes(), 5);
        assert_eq!(image.address_range(), Some((0x0800_0000, 0x0800_0102)));

        let overlap = image.add_segment(MemorySegment::new(0x0800_0002, vec![0xFF]));
        assert!(matches!(
            overlap,
            Err(MicrodropError::AddressOutOfBounds { .. })
        ));
    }

    #[test]
    fn coalesce_adjacent_and_flatten_fill_gaps() {
        let mut image = FirmwareImage::new(FirmwareFormat::IntelHex);
        image
            .add_segment(MemorySegment::new(0x1000, vec![1, 2]))
            .unwrap();
        image
            .add_segment(MemorySegment::new(0x1002, vec![3, 4]))
            .unwrap();
        image
            .add_segment(MemorySegment::new(0x1006, vec![5]))
            .unwrap();

        image.coalesce_adjacent();
        assert_eq!(image.segments().len(), 2);
        assert_eq!(image.segments()[0].data, vec![1, 2, 3, 4]);

        let (base, flat) = image.flatten(0xFF).unwrap();
        assert_eq!(base, 0x1000);
        assert_eq!(flat, vec![1, 2, 3, 4, 0xFF, 0xFF, 5]);
    }

    #[test]
    fn chunk_iteration_produces_aligned_addresses() {
        let seg = MemorySegment::new(0x2000, vec![0, 1, 2, 3, 4]);
        let chunks: Vec<(u64, &[u8])> = seg.chunks_with_address(2).collect();
        assert_eq!(
            chunks,
            vec![
                (0x2000, &[0u8, 1][..]),
                (0x2002, &[2u8, 3][..]),
                (0x2004, &[4u8][..]),
            ]
        );
    }

    #[test]
    fn crc32_changes_when_payload_or_address_changes() {
        let a = FirmwareImage::from_raw_bytes(0x0000, vec![0xDE, 0xAD, 0xBE, 0xEF]);
        let b = FirmwareImage::from_raw_bytes(0x0000, vec![0xDE, 0xAD, 0xBE, 0xEE]);
        let c = FirmwareImage::from_raw_bytes(0x0004, vec![0xDE, 0xAD, 0xBE, 0xEF]);

        assert_ne!(a.crc32(), b.crc32());
        assert_ne!(a.crc32(), c.crc32());
    }
}
