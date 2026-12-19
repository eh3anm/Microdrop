//! Core microcontroller flashing traits, target descriptors, and progress reporting.

use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::firmware::FirmwareImage;

/// High-level microcontroller architecture family.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TargetFamily {
    /// Microchip/Atmel AVR (e.g., ATmega328P, Arduino Uno/Nano).
    Avr,
    /// STMicroelectronics STM32 ARM Cortex-M series.
    Stm32,
    /// Espressif ESP32 series.
    Esp32,
    /// Raspberry Pi RP2040 / RP2350 series.
    Rp2040,
    /// Unclassified or user-defined target family.
    Generic,
}

impl fmt::Display for TargetFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Avr => write!(f, "AVR"),
            Self::Stm32 => write!(f, "STM32"),
            Self::Esp32 => write!(f, "ESP32"),
            Self::Rp2040 => write!(f, "RP2040"),
            Self::Generic => write!(f, "Generic"),
        }
    }
}

/// Hardware characteristics discovered from a connected target microcontroller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetDevice {
    /// Target MCU family.
    pub family: TargetFamily,
    /// Target part name (e.g., `"ATmega328P"`, `"STM32F103C8"`).
    pub name: String,
    /// Total flash capacity in bytes, if known.
    pub flash_size: Option<u64>,
    /// Native flash programming page size in bytes, if known.
    pub page_size: Option<usize>,
    /// Raw device signature / JEDEC ID / chip ID bytes, if queried.
    pub signature: Option<Vec<u8>>,
}

impl TargetDevice {
    /// Creates a minimal [`TargetDevice`] descriptor.
    pub fn new(family: TargetFamily, name: impl Into<String>) -> Self {
        Self {
            family,
            name: name.into(),
            flash_size: None,
            page_size: None,
            signature: None,
        }
    }
}

/// Current lifecycle phase of a flashing workflow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlashStage {
    /// Establishing communication and synchronizing with the target/bootloader.
    Connecting,
    /// Erasing target flash memory.
    Erasing,
    /// Programming firmware pages into target flash memory.
    Writing,
    /// Reading back flash memory and verifying against the source firmware image.
    Verifying,
    /// Resetting the microcontroller to start executing the new firmware.
    Resetting,
    /// Flashing completed successfully.
    Complete,
}

impl fmt::Display for FlashStage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connecting => write!(f, "Connecting"),
            Self::Erasing => write!(f, "Erasing"),
            Self::Writing => write!(f, "Writing"),
            Self::Verifying => write!(f, "Verifying"),
            Self::Resetting => write!(f, "Resetting"),
            Self::Complete => write!(f, "Complete"),
        }
    }
}

/// Progress snapshot emitted during [`Flasher::flash`] and [`Flasher::verify`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashProgress {
    /// Active flashing stage.
    pub stage: FlashStage,
    /// Number of bytes processed so far in the current stage.
    pub bytes_processed: usize,
    /// Total number of bytes expected in the current stage.
    pub total_bytes: usize,
    /// Optional status message for CLI/GUI logs.
    pub message: Option<String>,
}

impl FlashProgress {
    /// Creates a new progress update.
    pub fn new(
        stage: FlashStage,
        bytes_processed: usize,
        total_bytes: usize,
        message: Option<String>,
    ) -> Self {
        Self {
            stage,
            bytes_processed,
            total_bytes,
            message,
        }
    }

    /// Returns completion ratio in `0.0..=1.0`.
    pub fn fraction(&self) -> f32 {
        if self.total_bytes == 0 {
            if matches!(self.stage, FlashStage::Complete) {
                1.0
            } else {
                0.0
            }
        } else {
            (self.bytes_processed as f32 / self.total_bytes as f32).clamp(0.0, 1.0)
        }
    }
}

/// Options controlling how a [`Flasher`] programs a [`FirmwareImage`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FlashOptions {
    /// Read back and verify written flash contents against the source image.
    pub verify: bool,
    /// Erase target flash before programming.
    pub erase_before_write: bool,
    /// Reset the target microcontroller after flashing completes.
    pub reset_after_flash: bool,
    /// Optional page size override in bytes.
    pub page_size: Option<usize>,
    /// Optional base address override for raw binary images.
    pub base_address: Option<u64>,
}

impl Default for FlashOptions {
    fn default() -> Self {
        Self {
            verify: true,
            erase_before_write: true,
            reset_after_flash: true,
            page_size: None,
            base_address: None,
        }
    }
}

/// Summary returned after a successful flash operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashReport {
    /// Target device that was flashed.
    pub target: TargetDevice,
    /// Total firmware payload bytes programmed.
    pub bytes_written: usize,
    /// Whether read-back verification was executed and passed.
    pub verified: bool,
    /// Elapsed wall-clock duration of the flash operation.
    pub duration: Duration,
}

/// Progress callback signature accepted by [`Flasher`] methods.
pub type ProgressCallback<'a, 'b> = &'a mut (dyn FnMut(&FlashProgress) + 'b);

/// Common interface implemented by all microcontroller flashing backends (e.g., STK500, SWD).
pub trait Flasher: Send {
    /// Returns the name of the flashing protocol implemented by this backend.
    fn protocol_name(&self) -> &'static str;

    /// Connects to and identifies the target microcontroller.
    fn probe(&mut self) -> Result<TargetDevice>;

    /// Erases flash memory on the target microcontroller.
    fn erase(&mut self) -> Result<()>;

    /// Programs `image` onto the target microcontroller according to `options`.
    fn flash(
        &mut self,
        image: &FirmwareImage,
        options: &FlashOptions,
        progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<FlashReport>;

    /// Reads back target flash memory and verifies every byte against `image`.
    fn verify(
        &mut self,
        image: &FirmwareImage,
        progress: Option<ProgressCallback<'_, '_>>,
    ) -> Result<()>;

    /// Resets the target microcontroller so newly flashed firmware begins executing.
    fn reset(&mut self) -> Result<()>;
}
