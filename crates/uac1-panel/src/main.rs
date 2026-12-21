//! Standalone `eframe`/`egui` Control Panel GUI for `uac1-asio`.
//!
//! Launched by `IASIO::controlPanel()` (e.g. Ableton Live's "Hardware Setup"
//! button) or directly by the user. Communicates with `uac1_asio.dll` through:
//! - `Local\uac1_asio_telemetry_v1` (live L/R meters, latency/XRun stats, glitch-free Mix-In Gain)
//! - `%APPDATA%\uac1-asio\config.json` (atomic config persistence)
//! - `Local\uac1_asio_config_changed_v1` (triggers `kAsioResetRequest` in running DAW)

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::{Duration, Instant};

use eframe::egui::{self, Color32, CornerRadius, Margin, RichText, Stroke, Vec2};
use uac1_engine::{
    AudioEndpointInfo, DriverConfig, DriverState, EndpointFlow, EngineMode, PanelInstanceGuard,
    SharedTelemetryRegion, TELEMETRY_SHM_NAME, enumerate_endpoints, signal_config_changed,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::HSTRING;

const WINDOW_TITLE: &str = "UAC1 ASIO Control Panel";

// Dark pro-audio palette
const BG_WINDOW: Color32 = Color32::from_rgb(15, 19, 24);
const BG_CARD: Color32 = Color32::from_rgb(24, 30, 38);
const BORDER_CARD: Color32 = Color32::from_rgb(42, 51, 64);
const ACCENT: Color32 = Color32::from_rgb(45, 212, 191); // teal
const TEXT_MUTED: Color32 = Color32::from_rgb(148, 163, 184);
const STATUS_OK: Color32 = Color32::from_rgb(34, 197, 94);
const STATUS_WARN: Color32 = Color32::from_rgb(245, 158, 11);
const STATUS_ERR: Color32 = Color32::from_rgb(239, 68, 68);

fn focus_existing_window() {
    let title = HSTRING::from(WINDOW_TITLE);
    if let Ok(hwnd) = unsafe { FindWindowW(None, &title) }
        && !hwnd.is_invalid()
    {
        unsafe {
            let _ = ShowWindow(hwnd, SW_RESTORE);
            let _ = SetForegroundWindow(hwnd);
        }
    }
}

fn configure_theme(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG_WINDOW;
    visuals.window_fill = BG_WINDOW;
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(32, 40, 50);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(42, 52, 65);
    visuals.widgets.active.bg_fill = ACCENT;
    visuals.selection.bg_fill = Color32::from_rgb(25, 108, 100);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    ctx.set_visuals(visuals);
}

fn card_frame() -> egui::Frame {
    egui::Frame::new()
        .fill(BG_CARD)
        .stroke(Stroke::new(1.0, BORDER_CARD))
        .corner_radius(CornerRadius::same(8))
        .inner_margin(Margin::same(12))
}

fn peak_to_dbfs(peak: f32) -> f32 {
    if peak <= 1e-4 {
        -80.0
    } else {
        (20.0 * peak.log10()).max(-80.0)
    }
}

fn gain_to_db_string(gain: f32) -> String {
    if gain <= 1e-4 {
        "-inf dB".into()
    } else {
        format!("{:+.1} dB", 20.0 * gain.log10())
    }
}

fn device_label(ep: &AudioEndpointInfo) -> String {
    if ep.is_uac1_um2_match {
        format!("{} [UM2]", ep.friendly_name)
    } else {
        ep.friendly_name.clone()
    }
}

fn draw_meter_bar(ui: &mut egui::Ui, label: &str, peak: f32) {
    let db = peak_to_dbfs(peak);
    let norm = ((db + 60.0) / 60.0).clamp(0.0, 1.0);

    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            Vec2::new(42.0, 14.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.label(RichText::new(label).monospace().size(11.0).color(TEXT_MUTED));
            },
        );

        let bar_w = (ui.available_width() - 56.0).max(80.0);
        let (rect, _) = ui.allocate_exact_size(Vec2::new(bar_w, 10.0), egui::Sense::hover());
        let painter = ui.painter();
        painter.rect_filled(rect, CornerRadius::same(3), Color32::from_rgb(16, 20, 26));

        if norm > 0.001 {
            let fill_w = rect.width() * norm;
            let fill_rect = egui::Rect::from_min_size(rect.min, Vec2::new(fill_w, rect.height()));
            let color = if db > -3.0 {
                STATUS_ERR
            } else if db > -12.0 {
                STATUS_WARN
            } else {
                STATUS_OK
            };
            painter.rect_filled(fill_rect, CornerRadius::same(3), color);
        }

        let db_text = if db <= -60.0 {
            "  -inf".to_string()
        } else {
            format!("{db:>5.1}")
        };
        ui.label(RichText::new(db_text).monospace().size(11.0).color(TEXT_MUTED));
    });
}

struct PanelApp {
    saved_config: DriverConfig,
    draft_config: DriverConfig,
    capture_devices: Vec<AudioEndpointInfo>,
    render_devices: Vec<AudioEndpointInfo>,
    shm: Option<SharedTelemetryRegion>,
    last_shm_probe: Instant,
    meter_in_l: f32,
    meter_in_r: f32,
    meter_out_l: f32,
    meter_out_r: f32,
    toast: Option<(String, Instant)>,
}

impl PanelApp {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_theme(&cc.egui_ctx);
        let config = DriverConfig::load_from(&DriverConfig::default_path());
        let capture_devices = enumerate_endpoints(EndpointFlow::Capture).unwrap_or_default();
        let render_devices = enumerate_endpoints(EndpointFlow::Render).unwrap_or_default();
        let shm = SharedTelemetryRegion::open_existing(TELEMETRY_SHM_NAME);

        Self {
            saved_config: config.clone(),
            draft_config: config,
            capture_devices,
            render_devices,
            shm,
            last_shm_probe: Instant::now(),
            meter_in_l: 0.0,
            meter_in_r: 0.0,
            meter_out_l: 0.0,
            meter_out_r: 0.0,
            toast: None,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn refresh_devices(&mut self) {
        self.capture_devices = enumerate_endpoints(EndpointFlow::Capture).unwrap_or_default();
        self.render_devices = enumerate_endpoints(EndpointFlow::Render).unwrap_or_default();
        self.set_toast("Audio devices refreshed");
    }

    fn poll_shm(&mut self) {
        if let Some(ref region) = self.shm {
            if region.owner_pid() == 0 {
                // Re-probe periodically in case a new host process took ownership.
                if self.last_shm_probe.elapsed() >= Duration::from_millis(500) {
                    self.last_shm_probe = Instant::now();
                    self.shm = SharedTelemetryRegion::open_existing(TELEMETRY_SHM_NAME);
                }
            }
        } else if self.last_shm_probe.elapsed() >= Duration::from_millis(500) {
            self.last_shm_probe = Instant::now();
            self.shm = SharedTelemetryRegion::open_existing(TELEMETRY_SHM_NAME);
        }
    }

    fn structural_dirty(&self) -> bool {
        self.draft_config.input_device_id != self.saved_config.input_device_id
            || self.draft_config.output_device_id != self.saved_config.output_device_id
            || self.draft_config.mode != self.saved_config.mode
            || self.draft_config.sample_rate != self.saved_config.sample_rate
            || self.draft_config.buffer_multiplier != self.saved_config.buffer_multiplier
            || self.draft_config.mix_in.enabled != self.saved_config.mix_in.enabled
            || self.draft_config.mix_in.loopback_device_id
                != self.saved_config.mix_in.loopback_device_id
    }

    fn save_and_reload(&mut self) {
        let path = DriverConfig::default_path();
        match self.draft_config.save_to(&path) {
            Ok(()) => {
                self.saved_config = self.draft_config.clone();
                if let Some(ref region) = self.shm {
                    region
                        .telemetry()
                        .set_live_mix_gain(self.draft_config.mix_in.gain);
                }
                if signal_config_changed() {
                    self.set_toast("Saved — signaled DAW to reload driver");
                } else {
                    self.set_toast("Saved to config.json (takes effect on next DAW launch)");
                }
            }
            Err(e) => {
                self.set_toast(format!("Save failed: {e}"));
            }
        }
    }

    fn persist_gain_only(&mut self) {
        self.saved_config.mix_in.gain = self.draft_config.mix_in.gain;
        let _ = self.saved_config.save_to(&DriverConfig::default_path());
    }

    fn base_period_frames(&self) -> u32 {
        match (self.draft_config.mode, self.draft_config.sample_rate) {
            (EngineMode::Shared, _) => 480,
            (EngineMode::Exclusive, 44_100) => 441,
            (EngineMode::Exclusive, _) => 144,
        }
    }

    fn draw_header(&self, ui: &mut egui::Ui, snap_state: Option<(DriverState, EngineMode, u32, u32)>) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("UAC1 ASIO")
                        .size(20.0)
                        .strong()
                        .color(Color32::WHITE),
                );
                let subtitle = match snap_state {
                    Some((_, mode, sr, cb)) if sr > 0 => {
                        let mode_s = match mode {
                            EngineMode::Exclusive => "Exclusive",
                            EngineMode::Shared => "Shared",
                        };
                        format!("{mode_s} · {} kHz · {cb} samples", sr as f32 / 1000.0)
                    }
                    _ => "Behringer UM2 / USB Audio CODEC".into(),
                };
                ui.label(RichText::new(subtitle).size(12.0).color(TEXT_MUTED));
            });

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let (pill_text, pill_color) = match snap_state {
                    Some((DriverState::Running, _, _, _)) => ("STREAMING", STATUS_OK),
                    Some((DriverState::Starting, _, _, _)) => ("STARTING", ACCENT),
                    Some((DriverState::Invalidated, _, _, _)) => ("INVALIDATED", STATUS_WARN),
                    Some((DriverState::Stopped, _, _, _)) => ("IDLE", TEXT_MUTED),
                    None => ("NOT LOADED", Color32::from_rgb(100, 116, 139)),
                };
                egui::Frame::new()
                    .fill(pill_color.gamma_multiply(0.18))
                    .stroke(Stroke::new(1.0, pill_color))
                    .corner_radius(CornerRadius::same(12))
                    .inner_margin(Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.label(RichText::new(pill_text).size(11.0).strong().color(pill_color));
                    });
            });
        });
    }

    fn draw_devices_and_engine_card(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(RichText::new("Audio Engine").strong().color(Color32::WHITE));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("Refresh Devices").clicked() {
                        self.refresh_devices();
                    }
                });
            });
            ui.add_space(6.0);

            egui::Grid::new("engine_grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    // Input device
                    ui.label(RichText::new("Input").color(TEXT_MUTED));
                    let selected_in = self
                        .draft_config
                        .input_device_id
                        .as_deref()
                        .and_then(|id| self.capture_devices.iter().find(|e| e.id == id))
                        .map(device_label)
                        .unwrap_or_else(|| "Auto-detect UM2 (USB Audio CODEC)".into());
                    egui::ComboBox::from_id_salt("in_device_combo")
                        .width(310.0)
                        .selected_text(selected_in)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft_config.input_device_id,
                                None,
                                "Auto-detect UM2 (USB Audio CODEC)",
                            );
                            for ep in &self.capture_devices {
                                ui.selectable_value(
                                    &mut self.draft_config.input_device_id,
                                    Some(ep.id.clone()),
                                    device_label(ep),
                                );
                            }
                        });
                    ui.end_row();

                    // Output device
                    ui.label(RichText::new("Output").color(TEXT_MUTED));
                    let selected_out = self
                        .draft_config
                        .output_device_id
                        .as_deref()
                        .and_then(|id| self.render_devices.iter().find(|e| e.id == id))
                        .map(device_label)
                        .unwrap_or_else(|| "Auto-detect UM2 (USB Audio CODEC)".into());
                    egui::ComboBox::from_id_salt("out_device_combo")
                        .width(310.0)
                        .selected_text(selected_out)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.draft_config.output_device_id,
                                None,
                                "Auto-detect UM2 (USB Audio CODEC)",
                            );
                            for ep in &self.render_devices {
                                ui.selectable_value(
                                    &mut self.draft_config.output_device_id,
                                    Some(ep.id.clone()),
                                    device_label(ep),
                                );
                            }
                        });
                    ui.end_row();

                    // Mode toggle
                    ui.label(RichText::new("Mode").color(TEXT_MUTED));
                    ui.vertical(|ui| {
                        ui.horizontal(|ui| {
                            ui.selectable_value(
                                &mut self.draft_config.mode,
                                EngineMode::Exclusive,
                                "Exclusive (Low Latency)",
                            );
                            ui.selectable_value(
                                &mut self.draft_config.mode,
                                EngineMode::Shared,
                                "Shared (10 ms Non-Excl)",
                            );
                        });
                        let mode_hint = match self.draft_config.mode {
                            EngineMode::Exclusive => {
                                "Locks the UM2 for lowest latency (3 ms @ 48 kHz). Enable Loopback Mode below to hear YouTube/desktop audio simultaneously."
                            }
                            EngineMode::Shared => {
                                "Shares the UM2 with Windows natively (no virtual output needed), at a fixed 10 ms buffer."
                            }
                        };
                        ui.label(RichText::new(mode_hint).size(11.0).color(TEXT_MUTED));
                    });
                    ui.end_row();

                    // Sample rate
                    ui.label(RichText::new("Sample Rate").color(TEXT_MUTED));
                    if self.draft_config.mode == EngineMode::Exclusive {
                        ui.horizontal(|ui| {
                            ui.selectable_value(
                                &mut self.draft_config.sample_rate,
                                48_000,
                                "48000 Hz (3.0 ms)",
                            );
                            ui.selectable_value(
                                &mut self.draft_config.sample_rate,
                                44_100,
                                "44100 Hz (10.0 ms)",
                            );
                        });
                    } else {
                        ui.label(
                            RichText::new("Follows Windows Shared mix format")
                                .size(12.0)
                                .color(TEXT_MUTED),
                        );
                    }
                    ui.end_row();

                    // Buffer size (samples)
                    ui.label(RichText::new("Buffer (samples)").color(TEXT_MUTED));
                    let base = self.base_period_frames();
                    let rate = if self.draft_config.mode == EngineMode::Shared {
                        48_000
                    } else {
                        self.draft_config.sample_rate
                    };
                    ui.horizontal_wrapped(|ui| {
                        for m in 1_u32..=4 {
                            let frames = base * m;
                            let ms = frames as f64 * 1000.0 / rate as f64;
                            ui.selectable_value(
                                &mut self.draft_config.buffer_multiplier,
                                m,
                                format!("{frames} ({ms:.1}ms)"),
                            );
                        }
                    });
                    ui.end_row();
                });
        });
    }

    fn draw_practice_mode_card(&mut self, ui: &mut egui::Ui) {
        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.label(
                RichText::new("Loopback Mode (Desktop Audio Mix-In)")
                    .strong()
                    .color(Color32::WHITE),
            );
            ui.add_space(4.0);

            if self.draft_config.mode == EngineMode::Shared {
                ui.label(
                    RichText::new(
                        "Not needed in Shared Mode — Windows already mixes desktop audio into the UM2 natively at 10 ms latency. Switch to Exclusive Mode above for 3 ms latency with Loopback Mode.",
                    )
                    .size(12.0)
                    .color(TEXT_MUTED),
                );
                return;
            }

            ui.label(
                RichText::new(
                    "Captures desktop audio (YouTube, Spotify, backing tracks) from a secondary/virtual output and mixes it directly into the UM2's 3 ms Exclusive output — keeping low DAW monitoring latency.",
                )
                .size(11.5)
                .color(TEXT_MUTED),
            );
            ui.add_space(4.0);

            ui.checkbox(&mut self.draft_config.mix_in.enabled, "Enable Loopback Mode");
            ui.add_space(4.0);

            ui.add_enabled_ui(self.draft_config.mix_in.enabled, |ui| {
                egui::Grid::new("mixin_grid")
                    .num_columns(2)
                    .spacing([12.0, 8.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Loopback").color(TEXT_MUTED));
                        let selected_lb = self
                            .draft_config
                            .mix_in
                            .loopback_device_id
                            .as_deref()
                            .and_then(|id| {
                                self.render_devices
                                    .iter()
                                    .find(|e| e.id == id || e.friendly_name.contains(id))
                            })
                            .map(device_label)
                            .unwrap_or_else(|| "Select virtual/secondary output...".into());
                        egui::ComboBox::from_id_salt("loopback_combo")
                            .width(300.0)
                            .selected_text(selected_lb)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut self.draft_config.mix_in.loopback_device_id,
                                    None,
                                    "(None)",
                                );
                                for ep in &self.render_devices {
                                    // Hide the selected UM2 output so users don't loopback onto itself.
                                    let is_um2_out = match self.draft_config.output_device_id {
                                        Some(ref oid) => ep.id == *oid,
                                        None => ep.is_uac1_um2_match,
                                    };
                                    if !is_um2_out {
                                        ui.selectable_value(
                                            &mut self.draft_config.mix_in.loopback_device_id,
                                            Some(ep.id.clone()),
                                            device_label(ep),
                                        );
                                    }
                                }
                            });
                        ui.end_row();

                        ui.label(RichText::new("Live Gain").color(TEXT_MUTED));
                        ui.horizontal(|ui| {
                            let resp = ui.add(
                                egui::Slider::new(&mut self.draft_config.mix_in.gain, 0.0..=2.0)
                                    .show_value(false),
                            );
                            if resp.changed()
                                && let Some(ref region) = self.shm
                            {
                                region
                                    .telemetry()
                                    .set_live_mix_gain(self.draft_config.mix_in.gain);
                            }
                            if resp.drag_stopped() {
                                self.persist_gain_only();
                            }
                            ui.label(
                                RichText::new(format!(
                                    "{:>3.0}% ({})",
                                    self.draft_config.mix_in.gain * 100.0,
                                    gain_to_db_string(self.draft_config.mix_in.gain)
                                ))
                                .monospace()
                                .size(12.0)
                                .color(Color32::WHITE),
                            );
                        });
                        ui.end_row();
                    });

                ui.add_space(2.0);
                ui.label(
                    RichText::new(
                        "Tip: Set that same device as Windows' default Output so YouTube/Spotify route into the UM2.",
                    )
                    .size(11.0)
                    .color(TEXT_MUTED),
                );
            });
        });
    }

    fn draw_diagnostics_card(&mut self, ui: &mut egui::Ui) {
        let snap = self.shm.as_ref().map(|r| r.telemetry().snapshot());

        if let Some(s) = snap {
            const DECAY: f32 = 0.85;
            self.meter_in_l = s.peak_in_l.max(self.meter_in_l * DECAY);
            self.meter_in_r = s.peak_in_r.max(self.meter_in_r * DECAY);
            self.meter_out_l = s.peak_out_l.max(self.meter_out_l * DECAY);
            self.meter_out_r = s.peak_out_r.max(self.meter_out_r * DECAY);
        } else {
            self.meter_in_l = 0.0;
            self.meter_in_r = 0.0;
            self.meter_out_l = 0.0;
            self.meter_out_r = 0.0;
        }

        card_frame().show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Live Diagnostics")
                        .strong()
                        .color(Color32::WHITE),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let enabled = self.shm.is_some();
                    if ui
                        .add_enabled(enabled, egui::Button::new("Reset Stats"))
                        .clicked()
                        && let Some(ref region) = self.shm
                    {
                        region.telemetry().reset_stats();
                    }
                });
            });
            ui.add_space(6.0);

            draw_meter_bar(ui, "IN  1", self.meter_in_l);
            draw_meter_bar(ui, "IN  2", self.meter_in_r);
            ui.add_space(2.0);
            draw_meter_bar(ui, "OUT L", self.meter_out_l);
            draw_meter_bar(ui, "OUT R", self.meter_out_r);

            ui.add_space(8.0);
            if let Some(s) = snap {
                let dmin = s
                    .callback_delta_min_us
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "-".into());
                let sr = s.sample_rate.max(1) as f64;
                let in_ms = s.input_latency_frames as f64 * 1000.0 / sr;
                let out_ms = s.output_latency_frames as f64 * 1000.0 / sr;
                let total_xruns = s.capture_xruns + s.render_xruns + s.loopback_xruns;
                let xrun_color = if total_xruns == 0 {
                    STATUS_OK
                } else {
                    STATUS_WARN
                };

                egui::Grid::new("diag_grid")
                    .num_columns(2)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        ui.label(RichText::new("Latency (in / out)").color(TEXT_MUTED).size(12.0));
                        ui.label(
                            RichText::new(format!(
                                "{in_ms:.2} ms ({}) / {out_ms:.2} ms ({})",
                                s.input_latency_frames, s.output_latency_frames
                            ))
                            .monospace()
                            .size(12.0),
                        );
                        ui.end_row();

                        ui.label(RichText::new("Callback delta").color(TEXT_MUTED).size(12.0));
                        ui.label(
                            RichText::new(format!(
                                "{dmin} / {:.0} / {} us",
                                s.callback_delta_avg_us, s.callback_delta_max_us
                            ))
                            .monospace()
                            .size(12.0),
                        );
                        ui.end_row();

                        ui.label(RichText::new("DSP exec time").color(TEXT_MUTED).size(12.0));
                        ui.label(
                            RichText::new(format!(
                                "{:.1} / {} us",
                                s.callback_exec_avg_us, s.callback_exec_max_us
                            ))
                            .monospace()
                            .size(12.0),
                        );
                        ui.end_row();

                        ui.label(RichText::new("XRuns (cap / ren / lb)").color(TEXT_MUTED).size(12.0));
                        ui.label(
                            RichText::new(format!(
                                "{} (d={} o={} u={} t={}) / {} / {}",
                                s.capture_xruns,
                                s.capture_discontinuities,
                                s.capture_overruns,
                                s.capture_underflows,
                                s.capture_drift_trims,
                                s.render_xruns,
                                s.loopback_xruns
                            ))
                            .monospace()
                            .size(12.0)
                            .color(xrun_color),
                        );
                        ui.end_row();

                        ui.label(RichText::new("Loopback stream").color(TEXT_MUTED).size(12.0));
                        ui.label(
                            RichText::new(if s.mix_in_active { "ACTIVE" } else { "OFF" })
                                .monospace()
                                .size(12.0)
                                .color(if s.mix_in_active { STATUS_OK } else { TEXT_MUTED }),
                        );
                        ui.end_row();
                    });
            } else {
                ui.label(
                    RichText::new(
                        "Open Ableton Live (or another DAW) with UAC1 ASIO selected to view live telemetry.",
                    )
                    .size(12.0)
                    .color(TEXT_MUTED),
                );
            }
        });
    }

    fn draw_footer(&mut self, ui: &mut egui::Ui) {
        let dirty = self.structural_dirty();
        ui.horizontal(|ui| {
            if ui.add_enabled(dirty, egui::Button::new("Revert")).clicked() {
                self.draft_config = self.saved_config.clone();
                self.set_toast("Reverted unsaved changes");
            }
            if ui.button("Defaults").clicked() {
                self.draft_config = DriverConfig::default();
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let btn = egui::Button::new(
                    RichText::new("Apply & Reload Driver")
                        .strong()
                        .color(if dirty { Color32::BLACK } else { TEXT_MUTED }),
                )
                .fill(if dirty {
                    ACCENT
                } else {
                    Color32::from_rgb(35, 42, 52)
                });
                if ui.add_enabled(dirty, btn).clicked() {
                    self.save_and_reload();
                }
            });
        });

        if let Some((ref msg, when)) = self.toast {
            if when.elapsed() < Duration::from_secs(4) {
                ui.add_space(4.0);
                ui.label(RichText::new(msg).size(11.0).color(ACCENT));
            } else {
                self.toast = None;
            }
        }
    }
}

impl eframe::App for PanelApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.poll_shm();

        let snap_state = self.shm.as_ref().and_then(|r| {
            if r.owner_pid() == 0 {
                None
            } else {
                let s = r.telemetry().snapshot();
                Some((s.state, r.active_mode(), s.sample_rate, s.callback_frames))
            }
        });
        let active = matches!(snap_state, Some((DriverState::Running, _, _, _)));

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG_WINDOW)
                    .inner_margin(Margin::same(16)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::vertical().show(ui, |ui| {
                    self.draw_header(ui, snap_state);
                    ui.add_space(12.0);
                    self.draw_devices_and_engine_card(ui);
                    ui.add_space(10.0);
                    self.draw_practice_mode_card(ui);
                    ui.add_space(10.0);
                    self.draw_diagnostics_card(ui);
                    ui.add_space(12.0);
                    self.draw_footer(ui);
                });
            });

        let repaint_ms = if active { 33 } else { 500 };
        ui.ctx()
            .request_repaint_after(Duration::from_millis(repaint_ms));
    }
}

fn main() -> eframe::Result<()> {
    let guard = PanelInstanceGuard::acquire().ok();
    if guard.as_ref().is_some_and(|g| g.already_running) {
        focus_existing_window();
        return Ok(());
    }

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([520.0, 680.0])
            .with_min_inner_size([480.0, 580.0])
            .with_title(WINDOW_TITLE),
        ..Default::default()
    };

    eframe::run_native(
        WINDOW_TITLE,
        options,
        Box::new(|cc| Ok(Box::new(PanelApp::new(cc)))),
    )
}
