<p align="center">
  <img src="assets/icon.png" alt="MicroDrop Logo" width="128" height="128" />
</p>

<h1 align="center">MicroDrop</h1>

<p align="center">
  <strong>Just drop your firmware on any MCU.</strong>
</p>

<p align="center">
  <a href="https://github.com/eh3anm/Microdrop/actions/workflows/ci.yml"><img src="https://github.com/eh3anm/Microdrop/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
  <a href="https://github.com/eh3anm/Microdrop/actions/workflows/release.yml"><img src="https://github.com/eh3anm/Microdrop/actions/workflows/release.yml/badge.svg" alt="Release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/License-MIT-blue.svg" alt="License: MIT" /></a>
</p>

MicroDrop is an open-source, cross-platform, all-in-one microcontroller flashing tool written in Rust. It combines fast CLI workflows, a lightweight native desktop GUI (`egui`), automatic cable/probe detection, and a **1-click standalone flasher exporter** (`MDROP_V1`) so end-users can update device firmware without installing drivers, toolchains, or MicroDrop itself.

---

## Key Features

- **Multi-format firmware parsing**: Native support for Intel HEX (`.hex`/`.ihex`), flat binary (`.bin` with configurable base address), and 32/64-bit ELF (`.elf`, extracting `PT_LOAD` physical load addresses) with extension + content sniffing.
- **Hardware auto-detection**: Enumerates USB-to-TTL serial adapters (`serialport` — Arduino, CH340, CP210x, FTDI, ST-Link VCP, RP2040, Espressif) and SWD/JTAG debug probes (`probe-rs` — ST-Link, J-Link, CMSIS-DAP).
- **Real flashing backends**:
  - **AVR / Arduino STK500v1** (`Stk500Flasher`): DTR/RTS auto-reset pulse, sync retries, chip signature lookup, page-aligned flash programming with `0xFF` padding, and byte-exact read-back verification.
  - **STM32 / ARM Cortex-M SWD** (`ProbeRsFlasher`): Powered by `probe-rs` with built-in target definitions, connect-under-reset support, sector erase/program/verify progress reporting, and core reset.
- **1-Click Standalone Flasher Exporter (`MDROP_V1`)**: Bundles any validated firmware + configuration onto a prebuilt `microdrop-stub` binary for **Windows (x86_64)**, **Linux (x86_64)**, or **macOS (Universal ARM64 + x86_64)** with a CRC-32–verified trailer.
- **Cross-platform Desktop GUI (`microdrop-gui`)**: Lightweight `egui`/`eframe` desktop app with drag-and-drop firmware loading, live device refresh, non-blocking background flashing, progress bar, activity log, and 1-click standalone export.
- **Interactive Terminal UI (`mdrop tui`)**: Full-screen `ratatui` keyboard-driven dashboard with live device discovery, interactive firmware file browser, protocol/baud/chip controls, progress gauge, and 1-click stub export — ideal for headless Linux servers and SSH sessions.
- **Hardware-free Cloud CI Testing**: Includes `MockTransport` (with write-triggered protocol responders, DTR/RTS event recording, and fault/timeout injection) and `MockFlasher` for deterministic unit and integration testing without physical boards.

---

## Workspace Architecture

MicroDrop is organized as a 4-crate Cargo workspace:

| Crate | Binary / Type | Responsibility |
| --- | --- | --- |
| [`crates/microdrop-core`](crates/microdrop-core) | Library (`microdrop_core`) | Core traits (`Transport`, `Flasher`), `FirmwareImage`, `.hex`/`.bin`/`.elf` parsers, hardware discovery, `Stk500Flasher`, `ProbeRsFlasher`, `MDROP_V1` stub reader/exporter, and `MockTransport`/`MockFlasher`. |
| [`crates/microdrop-cli`](crates/microdrop-cli) | Binary (`mdrop`) | Fast `clap`-based CLI (`list`, `flash`, `export`) + interactive `ratatui` Terminal UI (`mdrop tui`). |
| [`crates/microdrop-gui`](crates/microdrop-gui) | Binary (`microdrop-gui`) | Lightweight cross-platform `egui`/`eframe` desktop GUI with drag-and-drop and standalone exporter. |
| [`crates/microdrop-stub`](crates/microdrop-stub) | Binary (`microdrop-stub`) | Minimal self-contained executable that reads its own appended `MDROP_V1` trailer at runtime to flash an MCU in one click. |

---

## Quick Start

### Interactive Terminal UI (`mdrop tui`)

```bash
# Launch the full-screen terminal dashboard (works over SSH too)
mdrop tui

# Or pre-load a firmware file immediately
mdrop tui blink.hex
```

Keyboard shortcuts: `Tab` switches panels (`1` Devices, `2` Firmware Browser, `3` Settings), `↑/↓` or `j/k` navigates, `Enter` opens/loads, `f` flashes, `E` exports a 1-click standalone flasher, `r` rescans devices, `p`/`b`/`t`/`a`/`v`/`e`/`x` toggle settings, and `q` quits.

### CLI (`mdrop`)

```bash
# 1. Detect connected USB-to-TTL cables and SWD/JTAG debug probes
mdrop list

# 2. Flash an Arduino / AVR board over serial (auto-detects port & STK500)
mdrop flash blink.hex --target ATmega328P --baud 115200

# 3. Flash an STM32 board over SWD (ST-Link / CMSIS-DAP / J-Link)
mdrop flash firmware.elf --protocol swd --target STM32F103C8

# 4. Flash a raw binary to a custom base address
mdrop flash app.bin --base-address 0x08000000 --target STM32F401RE

# 5. Test flashing end-to-end without hardware using MockFlasher
mdrop flash blink.hex --mock

# 6. Export a standalone 1-click flasher executable for Windows, Linux, or macOS
mdrop export blink.hex \
  --target win \
  --family avr \
  --chip ATmega328P \
  --baud 115200 \
  --name "My Product Updater v1.0" \
  --output MyProductUpdater.exe
```

### Standalone 1-Click Flasher (`microdrop-stub`)

When an end-user launches an exported executable (e.g., `./blink-flasher` or `MyProductUpdater.exe`), it reads the appended `MDROP_V1` payload from its own binary, verifies the CRC-32 checksum, auto-detects the connected programmer, and flashes the embedded firmware automatically.

Diagnostic flags supported by every exported standalone flasher:

```bash
./blink-flasher --inspect   # Print embedded app metadata, segments, and CRC-32
./blink-flasher --dry-run   # Test self-extraction and flashing against MockFlasher
```

### Desktop GUI (`microdrop-gui`)

```bash
cargo run --bin microdrop-gui
```

Drag and drop any `.hex`, `.bin`, or `.elf` file into the window, choose your connected cable/probe (or the built-in **Mock ATmega328P** dry-run device), and click **Flash Firmware** or **Export 1-Click Standalone Flasher**.

---

## `MDROP_V1` Standalone Trailer Format

Standalone executables are produced by appending a UTF-8 JSON configuration blob, the original firmware bytes, and a fixed 32-byte little-endian footer to a compiled `microdrop-stub` binary:

```text
┌──────────────────────────────────────────────────────────┐
│ Original `microdrop-stub` executable                     │
├──────────────────────────────────────────────────────────┤
│ UTF-8 JSON `StubConfig` (`config_len` bytes)             │
├──────────────────────────────────────────────────────────┤
│ Raw firmware bytes (`firmware_len` bytes)                │
├──────────────────────────────────────────────────────────┤
│ Fixed 32-byte Footer (little-endian):                    │
│   [0..8]   config_len:    u64                            │
│   [8..16]  firmware_len:  u64                            │
│   [16..20] payload_crc32: u32 (IEEE CRC-32 of cfg || fw) │
│   [20..22] version:       u16 (1)                        │
│   [22..24] flags:         u16 (0, reserved)              │
│   [24..32] magic:         [u8; 8] = b"MDROP_V1"          │
└──────────────────────────────────────────────────────────┘
```

---

## Building from Source

### Prerequisites

- **Rust** `1.92+` (`rustup update stable`)
- **Linux system libraries** (Ubuntu/Debian):
  ```bash
  sudo apt-get update && sudo apt-get install -y \
    pkg-config libudev-dev libusb-1.0-0-dev \
    libxkbcommon-dev libwayland-dev libgtk-3-dev \
    libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
    libegl1-mesa-dev libgl1-mesa-dev
  ```
- **Windows & macOS**: No extra system packages required.

### Build & Test

```bash
# Build all binaries (mdrop, microdrop-gui, microdrop-stub)
cargo build --workspace --release

# Run formatting, linting, and the full hardware-free test suite
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

---

## CI/CD & Releases

- **[`ci.yml`](.github/workflows/ci.yml)**: Runs `cargo fmt --check`, `cargo clippy -- -D warnings`, and `cargo test --workspace` across Linux, Windows, and macOS on every push and pull request.
- **[`release.yml`](.github/workflows/release.yml)**: Triggered automatically on `v*` version tags (e.g., `git tag v0.1.0 && git push origin v0.1.0`) to cross-compile and attach release bundles (`mdrop`, `microdrop-gui`, `microdrop-stub`), standalone `microdrop-stub-*` template binaries, and `SHA256SUMS.txt` for **Linux (x86_64)**, **Windows (x86_64)**, and **macOS (Universal ARM64 + x86_64)**.

---

## License

Licensed under the [MIT License](LICENSE).
