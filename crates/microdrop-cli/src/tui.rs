//! Interactive cross-platform Terminal User Interface (`mdrop tui`) built with `ratatui`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use microdrop_core::{
    detect_format, discover_devices, export_standalone_flasher, find_stub_binary,
    infer_target_family, load_firmware_file, DiscoveredDevice, ExportReport, FirmwareFormat,
    FirmwareImage, FlashOptions, FlashProgress, FlashReport, Flasher, MockFlasher, ParseOptions,
    ProbeRsConfig, ProbeRsFlasher, SerialConfig, SerialTransport, Stk500Flasher, StubConfig,
    StubTarget, TargetFamily, TransportKind,
};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, List, ListItem, ListState, Paragraph, Wrap};
use ratatui::Frame;

const CYAN: Color = Color::Rgb(6, 182, 212);
const ORANGE: Color = Color::Rgb(249, 115, 22);
const GREEN: Color = Color::Rgb(52, 211, 153);
const RED: Color = Color::Rgb(248, 113, 113);
const MUTED: Color = Color::Rgb(148, 163, 184);

const BAUD_RATES: &[u32] = &[9_600, 19_200, 38_400, 57_600, 115_200, 230_400, 460_800];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FocusPanel {
    Devices,
    Files,
    Settings,
}

impl FocusPanel {
    fn next(self) -> Self {
        match self {
            Self::Devices => Self::Files,
            Self::Files => Self::Settings,
            Self::Settings => Self::Devices,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Devices => Self::Settings,
            Self::Files => Self::Devices,
            Self::Settings => Self::Files,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TuiProtocol {
    Auto,
    Stk500,
    Swd,
}

impl TuiProtocol {
    fn next(self) -> Self {
        match self {
            Self::Auto => Self::Stk500,
            Self::Stk500 => Self::Swd,
            Self::Swd => Self::Auto,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto-detect",
            Self::Stk500 => "STK500v1 (AVR / Arduino)",
            Self::Swd => "SWD (STM32 / probe-rs)",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TuiEndpoint {
    MockAvr,
    Hardware(DiscoveredDevice),
}

impl TuiEndpoint {
    fn label(&self) -> String {
        match self {
            Self::MockAvr => "[Mock] ATmega328P (Hardware-Free Dry-Run)".to_string(),
            Self::Hardware(dev) => {
                let hint = dev
                    .hint
                    .as_deref()
                    .filter(|h| *h != dev.transport.name.as_str())
                    .map(|h| format!(" ({h})"))
                    .unwrap_or_default();
                format!(
                    "[{}] {} — {}{}",
                    dev.transport.kind, dev.transport.id, dev.transport.name, hint
                )
            }
        }
    }
}

#[derive(Debug, Clone)]
struct FileEntry {
    name: String,
    path: PathBuf,
    is_dir: bool,
    is_firmware: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LogLevel {
    Info,
    Success,
    Error,
}

#[derive(Debug, Clone)]
struct LogEntry {
    level: LogLevel,
    message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    FirmwarePath,
    TargetChip,
    BaseAddress,
}

#[derive(Debug, Clone)]
struct InputModal {
    kind: InputKind,
    title: &'static str,
    buffer: String,
}

#[derive(Debug)]
enum WorkerEvent {
    Progress { fraction: f32, label: String },
    FlashFinished(Result<(FlashReport, &'static str), String>),
    ExportFinished(Result<ExportReport, String>),
}

/// Interactive Terminal UI state for MicroDrop.
pub struct TuiApp {
    should_quit: bool,
    focus: FocusPanel,

    endpoints: Vec<TuiEndpoint>,
    device_state: ListState,

    current_dir: PathBuf,
    file_entries: Vec<FileEntry>,
    file_state: ListState,

    firmware_path: Option<PathBuf>,
    loaded_image: Option<FirmwareImage>,

    protocol: TuiProtocol,
    baud_idx: usize,
    target_chip: String,
    base_address: u64,
    erase_before_write: bool,
    verify: bool,
    reset_after_flash: bool,
    connect_under_reset: bool,
    export_target: StubTarget,

    busy: bool,
    progress_fraction: f32,
    progress_label: String,
    worker_rx: Option<Receiver<WorkerEvent>>,
    logs: Vec<LogEntry>,
    modal: Option<InputModal>,
}

impl TuiApp {
    /// Creates a new [`TuiApp`], scans devices & current directory, and optionally pre-loads a
    /// firmware file.
    pub fn new(initial_file: Option<PathBuf>) -> Self {
        let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        let mut app = Self {
            should_quit: false,
            focus: FocusPanel::Devices,
            endpoints: vec![TuiEndpoint::MockAvr],
            device_state: ListState::default(),
            current_dir: cwd,
            file_entries: Vec::new(),
            file_state: ListState::default(),
            firmware_path: None,
            loaded_image: None,
            protocol: TuiProtocol::Auto,
            baud_idx: 4, // 115_200 bps
            target_chip: String::new(),
            base_address: 0,
            erase_before_write: true,
            verify: true,
            reset_after_flash: true,
            connect_under_reset: false,
            export_target: default_host_stub_target(),
            busy: false,
            progress_fraction: 0.0,
            progress_label: "Idle — press [f] to flash".to_string(),
            worker_rx: None,
            logs: Vec::new(),
            modal: None,
        };

        app.log(
            LogLevel::Info,
            format!(
                "MicroDrop TUI v{} ready. Use [Tab] to switch panels, [f] to flash, [E] to export.",
                env!("CARGO_PKG_VERSION")
            ),
        );
        app.refresh_devices();
        app.refresh_files();

        if let Some(path) = initial_file {
            app.load_firmware(path);
        }

        app
    }

    fn log(&mut self, level: LogLevel, message: impl Into<String>) {
        self.logs.push(LogEntry {
            level,
            message: message.into(),
        });
        if self.logs.len() > 200 {
            let drain_count = self.logs.len() - 200;
            self.logs.drain(0..drain_count);
        }
    }

    /// Re-scans USB-to-TTL serial ports and SWD/JTAG debug probes.
    pub fn refresh_devices(&mut self) {
        let mut endpoints = Vec::new();
        match discover_devices() {
            Ok(devices) => {
                let count = devices.len();
                for dev in devices {
                    endpoints.push(TuiEndpoint::Hardware(dev));
                }
                endpoints.push(TuiEndpoint::MockAvr);
                self.endpoints = endpoints;
                let selected = self
                    .device_state
                    .selected()
                    .unwrap_or(0)
                    .min(self.endpoints.len().saturating_sub(1));
                self.device_state.select(Some(selected));
                self.log(
                    LogLevel::Info,
                    format!("Detected {count} hardware programmer(s) + Mock ATmega328P."),
                );
            }
            Err(err) => {
                self.endpoints = vec![TuiEndpoint::MockAvr];
                self.device_state.select(Some(0));
                self.log(LogLevel::Error, format!("Device scan error: {err}"));
            }
        }
    }

    /// Reads entries in `self.current_dir`, sorting directories and firmware files first.
    pub fn refresh_files(&mut self) {
        let mut entries = Vec::new();
        if let Some(parent) = self.current_dir.parent() {
            entries.push(FileEntry {
                name: "../".to_string(),
                path: parent.to_path_buf(),
                is_dir: true,
                is_firmware: false,
            });
        }

        if let Ok(read_dir) = fs::read_dir(&self.current_dir) {
            let mut dirs = Vec::new();
            let mut fw_files = Vec::new();
            let mut other_files = Vec::new();

            for entry in read_dir.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') {
                    continue;
                }
                let is_dir = path.is_dir();
                if is_dir {
                    dirs.push(FileEntry {
                        name: format!("{name}/"),
                        path,
                        is_dir: true,
                        is_firmware: false,
                    });
                } else {
                    let is_fw = path
                        .extension()
                        .and_then(|e| e.to_str())
                        .and_then(FirmwareFormat::from_extension)
                        .is_some();
                    let item = FileEntry {
                        name,
                        path,
                        is_dir: false,
                        is_firmware: is_fw,
                    };
                    if is_fw {
                        fw_files.push(item);
                    } else {
                        other_files.push(item);
                    }
                }
            }

            dirs.sort_by_key(|a| a.name.to_lowercase());
            fw_files.sort_by_key(|a| a.name.to_lowercase());
            other_files.sort_by_key(|a| a.name.to_lowercase());

            entries.extend(fw_files);
            entries.extend(dirs);
            entries.extend(other_files);
        }

        self.file_entries = entries;
        if self.file_entries.is_empty() {
            self.file_state.select(None);
        } else {
            self.file_state.select(Some(0));
        }
    }

    /// Parses and loads a firmware file from disk.
    pub fn load_firmware(&mut self, path: PathBuf) {
        let opts = ParseOptions {
            base_address: self.base_address,
            ..ParseOptions::default()
        };
        match load_firmware_file(&path, &opts) {
            Ok(image) => {
                self.log(
                    LogLevel::Success,
                    format!(
                        "Loaded '{}' ({}, {} bytes, {} seg, CRC-32 0x{:08X})",
                        path.display(),
                        image.format(),
                        image.total_bytes(),
                        image.segments().len(),
                        image.crc32()
                    ),
                );
                self.firmware_path = Some(path);
                self.loaded_image = Some(image);
            }
            Err(err) => {
                self.log(
                    LogLevel::Error,
                    format!("Failed to load '{}': {err}", path.display()),
                );
            }
        }
    }

    fn selected_endpoint(&self) -> &TuiEndpoint {
        let idx = self.device_state.selected().unwrap_or(0);
        self.endpoints.get(idx).unwrap_or(&TuiEndpoint::MockAvr)
    }

    fn baud_rate(&self) -> u32 {
        BAUD_RATES[self.baud_idx]
    }

    /// Starts an asynchronous flash operation on a background thread.
    pub fn start_flash(&mut self) {
        if self.busy {
            return;
        }
        let Some(image) = self.loaded_image.clone() else {
            self.log(
                LogLevel::Error,
                "Select a firmware file first (press [2] or [o]).",
            );
            return;
        };

        let endpoint = self.selected_endpoint().clone();
        let protocol = self.protocol;
        let target_chip = self.target_chip.trim().to_string();
        let baud_rate = self.baud_rate();
        let connect_under_reset = self.connect_under_reset;
        let options = FlashOptions {
            verify: self.verify,
            erase_before_write: self.erase_before_write,
            reset_after_flash: self.reset_after_flash,
            page_size: None,
            base_address: Some(self.base_address),
        };

        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.busy = true;
        self.progress_fraction = 0.0;
        self.progress_label = "Connecting...".to_string();
        self.log(
            LogLevel::Info,
            format!("Flashing to {}...", endpoint.label()),
        );

        thread::spawn(move || {
            let result = execute_flash(
                endpoint,
                protocol,
                target_chip,
                baud_rate,
                connect_under_reset,
                &image,
                &options,
                &tx,
            );
            let _ = tx.send(WorkerEvent::FlashFinished(result));
        });
    }

    /// Starts an asynchronous 1-click standalone flasher export on a background thread.
    pub fn start_export(&mut self) {
        if self.busy {
            return;
        }
        let Some(firmware_path) = self.firmware_path.clone() else {
            self.log(
                LogLevel::Error,
                "Load a firmware file before exporting a standalone flasher.",
            );
            return;
        };

        let export_target = self.export_target;
        let stem = firmware_path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("firmware")
            .to_string();
        let output_path = self
            .current_dir
            .join(export_target.default_output_filename(&stem));

        let target_chip = self.target_chip.trim().to_string();
        let baud_rate = self.baud_rate();
        let endpoint = self.selected_endpoint().clone();
        let protocol = self.protocol;
        let base_address = self.base_address;
        let flash_options = FlashOptions {
            verify: self.verify,
            erase_before_write: self.erase_before_write,
            reset_after_flash: self.reset_after_flash,
            page_size: None,
            base_address: Some(base_address),
        };

        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.busy = true;
        self.progress_fraction = 0.3;
        self.progress_label = format!("Exporting ({export_target})...");
        self.log(
            LogLevel::Info,
            format!(
                "Exporting standalone flasher to '{}'...",
                output_path.display()
            ),
        );

        thread::spawn(move || {
            let result = execute_export(
                &firmware_path,
                &output_path,
                export_target,
                stem,
                target_chip,
                baud_rate,
                &endpoint,
                protocol,
                base_address,
                flash_options,
            );
            let _ = tx.send(WorkerEvent::ExportFinished(result));
        });
    }

    /// Drains progress and completion messages from the background worker thread.
    pub fn poll_worker(&mut self) {
        let mut finished = false;
        let mut events = Vec::new();
        if let Some(rx) = &self.worker_rx {
            while let Ok(ev) = rx.try_recv() {
                events.push(ev);
            }
        }

        for ev in events {
            match ev {
                WorkerEvent::Progress { fraction, label } => {
                    self.progress_fraction = fraction;
                    self.progress_label = label;
                }
                WorkerEvent::FlashFinished(res) => {
                    finished = true;
                    match res {
                        Ok((report, proto)) => {
                            self.progress_fraction = 1.0;
                            self.progress_label = format!("Done — {}", report.target.name);
                            self.log(
                                LogLevel::Success,
                                format!(
                                    "Flash succeeded: {} bytes written to {} via {} in {:.2}s (verified: {}).",
                                    report.bytes_written,
                                    report.target.name,
                                    proto,
                                    report.duration.as_secs_f64(),
                                    report.verified
                                ),
                            );
                        }
                        Err(err) => {
                            self.progress_label = "Flash failed".to_string();
                            self.log(LogLevel::Error, format!("Flash failed: {err}"));
                        }
                    }
                }
                WorkerEvent::ExportFinished(res) => {
                    finished = true;
                    match res {
                        Ok(report) => {
                            self.progress_fraction = 1.0;
                            self.progress_label = "Export complete".to_string();
                            self.log(
                                LogLevel::Success,
                                format!(
                                    "Exported '{}' ({}, {} bytes, CRC-32 0x{:08X}).",
                                    report.output_path.display(),
                                    report.target,
                                    report.total_bytes,
                                    report.payload_crc32
                                ),
                            );
                            self.refresh_files();
                        }
                        Err(err) => {
                            self.progress_label = "Export failed".to_string();
                            self.log(LogLevel::Error, format!("Export failed: {err}"));
                        }
                    }
                }
            }
        }

        if finished {
            self.busy = false;
            self.worker_rx = None;
        }
    }

    /// Handles a single keyboard event.
    pub fn handle_key(&mut self, key: KeyEvent) {
        if key.kind != KeyEventKind::Press {
            return;
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.should_quit = true;
            return;
        }

        // Modal text input mode takes priority.
        if let Some(mut modal) = self.modal.take() {
            match key.code {
                KeyCode::Esc => {
                    // Cancel without applying.
                }
                KeyCode::Enter => {
                    self.apply_modal(modal);
                }
                KeyCode::Backspace => {
                    modal.buffer.pop();
                    self.modal = Some(modal);
                }
                KeyCode::Char(c) => {
                    modal.buffer.push(c);
                    self.modal = Some(modal);
                }
                _ => {
                    self.modal = Some(modal);
                }
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Tab => self.focus = self.focus.next(),
            KeyCode::BackTab => self.focus = self.focus.prev(),
            KeyCode::Char('1') => self.focus = FocusPanel::Devices,
            KeyCode::Char('2') => self.focus = FocusPanel::Files,
            KeyCode::Char('3') => self.focus = FocusPanel::Settings,
            KeyCode::Down | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Up | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Enter => self.activate_selection(),
            KeyCode::Backspace => {
                if self.focus == FocusPanel::Files {
                    if let Some(parent) = self.current_dir.parent().map(Path::to_path_buf) {
                        self.current_dir = parent;
                        self.refresh_files();
                    }
                }
            }
            KeyCode::Char('r') if !self.busy => {
                self.refresh_devices();
                self.refresh_files();
            }
            KeyCode::Char('f') if !self.busy => self.start_flash(),
            KeyCode::Char('E') if !self.busy => self.start_export(),
            KeyCode::Char('p') if !self.busy => {
                self.protocol = self.protocol.next();
                self.log(
                    LogLevel::Info,
                    format!("Protocol set to {}.", self.protocol.label()),
                );
            }
            KeyCode::Char('b') if !self.busy => {
                self.baud_idx = (self.baud_idx + 1) % BAUD_RATES.len();
                self.log(
                    LogLevel::Info,
                    format!("Baud rate set to {} bps.", self.baud_rate()),
                );
            }
            KeyCode::Char('v') if !self.busy => {
                self.verify = !self.verify;
            }
            KeyCode::Char('e') if !self.busy => {
                self.erase_before_write = !self.erase_before_write;
            }
            KeyCode::Char('u') if !self.busy => {
                self.connect_under_reset = !self.connect_under_reset;
            }
            KeyCode::Char('x') if !self.busy => {
                self.export_target = match self.export_target {
                    StubTarget::WindowsX64 => StubTarget::LinuxX64,
                    StubTarget::LinuxX64 => StubTarget::MacosUniversal,
                    StubTarget::MacosUniversal => StubTarget::WindowsX64,
                };
                self.log(
                    LogLevel::Info,
                    format!("Export target OS set to {}.", self.export_target),
                );
            }
            KeyCode::Char('o') if !self.busy => {
                self.modal = Some(InputModal {
                    kind: InputKind::FirmwarePath,
                    title: "Open Firmware File Path (.hex / .bin / .elf)",
                    buffer: self
                        .firmware_path
                        .as_ref()
                        .map_or_else(String::new, |p| p.display().to_string()),
                });
            }
            KeyCode::Char('t') if !self.busy => {
                self.modal = Some(InputModal {
                    kind: InputKind::TargetChip,
                    title: "Target Chip Name (e.g. STM32F103C8, ATmega328P — empty for auto)",
                    buffer: self.target_chip.clone(),
                });
            }
            KeyCode::Char('a') if !self.busy => {
                self.modal = Some(InputModal {
                    kind: InputKind::BaseAddress,
                    title: "Raw Binary Base Address (hex 0x... or decimal)",
                    buffer: format!("0x{:08X}", self.base_address),
                });
            }
            _ => {}
        }
    }

    fn apply_modal(&mut self, modal: InputModal) {
        let value = modal.buffer.trim().to_string();
        match modal.kind {
            InputKind::FirmwarePath => {
                if !value.is_empty() {
                    self.load_firmware(PathBuf::from(value));
                }
            }
            InputKind::TargetChip => {
                self.target_chip = value;
                self.log(
                    LogLevel::Info,
                    if self.target_chip.is_empty() {
                        "Target chip cleared (auto-detect).".to_string()
                    } else {
                        format!("Target chip set to '{}'.", self.target_chip)
                    },
                );
            }
            InputKind::BaseAddress => match parse_address_str(&value) {
                Ok(addr) => {
                    self.base_address = addr;
                    self.log(
                        LogLevel::Info,
                        format!("Base address set to 0x{:08X}.", self.base_address),
                    );
                    if let Some(path) = self.firmware_path.clone() {
                        self.load_firmware(path);
                    }
                }
                Err(err) => self.log(LogLevel::Error, err),
            },
        }
    }

    fn move_selection(&mut self, delta: isize) {
        match self.focus {
            FocusPanel::Devices => {
                if self.endpoints.is_empty() {
                    return;
                }
                let cur = self.device_state.selected().unwrap_or(0) as isize;
                let next = (cur + delta).rem_euclid(self.endpoints.len() as isize) as usize;
                self.device_state.select(Some(next));
            }
            FocusPanel::Files => {
                if self.file_entries.is_empty() {
                    return;
                }
                let cur = self.file_state.selected().unwrap_or(0) as isize;
                let next = (cur + delta).rem_euclid(self.file_entries.len() as isize) as usize;
                self.file_state.select(Some(next));
            }
            FocusPanel::Settings => {
                if delta > 0 {
                    self.protocol = self.protocol.next();
                } else {
                    self.baud_idx = (self.baud_idx + 1) % BAUD_RATES.len();
                }
            }
        }
    }

    fn activate_selection(&mut self) {
        if self.busy {
            return;
        }
        match self.focus {
            FocusPanel::Files => {
                let Some(idx) = self.file_state.selected() else {
                    return;
                };
                let Some(entry) = self.file_entries.get(idx).cloned() else {
                    return;
                };
                if entry.is_dir {
                    self.current_dir = entry.path;
                    self.refresh_files();
                } else {
                    self.load_firmware(entry.path);
                }
            }
            FocusPanel::Devices => {
                self.log(
                    LogLevel::Info,
                    format!("Selected programmer: {}", self.selected_endpoint().label()),
                );
            }
            FocusPanel::Settings => {
                self.verify = !self.verify;
            }
        }
    }

    /// Renders the entire MicroDrop TUI dashboard onto `frame`.
    pub fn render(&mut self, frame: &mut Frame<'_>) {
        let root = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3), // Header
                Constraint::Min(14),   // Main 2-column workspace
                Constraint::Length(3), // Footer keybindings
            ])
            .split(frame.area());

        self.render_header(frame, root[0]);

        let columns = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(root[1]);

        let left = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(8), // Devices
                Constraint::Min(8),    // Firmware browser
                Constraint::Length(5), // Loaded firmware summary
            ])
            .split(columns[0]);

        let right = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(10), // Settings & Export
                Constraint::Length(3),  // Progress gauge
                Constraint::Min(6),     // Activity log
            ])
            .split(columns[1]);

        self.render_devices(frame, left[0]);
        self.render_files(frame, left[1]);
        self.render_firmware_info(frame, left[2]);
        self.render_settings(frame, right[0]);
        self.render_progress(frame, right[1]);
        self.render_logs(frame, right[2]);
        self.render_footer(frame, root[2]);

        if let Some(modal) = &self.modal {
            render_input_modal(frame, modal);
        }
    }

    fn panel_block(&self, title: &str, panel: FocusPanel) -> Block<'static> {
        let focused = self.focus == panel;
        let border_color = if focused { CYAN } else { MUTED };
        let title_style = if focused {
            Style::default().fg(CYAN).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        Block::default()
            .title(Span::styled(format!(" {title} "), title_style))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(border_color))
    }

    fn render_header(&self, frame: &mut Frame<'_>, area: Rect) {
        let status_span = if self.busy {
            Span::styled(
                " ● BUSY ",
                Style::default().fg(ORANGE).add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                " ● READY ",
                Style::default().fg(GREEN).add_modifier(Modifier::BOLD),
            )
        };

        let header = Paragraph::new(Line::from(vec![
            Span::styled(
                " MicroDrop TUI ",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("v{} ", env!("CARGO_PKG_VERSION")),
                Style::default().fg(ORANGE).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "— Just drop your firmware on any MCU   ",
                Style::default().fg(MUTED),
            ),
            status_span,
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(CYAN)),
        );
        frame.render_widget(header, area);
    }

    fn render_devices(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let items: Vec<ListItem<'_>> = self
            .endpoints
            .iter()
            .map(|ep| {
                let style = match ep {
                    TuiEndpoint::MockAvr => Style::default().fg(MUTED),
                    TuiEndpoint::Hardware(_) => Style::default().fg(Color::White),
                };
                ListItem::new(ep.label()).style(style)
            })
            .collect();

        let list = List::new(items)
            .block(self.panel_block("1. Programmers / Cables ([r] rescan)", FocusPanel::Devices))
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(15, 41, 66))
                    .fg(CYAN)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");

        frame.render_stateful_widget(list, area, &mut self.device_state);
    }

    fn render_files(&mut self, frame: &mut Frame<'_>, area: Rect) {
        let items: Vec<ListItem<'_>> = self
            .file_entries
            .iter()
            .map(|entry| {
                let style = if entry.is_firmware {
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD)
                } else if entry.is_dir {
                    Style::default().fg(ORANGE)
                } else {
                    Style::default().fg(MUTED)
                };
                ListItem::new(entry.name.as_str()).style(style)
            })
            .collect();

        let dir_label = format!(
            "2. Firmware Browser ({}) ([o] path)",
            self.current_dir.display()
        );
        let list = List::new(items)
            .block(self.panel_block(&dir_label, FocusPanel::Files))
            .highlight_style(
                Style::default()
                    .bg(Color::Rgb(15, 41, 66))
                    .fg(Color::White)
                    .add_modifier(Modifier::BOLD),
            )
            .highlight_symbol("▶ ");

        frame.render_stateful_widget(list, area, &mut self.file_state);
    }

    fn render_firmware_info(&self, frame: &mut Frame<'_>, area: Rect) {
        let content = if let (Some(path), Some(img)) = (&self.firmware_path, &self.loaded_image) {
            let range = img.address_range().map_or_else(
                || "empty".to_string(),
                |(s, e)| format!("0x{s:08X}..0x{e:08X}"),
            );
            vec![
                Line::from(vec![
                    Span::styled("File: ", Style::default().fg(MUTED)),
                    Span::styled(
                        path.file_name()
                            .and_then(|n| n.to_str())
                            .unwrap_or("firmware"),
                        Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!("  ({})", img.format())),
                ]),
                Line::from(vec![
                    Span::styled("Size: ", Style::default().fg(MUTED)),
                    Span::raw(format!(
                        "{} B  |  {} seg  |  {range}",
                        img.total_bytes(),
                        img.segments().len()
                    )),
                ]),
                Line::from(vec![
                    Span::styled("CRC32: ", Style::default().fg(MUTED)),
                    Span::styled(
                        format!("0x{:08X}", img.crc32()),
                        Style::default().fg(ORANGE),
                    ),
                ]),
            ]
        } else {
            vec![Line::from(Span::styled(
                "No firmware loaded — select a .hex/.bin/.elf file or press [o].",
                Style::default().fg(MUTED),
            ))]
        };

        let widget = Paragraph::new(content).block(
            Block::default()
                .title(Span::styled(
                    " Loaded Firmware ",
                    Style::default().fg(Color::White),
                ))
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED)),
        );
        frame.render_widget(widget, area);
    }

    fn render_settings(&self, frame: &mut Frame<'_>, area: Rect) {
        let chip_label = if self.target_chip.is_empty() {
            "Auto".to_string()
        } else {
            self.target_chip.clone()
        };
        let flag = |on: bool| if on { "[x]" } else { "[ ]" };

        let lines = vec![
            Line::from(vec![
                Span::styled("[p] Protocol:     ", Style::default().fg(MUTED)),
                Span::styled(
                    self.protocol.label(),
                    Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("[t] Target Chip:  ", Style::default().fg(MUTED)),
                Span::styled(chip_label, Style::default().fg(Color::White)),
            ]),
            Line::from(vec![
                Span::styled("[b] Baud Rate:    ", Style::default().fg(MUTED)),
                Span::styled(
                    format!("{} bps", self.baud_rate()),
                    Style::default().fg(Color::White),
                ),
            ]),
            Line::from(vec![
                Span::styled("[a] Base Address: ", Style::default().fg(MUTED)),
                Span::styled(
                    format!("0x{:08X}", self.base_address),
                    Style::default().fg(Color::White),
                ),
            ]),
            Line::from(vec![
                Span::styled("[e] Erase: ", Style::default().fg(MUTED)),
                Span::styled(flag(self.erase_before_write), Style::default().fg(GREEN)),
                Span::raw("   "),
                Span::styled("[v] Verify: ", Style::default().fg(MUTED)),
                Span::styled(flag(self.verify), Style::default().fg(GREEN)),
                Span::raw("   "),
                Span::styled("[u] Under-Reset: ", Style::default().fg(MUTED)),
                Span::styled(flag(self.connect_under_reset), Style::default().fg(ORANGE)),
            ]),
            Line::from(""),
            Line::from(vec![
                Span::styled("[x] Export OS:    ", Style::default().fg(MUTED)),
                Span::styled(
                    self.export_target.to_string(),
                    Style::default().fg(ORANGE).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    "   (press [E] to export 1-click stub)",
                    Style::default().fg(MUTED),
                ),
            ]),
        ];

        let widget = Paragraph::new(lines)
            .block(self.panel_block("3. Flash & Export Settings", FocusPanel::Settings))
            .wrap(Wrap { trim: true });
        frame.render_widget(widget, area);
    }

    fn render_progress(&self, frame: &mut Frame<'_>, area: Rect) {
        let ratio = f64::from(self.progress_fraction.clamp(0.0, 1.0));
        let gauge_color = if self.progress_label.contains("failed") {
            RED
        } else if ratio >= 1.0 {
            GREEN
        } else {
            ORANGE
        };
        let gauge = Gauge::default()
            .block(
                Block::default()
                    .title(" Progress ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(MUTED)),
            )
            .gauge_style(
                Style::default()
                    .fg(gauge_color)
                    .add_modifier(Modifier::BOLD),
            )
            .ratio(ratio)
            .label(self.progress_label.clone());
        frame.render_widget(gauge, area);
    }

    fn render_logs(&self, frame: &mut Frame<'_>, area: Rect) {
        let visible_rows = area.height.saturating_sub(2) as usize;
        let start = self.logs.len().saturating_sub(visible_rows);
        let lines: Vec<Line<'_>> = self.logs[start..]
            .iter()
            .map(|entry| {
                let (prefix, color) = match entry.level {
                    LogLevel::Info => ("• ", Color::White),
                    LogLevel::Success => ("✓ ", GREEN),
                    LogLevel::Error => ("✗ ", RED),
                };
                Line::from(vec![
                    Span::styled(prefix, Style::default().fg(color)),
                    Span::styled(entry.message.as_str(), Style::default().fg(color)),
                ])
            })
            .collect();

        let widget = Paragraph::new(lines)
            .block(
                Block::default()
                    .title(" Activity Log ")
                    .borders(Borders::ALL)
                    .border_style(Style::default().fg(MUTED)),
            )
            .wrap(Wrap { trim: false });
        frame.render_widget(widget, area);
    }

    fn render_footer(&self, frame: &mut Frame<'_>, area: Rect) {
        let bar = Paragraph::new(Line::from(vec![
            Span::styled(
                " [Tab]",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Panel  "),
            Span::styled(
                "[↑↓/jk]",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Move  "),
            Span::styled(
                "[Enter]",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Open  "),
            Span::styled(
                "[f]",
                Style::default().fg(ORANGE).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Flash  "),
            Span::styled(
                "[E]",
                Style::default().fg(ORANGE).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Export Stub  "),
            Span::styled(
                "[r]",
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ),
            Span::raw(" Rescan  "),
            Span::styled("[q]", Style::default().fg(RED).add_modifier(Modifier::BOLD)),
            Span::raw(" Quit"),
        ]))
        .block(
            Block::default()
                .borders(Borders::ALL)
                .border_style(Style::default().fg(MUTED)),
        );
        frame.render_widget(bar, area);
    }
}

fn render_input_modal(frame: &mut Frame<'_>, modal: &InputModal) {
    let area = centered_rect(64, 5, frame.area());
    frame.render_widget(Clear, area);
    let input = Paragraph::new(Line::from(vec![
        Span::raw(&modal.buffer),
        Span::styled("▌", Style::default().fg(ORANGE)),
    ]))
    .block(
        Block::default()
            .title(Span::styled(
                format!(" {} (Enter to apply, Esc to cancel) ", modal.title),
                Style::default().fg(CYAN).add_modifier(Modifier::BOLD),
            ))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(ORANGE)),
    );
    frame.render_widget(input, area);
}

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(0),
            Constraint::Length(height),
            Constraint::Min(0),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

fn default_host_stub_target() -> StubTarget {
    if cfg!(target_os = "windows") {
        StubTarget::WindowsX64
    } else if cfg!(target_os = "macos") {
        StubTarget::MacosUniversal
    } else {
        StubTarget::LinuxX64
    }
}

fn parse_address_str(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|e| format!("invalid hex address '{raw}': {e}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|e| format!("invalid address '{raw}': {e}"))
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_flash(
    endpoint: TuiEndpoint,
    protocol: TuiProtocol,
    target_chip: String,
    baud_rate: u32,
    connect_under_reset: bool,
    image: &FirmwareImage,
    options: &FlashOptions,
    tx: &Sender<WorkerEvent>,
) -> Result<(FlashReport, &'static str), String> {
    let mut flasher: Box<dyn Flasher> = match endpoint {
        TuiEndpoint::MockAvr => Box::new(MockFlasher::atmega328p()),
        TuiEndpoint::Hardware(dev) => {
            let use_swd = match protocol {
                TuiProtocol::Swd => true,
                TuiProtocol::Stk500 => false,
                TuiProtocol::Auto => {
                    matches!(dev.transport.kind, TransportKind::Swd | TransportKind::Jtag)
                        || (!target_chip.is_empty()
                            && matches!(
                                infer_target_family(&target_chip),
                                TargetFamily::Stm32 | TargetFamily::Rp2040
                            ))
                }
            };

            if use_swd {
                Box::new(ProbeRsFlasher::new(ProbeRsConfig {
                    probe_selector: Some(dev.transport.id),
                    chip: (!target_chip.is_empty()).then_some(target_chip),
                    connect_under_reset,
                    ..ProbeRsConfig::default()
                }))
            } else {
                let serial_cfg = SerialConfig {
                    baud_rate,
                    ..SerialConfig::default()
                };
                Box::new(Stk500Flasher::new(SerialTransport::new(
                    dev.transport.id,
                    serial_cfg,
                )))
            }
        }
    };

    let proto_name = flasher.protocol_name();
    let mut on_progress = |p: &FlashProgress| {
        let pct = (p.fraction() * 100.0).round() as u32;
        let label = match &p.message {
            Some(msg) => format!("[{}] {msg}", p.stage),
            None => format!(
                "[{}] {}/{} B ({pct}%)",
                p.stage, p.bytes_processed, p.total_bytes
            ),
        };
        let _ = tx.send(WorkerEvent::Progress {
            fraction: p.fraction(),
            label,
        });
    };

    let report = flasher
        .flash(image, options, Some(&mut on_progress))
        .map_err(|e| e.to_string())?;
    Ok((report, proto_name))
}

#[allow(clippy::too_many_arguments)]
fn execute_export(
    firmware_path: &Path,
    output_path: &Path,
    export_target: StubTarget,
    app_name: String,
    target_chip: String,
    baud_rate: u32,
    endpoint: &TuiEndpoint,
    protocol: TuiProtocol,
    base_address: u64,
    flash_options: FlashOptions,
) -> Result<ExportReport, String> {
    let stub_path = find_stub_binary(export_target, None).map_err(|e| e.to_string())?;
    let fw_bytes = fs::read(firmware_path).map_err(|e| e.to_string())?;
    let format = detect_format(Some(firmware_path), &fw_bytes).ok_or_else(|| {
        format!(
            "unsupported firmware format for '{}'",
            firmware_path.display()
        )
    })?;

    let filename = firmware_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("firmware")
        .to_string();

    let inferred_family = if !target_chip.is_empty() {
        infer_target_family(&target_chip)
    } else {
        match protocol {
            TuiProtocol::Stk500 => TargetFamily::Avr,
            TuiProtocol::Swd => TargetFamily::Stm32,
            TuiProtocol::Auto => match endpoint {
                TuiEndpoint::MockAvr => TargetFamily::Avr,
                TuiEndpoint::Hardware(dev) => dev.suggested_family.unwrap_or(TargetFamily::Generic),
            },
        }
    };

    let mut config = StubConfig::new(app_name, filename, format);
    config.target_family = inferred_family;
    config.target_chip = (!target_chip.is_empty()).then_some(target_chip);
    config.baud_rate = Some(baud_rate);
    config.base_address = base_address;
    config.flash_options = flash_options;

    export_standalone_flasher(
        &stub_path,
        firmware_path,
        Some(config),
        output_path,
        export_target,
    )
    .map_err(|e| e.to_string())
}

/// Launches the full-screen interactive MicroDrop Terminal UI and restores the terminal cleanly on
/// exit.
pub fn run_tui(initial_file: Option<PathBuf>) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let mut app = TuiApp::new(initial_file);

    let loop_result = (|| -> io::Result<()> {
        while !app.should_quit {
            app.poll_worker();
            terminal.draw(|frame| app.render(frame))?;

            if event::poll(Duration::from_millis(50))? {
                if let Event::Key(key) = event::read()? {
                    app.handle_key(key);
                }
            }
        }
        Ok(())
    })();

    ratatui::restore();
    loop_result
}

#[cfg(test)]
mod tests {
    use std::time::{SystemTime, UNIX_EPOCH};

    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    use super::*;

    #[test]
    fn tui_renders_cleanly_and_flashes_mock_via_keyboard() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let hex_path = std::env::temp_dir().join(format!("microdrop-tui-test-{nanos}.hex"));
        fs::write(&hex_path, ":04000000DEADBEEFC4\n:00000001FF\n").unwrap();

        let mut app = TuiApp::new(Some(hex_path.clone()));
        let mock_idx = app
            .endpoints
            .iter()
            .position(|e| matches!(e, TuiEndpoint::MockAvr))
            .unwrap();
        app.device_state.select(Some(mock_idx));

        // Press 'f' to start flashing on the background thread.
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        assert!(app.busy);

        for _ in 0..100 {
            app.poll_worker();
            if !app.busy {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.busy);

        // Render full dashboard into an in-memory TestBackend terminal.
        let backend = TestBackend::new(120, 36);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(ratatui::buffer::Cell::symbol)
            .collect();

        assert!(rendered.contains("MicroDrop TUI"));
        assert!(rendered.contains("Programmers / Cables"));
        assert!(rendered.contains("Flash succeeded"));

        let _ = fs::remove_file(&hex_path);
    }
}
