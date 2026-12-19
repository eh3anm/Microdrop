//! Cross-platform `egui` desktop UI for MicroDrop.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use eframe::egui::{self, Align2, Color32, RichText, Stroke, Vec2};
use microdrop_core::{
    detect_format, discover_devices, export_standalone_flasher, find_stub_binary,
    infer_target_family, load_firmware_file, DiscoveredDevice, ExportReport, FirmwareFormat,
    FirmwareImage, FlashOptions, FlashProgress, FlashReport, Flasher, MockFlasher, ParseOptions,
    ProbeRsConfig, ProbeRsFlasher, SerialConfig, SerialTransport, Stk500Flasher, StubConfig,
    StubTarget, TargetFamily, TransportKind,
};

const BAUD_RATES: &[u32] = &[9_600, 19_200, 38_400, 57_600, 115_200, 230_400, 460_800];

/// Protocol selection in the desktop UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuiProtocol {
    Auto,
    Stk500,
    Swd,
}

impl GuiProtocol {
    fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto-detect",
            Self::Stk500 => "STK500v1 (AVR / Arduino)",
            Self::Swd => "SWD (STM32 / probe-rs)",
        }
    }
}

/// Selected connection target: either a discovered physical device or the built-in mock flasher.
#[derive(Debug, Clone, PartialEq, Eq)]
enum SelectedEndpoint {
    MockAvr,
    Hardware(DiscoveredDevice),
}

impl SelectedEndpoint {
    fn label(&self) -> String {
        match self {
            Self::MockAvr => "Mock ATmega328P (Hardware-Free Dry-Run)".to_string(),
            Self::Hardware(dev) => {
                let hint = dev
                    .hint
                    .as_deref()
                    .filter(|h| *h != dev.transport.name.as_str())
                    .map(|h| format!(" — {h}"))
                    .unwrap_or_default();
                format!(
                    "[{}] {} ({}{})",
                    dev.transport.kind, dev.transport.id, dev.transport.name, hint
                )
            }
        }
    }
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

#[derive(Debug)]
enum WorkerEvent {
    Progress { fraction: f32, label: String },
    FlashFinished(Result<(FlashReport, &'static str), String>),
    ExportFinished(Result<ExportReport, String>),
}

/// Primary MicroDrop desktop GUI application state.
pub struct MicrodropApp {
    firmware_path: Option<PathBuf>,
    loaded_image: Option<FirmwareImage>,
    base_address_input: String,

    endpoints: Vec<SelectedEndpoint>,
    selected_endpoint_idx: usize,
    protocol: GuiProtocol,
    target_chip: String,
    baud_rate: u32,
    erase_before_write: bool,
    verify: bool,
    reset_after_flash: bool,
    connect_under_reset: bool,

    export_target: StubTarget,
    export_app_name: String,
    export_stub_override: Option<PathBuf>,

    busy: bool,
    progress_fraction: f32,
    progress_label: String,
    worker_rx: Option<Receiver<WorkerEvent>>,
    logs: Vec<LogEntry>,
    logo_texture: Option<egui::TextureHandle>,
}

impl MicrodropApp {
    /// Constructs a new [`MicrodropApp`] and performs an initial hardware discovery scan.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let mut app = Self::new_headless();
        if let Ok(icon) = eframe::icon_data::from_png_bytes(crate::APP_ICON_PNG) {
            let color_image = egui::ColorImage::from_rgba_unmultiplied(
                [icon.width as usize, icon.height as usize],
                &icon.rgba,
            );
            app.logo_texture = Some(cc.egui_ctx.load_texture(
                "microdrop_logo",
                color_image,
                egui::TextureOptions::LINEAR,
            ));
        }
        app
    }

    /// Constructs the application state without requiring an active `eframe` GL context (used by
    /// both [`Self::new`] and headless unit tests).
    pub fn new_headless() -> Self {
        let mut app = Self {
            firmware_path: None,
            loaded_image: None,
            base_address_input: "0x00000000".to_string(),
            endpoints: vec![SelectedEndpoint::MockAvr],
            selected_endpoint_idx: 0,
            protocol: GuiProtocol::Auto,
            target_chip: String::new(),
            baud_rate: 115_200,
            erase_before_write: true,
            verify: true,
            reset_after_flash: true,
            connect_under_reset: false,
            export_target: default_host_stub_target(),
            export_app_name: String::new(),
            export_stub_override: None,
            busy: false,
            progress_fraction: 0.0,
            progress_label: "Idle".to_string(),
            worker_rx: None,
            logs: Vec::new(),
            logo_texture: None,
        };
        app.log(
            LogLevel::Info,
            format!(
                "MicroDrop v{} ready. Drop a .hex, .bin, or .elf file to begin.",
                env!("CARGO_PKG_VERSION")
            ),
        );
        app.refresh_devices();
        app
    }

    fn log(&mut self, level: LogLevel, message: impl Into<String>) {
        self.logs.push(LogEntry {
            level,
            message: message.into(),
        });
    }

    /// Scans USB-to-TTL serial ports and SWD/JTAG debug probes via `microdrop-core`.
    pub fn refresh_devices(&mut self) {
        let mut endpoints = Vec::new();
        match discover_devices() {
            Ok(devices) => {
                let count = devices.len();
                for dev in devices {
                    endpoints.push(SelectedEndpoint::Hardware(dev));
                }
                endpoints.push(SelectedEndpoint::MockAvr);
                self.endpoints = endpoints;
                if self.selected_endpoint_idx >= self.endpoints.len() {
                    self.selected_endpoint_idx = 0;
                }
                self.log(
                    LogLevel::Info,
                    format!("Device scan complete: {count} hardware device(s) detected."),
                );
            }
            Err(err) => {
                self.endpoints = vec![SelectedEndpoint::MockAvr];
                self.selected_endpoint_idx = 0;
                self.log(LogLevel::Error, format!("Device discovery error: {err}"));
            }
        }
    }

    /// Loads and parses a firmware file from disk into the GUI state.
    pub fn load_firmware(&mut self, path: PathBuf) {
        let base_address = match parse_address(&self.base_address_input) {
            Ok(addr) => addr,
            Err(err) => {
                self.log(LogLevel::Error, err);
                return;
            }
        };

        let opts = ParseOptions {
            base_address,
            ..ParseOptions::default()
        };

        match load_firmware_file(&path, &opts) {
            Ok(image) => {
                let stem = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("Firmware")
                    .to_string();
                if self.export_app_name.is_empty() {
                    self.export_app_name = stem;
                }
                self.log(
                    LogLevel::Success,
                    format!(
                        "Loaded '{}' ({}, {} bytes, {} segment(s), CRC-32 0x{:08X})",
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

    fn selected_endpoint(&self) -> &SelectedEndpoint {
        self.endpoints
            .get(self.selected_endpoint_idx)
            .unwrap_or(&SelectedEndpoint::MockAvr)
    }

    fn start_flash(&mut self, repaint_ctx: Option<egui::Context>) {
        if self.busy {
            return;
        }
        let Some(image) = self.loaded_image.clone() else {
            self.log(LogLevel::Error, "Select or drop a firmware file first.");
            return;
        };

        let base_address = match parse_address(&self.base_address_input) {
            Ok(addr) => addr,
            Err(err) => {
                self.log(LogLevel::Error, err);
                return;
            }
        };

        let endpoint = self.selected_endpoint().clone();
        let protocol = self.protocol;
        let target_chip = self.target_chip.trim().to_string();
        let baud_rate = self.baud_rate;
        let connect_under_reset = self.connect_under_reset;
        let options = FlashOptions {
            verify: self.verify,
            erase_before_write: self.erase_before_write,
            reset_after_flash: self.reset_after_flash,
            page_size: None,
            base_address: Some(base_address),
        };

        let (tx, rx) = mpsc::channel();
        self.worker_rx = Some(rx);
        self.busy = true;
        self.progress_fraction = 0.0;
        self.progress_label = "Starting flash...".to_string();
        self.log(
            LogLevel::Info,
            format!("Starting flash to {}...", endpoint.label()),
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
                repaint_ctx.as_ref(),
            );
            let _ = tx.send(WorkerEvent::FlashFinished(result));
            if let Some(ctx) = repaint_ctx {
                ctx.request_repaint();
            }
        });
    }

    fn start_export(&mut self, output_path: PathBuf, repaint_ctx: Option<egui::Context>) {
        if self.busy {
            return;
        }
        let Some(firmware_path) = self.firmware_path.clone() else {
            self.log(LogLevel::Error, "Load a firmware file before exporting.");
            return;
        };

        let base_address = match parse_address(&self.base_address_input) {
            Ok(addr) => addr,
            Err(err) => {
                self.log(LogLevel::Error, err);
                return;
            }
        };

        let export_target = self.export_target;
        let stub_override = self.export_stub_override.clone();
        let app_name = self.export_app_name.trim().to_string();
        let target_chip = self.target_chip.trim().to_string();
        let baud_rate = self.baud_rate;
        let endpoint = self.selected_endpoint().clone();
        let protocol = self.protocol;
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
        self.progress_fraction = 0.25;
        self.progress_label = format!("Exporting standalone flasher ({export_target})...");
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
                stub_override.as_deref(),
                app_name,
                target_chip,
                baud_rate,
                &endpoint,
                protocol,
                base_address,
                flash_options,
            );
            let _ = tx.send(WorkerEvent::ExportFinished(result));
            if let Some(ctx) = repaint_ctx {
                ctx.request_repaint();
            }
        });
    }

    /// Drains any pending events emitted by the background flash/export worker thread.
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
                            self.progress_label = format!("Flashed {}", report.target.name);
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
                                    "Exported 1-click flasher '{}' ({}, {} bytes total, CRC-32 0x{:08X}).",
                                    report.output_path.display(),
                                    report.target,
                                    report.total_bytes,
                                    report.payload_crc32
                                ),
                            );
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

    fn handle_file_drops(&mut self, ctx: &egui::Context) {
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        if let Some(first_path) = dropped.into_iter().next() {
            if !self.busy {
                self.load_firmware(first_path);
            }
        }

        // Visual drag-and-drop overlay when hovering a file over the window.
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());
        if hovering {
            let screen_rect = ctx.viewport_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::new("drop_overlay"),
            ));
            painter.rect_filled(screen_rect, 0.0, Color32::from_black_alpha(175));
            painter.text(
                screen_rect.center(),
                Align2::CENTER_CENTER,
                "Drop firmware file (.hex, .bin, .elf)",
                egui::FontId::proportional(24.0),
                Color32::WHITE,
            );
        }
    }
}

impl eframe::App for MicrodropApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_worker();
        self.handle_file_drops(ctx);

        egui::TopBottomPanel::top("header_panel").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                if let Some(tex) = &self.logo_texture {
                    ui.add(egui::Image::new((tex.id(), Vec2::splat(28.0))));
                }
                ui.heading(RichText::new("MicroDrop").strong());
                ui.label(
                    RichText::new(format!(
                        "v{} — Universal MCU Flasher",
                        env!("CARGO_PKG_VERSION")
                    ))
                    .weak(),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::widgets::global_theme_preference_switch(ui);
                });
            });
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                // 1. Firmware Drag-and-Drop / Selection Card
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("1. Firmware Image").strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.busy, egui::Button::new("Browse Firmware..."))
                                .clicked()
                            {
                                if let Some(path) = rfd::FileDialog::new()
                                    .add_filter(
                                        "Firmware Images",
                                        &["hex", "ihex", "ihx", "bin", "elf", "axf"],
                                    )
                                    .pick_file()
                                {
                                    self.load_firmware(path);
                                }
                            }
                        });
                    });

                    ui.add_space(4.0);
                    let frame = egui::Frame::default()
                        .corner_radius(6.0)
                        .inner_margin(10.0)
                        .stroke(Stroke::new(
                            1.0_f32,
                            ui.visuals().widgets.noninteractive.bg_stroke.color,
                        ));

                    let mut reload_path: Option<PathBuf> = None;
                    frame.show(ui, |ui| {
                        ui.set_min_width(ui.available_width());
                        if let (Some(path), Some(img)) = (&self.firmware_path, &self.loaded_image) {
                            let is_raw_bin = img.format() == FirmwareFormat::RawBinary;
                            let path_str = path.display().to_string();
                            let range_str = img.address_range().map_or_else(
                                || "empty".to_string(),
                                |(s, e)| format!("0x{s:08X}..0x{e:08X}"),
                            );
                            let summary = format!(
                                "Format: {}  |  Size: {} bytes  |  Segments: {}  |  Range: {}  |  CRC-32: 0x{:08X}",
                                img.format(),
                                img.total_bytes(),
                                img.segments().len(),
                                range_str,
                                img.crc32()
                            );
                            let path_owned = path.clone();

                            ui.label(RichText::new(path_str).monospace());
                            ui.label(summary);
                            if is_raw_bin {
                                ui.horizontal(|ui| {
                                    ui.label("Base address (hex/dec):");
                                    let resp = ui.add_enabled(
                                        !self.busy,
                                        egui::TextEdit::singleline(&mut self.base_address_input)
                                            .desired_width(120.0),
                                    );
                                    if resp.lost_focus()
                                        && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                    {
                                        reload_path = Some(path_owned.clone());
                                    }
                                    if ui
                                        .add_enabled(!self.busy, egui::Button::new("Apply"))
                                        .clicked()
                                    {
                                        reload_path = Some(path_owned);
                                    }
                                });
                            }
                        } else {
                            ui.vertical_centered(|ui| {
                                ui.add_space(6.0);
                                ui.label(
                                    RichText::new(
                                        "Drag & drop a .hex, .bin, or .elf file anywhere in this window",
                                    )
                                    .weak(),
                                );
                                ui.add_space(6.0);
                            });
                        }
                    });
                    if let Some(p) = reload_path {
                        self.load_firmware(p);
                    }
                });

                ui.add_space(8.0);

                // 2. Programmer / Cable & Target Selection Card
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("2. Programmer & Target").strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .add_enabled(!self.busy, egui::Button::new("Refresh Devices"))
                                .clicked()
                            {
                                self.refresh_devices();
                            }
                        });
                    });

                    ui.add_space(4.0);
                    egui::Grid::new("target_grid")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Cable / Probe:");
                            let selected_text = self.selected_endpoint().label();
                            egui::ComboBox::from_id_salt("endpoint_combo")
                                .width(ui.available_width().min(480.0))
                                .selected_text(selected_text)
                                .show_ui(ui, |ui| {
                                    for (idx, ep) in self.endpoints.iter().enumerate() {
                                        ui.selectable_value(
                                            &mut self.selected_endpoint_idx,
                                            idx,
                                            ep.label(),
                                        );
                                    }
                                });
                            ui.end_row();

                            ui.label("Protocol:");
                            egui::ComboBox::from_id_salt("protocol_combo")
                                .selected_text(self.protocol.label())
                                .show_ui(ui, |ui| {
                                    for p in [
                                        GuiProtocol::Auto,
                                        GuiProtocol::Stk500,
                                        GuiProtocol::Swd,
                                    ] {
                                        ui.selectable_value(&mut self.protocol, p, p.label());
                                    }
                                });
                            ui.end_row();

                            ui.label("Target Chip (optional):");
                            ui.add_enabled(
                                !self.busy,
                                egui::TextEdit::singleline(&mut self.target_chip)
                                    .hint_text("e.g. STM32F103C8 or ATmega328P")
                                    .desired_width(240.0),
                            );
                            ui.end_row();

                            ui.label("Serial Baud Rate:");
                            egui::ComboBox::from_id_salt("baud_combo")
                                .selected_text(format!("{} bps", self.baud_rate))
                                .show_ui(ui, |ui| {
                                    for &rate in BAUD_RATES {
                                        ui.selectable_value(
                                            &mut self.baud_rate,
                                            rate,
                                            format!("{rate} bps"),
                                        );
                                    }
                                });
                            ui.end_row();
                        });

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        ui.add_enabled(
                            !self.busy,
                            egui::Checkbox::new(&mut self.erase_before_write, "Erase before write"),
                        );
                        ui.add_enabled(
                            !self.busy,
                            egui::Checkbox::new(&mut self.verify, "Verify after write"),
                        );
                        ui.add_enabled(
                            !self.busy,
                            egui::Checkbox::new(&mut self.reset_after_flash, "Reset after flash"),
                        );
                        ui.add_enabled(
                            !self.busy,
                            egui::Checkbox::new(
                                &mut self.connect_under_reset,
                                "Connect under reset (SWD)",
                            ),
                        );
                    });
                });

                ui.add_space(8.0);

                // 3. Flash Action & Progress Bar
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        let can_flash = !self.busy && self.loaded_image.is_some();
                        if ui
                            .add_enabled(
                                can_flash,
                                egui::Button::new(RichText::new("Flash Firmware").strong())
                                    .min_size(Vec2::new(150.0, 32.0)),
                            )
                            .clicked()
                        {
                            self.start_flash(Some(ctx.clone()));
                        }

                        let bar = egui::ProgressBar::new(self.progress_fraction)
                            .text(self.progress_label.clone())
                            .animate(self.busy);
                        ui.add(bar);
                    });
                });

                ui.add_space(8.0);

                // 4. Standalone 1-Click Flasher Exporter
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.label(RichText::new("3. Export 1-Click Standalone Flasher (MDROP_V1)").strong());
                    ui.add_space(4.0);

                    egui::Grid::new("export_grid")
                        .num_columns(2)
                        .spacing([12.0, 6.0])
                        .show(ui, |ui| {
                            ui.label("Target OS:");
                            egui::ComboBox::from_id_salt("export_target_combo")
                                .selected_text(self.export_target.to_string())
                                .show_ui(ui, |ui| {
                                    for target in [
                                        StubTarget::WindowsX64,
                                        StubTarget::LinuxX64,
                                        StubTarget::MacosUniversal,
                                    ] {
                                        ui.selectable_value(
                                            &mut self.export_target,
                                            target,
                                            target.to_string(),
                                        );
                                    }
                                });
                            ui.end_row();

                            ui.label("App Title:");
                            ui.add_enabled(
                                !self.busy,
                                egui::TextEdit::singleline(&mut self.export_app_name)
                                    .hint_text("My Firmware Updater")
                                    .desired_width(240.0),
                            );
                            ui.end_row();

                            ui.label("Stub Binary (optional):");
                            ui.horizontal(|ui| {
                                let label = self.export_stub_override.as_ref().map_or_else(
                                    || "Auto-detect local microdrop-stub".to_string(),
                                    |p| p.display().to_string(),
                                );
                                ui.label(RichText::new(label).monospace().small());
                                if ui
                                    .add_enabled(!self.busy, egui::Button::new("Select..."))
                                    .clicked()
                                {
                                    if let Some(p) = rfd::FileDialog::new().pick_file() {
                                        self.export_stub_override = Some(p);
                                    }
                                }
                                if self.export_stub_override.is_some()
                                    && ui
                                        .add_enabled(!self.busy, egui::Button::new("Reset"))
                                        .clicked()
                                {
                                    self.export_stub_override = None;
                                }
                            });
                            ui.end_row();
                        });

                    ui.add_space(6.0);
                    let can_export = !self.busy && self.firmware_path.is_some();
                    if ui
                        .add_enabled(
                            can_export,
                            egui::Button::new(
                                RichText::new("Export 1-Click Standalone Flasher").strong(),
                            )
                            .min_size(Vec2::new(240.0, 30.0)),
                        )
                        .clicked()
                    {
                        let stem = self
                            .firmware_path
                            .as_ref()
                            .and_then(|p| p.file_stem())
                            .and_then(|s| s.to_str())
                            .unwrap_or("firmware");
                        let default_name = self.export_target.default_output_filename(stem);
                        if let Some(out_path) = rfd::FileDialog::new()
                            .set_file_name(&default_name)
                            .save_file()
                        {
                            self.start_export(out_path, Some(ctx.clone()));
                        }
                    }
                });

                ui.add_space(8.0);

                // 5. Activity Log
                ui.group(|ui| {
                    ui.set_min_width(ui.available_width());
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Activity Log").strong());
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.button("Clear").clicked() {
                                self.logs.clear();
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .max_height(150.0)
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for entry in &self.logs {
                                let color = match entry.level {
                                    LogLevel::Info => ui.visuals().text_color(),
                                    LogLevel::Success => Color32::from_rgb(60, 190, 100),
                                    LogLevel::Error => Color32::from_rgb(230, 80, 80),
                                };
                                ui.label(RichText::new(&entry.message).monospace().color(color));
                            }
                        });
                });
            });
        });
    }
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

/// Parses a decimal or `0x`-prefixed hexadecimal address string.
pub fn parse_address(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(0);
    }
    if let Some(hex) = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|e| format!("Invalid hex address '{raw}': {e}"))
    } else {
        trimmed
            .parse::<u64>()
            .map_err(|e| format!("Invalid address '{raw}': {e}"))
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_flash(
    endpoint: SelectedEndpoint,
    protocol: GuiProtocol,
    target_chip: String,
    baud_rate: u32,
    connect_under_reset: bool,
    image: &FirmwareImage,
    options: &FlashOptions,
    tx: &Sender<WorkerEvent>,
    repaint_ctx: Option<&egui::Context>,
) -> Result<(FlashReport, &'static str), String> {
    let mut flasher: Box<dyn Flasher> = match endpoint {
        SelectedEndpoint::MockAvr => Box::new(MockFlasher::atmega328p()),
        SelectedEndpoint::Hardware(dev) => {
            let use_swd = match protocol {
                GuiProtocol::Swd => true,
                GuiProtocol::Stk500 => false,
                GuiProtocol::Auto => {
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
                "[{}] {}/{} bytes ({pct}%)",
                p.stage, p.bytes_processed, p.total_bytes
            ),
        };
        let _ = tx.send(WorkerEvent::Progress {
            fraction: p.fraction(),
            label,
        });
        if let Some(ctx) = repaint_ctx {
            ctx.request_repaint();
        }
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
    stub_override: Option<&Path>,
    app_name: String,
    target_chip: String,
    baud_rate: u32,
    endpoint: &SelectedEndpoint,
    protocol: GuiProtocol,
    base_address: u64,
    flash_options: FlashOptions,
) -> Result<ExportReport, String> {
    let stub_path = find_stub_binary(export_target, stub_override).map_err(|e| e.to_string())?;
    let fw_bytes = std::fs::read(firmware_path).map_err(|e| e.to_string())?;
    let format = detect_format(Some(firmware_path), &fw_bytes).ok_or_else(|| {
        format!(
            "Unsupported firmware format for '{}'",
            firmware_path.display()
        )
    })?;

    let filename = firmware_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("firmware")
        .to_string();
    let resolved_name = if app_name.is_empty() {
        firmware_path
            .file_stem()
            .and_then(|n| n.to_str())
            .unwrap_or("MicroDrop Firmware")
            .to_string()
    } else {
        app_name
    };

    let inferred_family = if !target_chip.is_empty() {
        infer_target_family(&target_chip)
    } else {
        match protocol {
            GuiProtocol::Stk500 => TargetFamily::Avr,
            GuiProtocol::Swd => TargetFamily::Stm32,
            GuiProtocol::Auto => match endpoint {
                SelectedEndpoint::MockAvr => TargetFamily::Avr,
                SelectedEndpoint::Hardware(dev) => {
                    dev.suggested_family.unwrap_or(TargetFamily::Generic)
                }
            },
        }
    };

    let mut config = StubConfig::new(resolved_name, filename, format);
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use super::*;

    #[test]
    fn embedded_icon_decodes_cleanly() {
        let icon = eframe::icon_data::from_png_bytes(crate::APP_ICON_PNG).unwrap();
        assert_eq!(icon.width, 128);
        assert_eq!(icon.height, 128);
        assert_eq!(icon.rgba.len(), 128 * 128 * 4);
    }

    #[test]
    fn parses_hex_and_decimal_base_addresses() {
        assert_eq!(parse_address("0x08000000").unwrap(), 0x0800_0000);
        assert_eq!(parse_address("0X1000").unwrap(), 0x1000);
        assert_eq!(parse_address("4096").unwrap(), 4096);
        assert_eq!(parse_address("").unwrap(), 0);
        assert!(parse_address("0xZZZZ").is_err());
    }

    #[test]
    fn headless_gui_loads_hex_and_flashes_mock_worker() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("microdrop-gui-test-{nanos}.hex"));
        fs::write(&path, ":04000000DEADBEEFC4\n:00000001FF\n").unwrap();

        let mut app = MicrodropApp::new_headless();
        // Force selection to MockAvr endpoint regardless of host hardware.
        app.selected_endpoint_idx = app
            .endpoints
            .iter()
            .position(|e| matches!(e, SelectedEndpoint::MockAvr))
            .unwrap();

        app.load_firmware(path.clone());
        assert!(app.loaded_image.is_some());
        assert_eq!(app.loaded_image.as_ref().unwrap().total_bytes(), 4);

        app.start_flash(None);
        assert!(app.busy);

        for _ in 0..100 {
            app.poll_worker();
            if !app.busy {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        assert!(!app.busy);
        assert!((app.progress_fraction - 1.0).abs() < f32::EPSILON);
        assert!(app
            .logs
            .iter()
            .any(|l| l.level == LogLevel::Success && l.message.contains("Flash succeeded")));

        let _ = fs::remove_file(&path);
    }
}
