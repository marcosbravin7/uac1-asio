//! Phase 0 benchmark CLI verifying rock-solid 3 ms full-duplex WASAPI Exclusive
//! audio on UAC1 interfaces such as the Behringer U-Phoria UM2.

use std::f64::consts::TAU;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use clap::{Parser, ValueEnum};
use uac1_engine::{
    AudioBackend, AudioCallback, DriverState, EndpointFlow, MixInStreamConfig, StreamConfig,
    StreamEvents, TelemetrySink, WasapiExclusiveBackend, WasapiSharedBackend, enumerate_endpoints,
    resolve_endpoint,
};

/// Phase 0 3 ms full-duplex WASAPI Exclusive benchmark for `uac1-asio`.
#[derive(Debug, Parser)]
#[command(name = "uac1-bench", version, about)]
struct Cli {
    /// List all active Capture and Render endpoints and probe Exclusive capabilities.
    #[arg(long)]
    list: bool,

    /// Benchmark duration in seconds.
    #[arg(long, default_value_t = 15)]
    duration: u64,

    /// Sample rate in Hz (48000 or 44100).
    #[arg(long, default_value_t = 48_000)]
    sample_rate: u32,

    /// Multiplier over the aligned hardware Exclusive period (1..=4).
    #[arg(long, default_value_t = 1)]
    buffer_multiplier: u32,

    /// Processing mode for the full-duplex stream.
    #[arg(long, value_enum, default_value_t = BenchMode::Passthrough)]
    mode: BenchMode,

    /// Output gain for passthrough mode (clamped to 0.0..=1.0).
    #[arg(long, default_value_t = 1.0)]
    gain: f32,

    /// Optional explicit Capture endpoint ID or name substring.
    #[arg(long)]
    input: Option<String>,

    /// Optional explicit Render endpoint ID or name substring.
    #[arg(long)]
    output: Option<String>,

    /// Optional secondary/virtual Render endpoint ID or name substring for Practice Mode loopback mix-in.
    #[arg(long)]
    mix_in: Option<String>,

    /// Linear gain for Practice Mode desktop loopback mix-in (clamped to 0.0..=2.0).
    #[arg(long, default_value_t = 0.75)]
    mix_gain: f32,

    /// In passthrough mode, mirror input channel 1 (Mic/Line) or 2 (Inst) to both L & R outputs.
    #[arg(long)]
    mono_in: Option<u8>,

    /// Use optional WASAPI Shared Mode fallback (10 ms non-exclusive) instead of Exclusive.
    #[arg(long)]
    shared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BenchMode {
    /// Live input -> output monitoring scaled by `--gain`.
    Passthrough,
    /// Phase-continuous -12 dBFS 440 Hz sine wave (makes dropouts immediately audible).
    Tone,
    /// Outputs silence while still running full-duplex capture (quiet stress test).
    Silence,
}

struct BenchCallback {
    mode: BenchMode,
    gain: f32,
    mono_in: Option<usize>,
    phase: f64,
    phase_inc: f64,
}

impl BenchCallback {
    fn new(mode: BenchMode, gain: f32, mono_in: Option<u8>, sample_rate: u32) -> Self {
        const TONE_HZ: f64 = 440.0;
        Self {
            mode,
            gain: gain.clamp(0.0, 1.0),
            mono_in: mono_in.map(|ch| (ch - 1) as usize),
            phase: 0.0,
            phase_inc: TAU * TONE_HZ / sample_rate as f64,
        }
    }
}

impl AudioCallback for BenchCallback {
    #[inline]
    fn process(&mut self, input_i16: &[i16], output_i16: &mut [i16], frames: usize) {
        let samples = frames * 2;
        match self.mode {
            BenchMode::Passthrough => {
                if let Some(ch) = self.mono_in {
                    for (dst, src) in output_i16[..samples]
                        .as_chunks_mut::<2>()
                        .0
                        .iter_mut()
                        .zip(input_i16[..samples].as_chunks::<2>().0)
                    {
                        let raw = src[ch];
                        let s = if (self.gain - 1.0).abs() < f32::EPSILON {
                            raw
                        } else {
                            (raw as f32 * self.gain)
                                .round()
                                .clamp(i16::MIN as f32, i16::MAX as f32) as i16
                        };
                        dst[0] = s;
                        dst[1] = s;
                    }
                } else if (self.gain - 1.0).abs() < f32::EPSILON {
                    output_i16[..samples].copy_from_slice(&input_i16[..samples]);
                } else {
                    for (dst, &src) in output_i16[..samples]
                        .iter_mut()
                        .zip(&input_i16[..samples])
                    {
                        let scaled = (src as f32 * self.gain).round();
                        *dst = scaled.clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                    }
                }
            }
            BenchMode::Tone => {
                // -12 dBFS ~= 0.2512 full scale
                const AMP: f64 = 8_231.0;
                for pair in output_i16[..samples].as_chunks_mut::<2>().0 {
                    let s = (self.phase.sin() * AMP).round() as i16;
                    pair[0] = s;
                    pair[1] = s;
                    self.phase += self.phase_inc;
                    if self.phase >= TAU {
                        self.phase -= TAU;
                    }
                }
            }
            BenchMode::Silence => {
                output_i16[..samples].fill(0);
            }
        }
    }
}

struct BenchEvents {
    invalidated: AtomicBool,
    failed: AtomicBool,
}

impl BenchEvents {
    fn new() -> Self {
        Self {
            invalidated: AtomicBool::new(false),
            failed: AtomicBool::new(false),
        }
    }
}

impl StreamEvents for BenchEvents {
    fn on_device_invalidated(&self) {
        self.invalidated.store(true, Ordering::Release);
    }

    fn on_error(&self, _message: &str) {
        self.failed.store(true, Ordering::Release);
    }
}

fn peak_to_dbfs(peak: f32) -> f32 {
    if peak <= 1e-6 {
        -120.0
    } else {
        20.0 * peak.log10()
    }
}

fn print_endpoints(flow: EndpointFlow) -> Result<(), String> {
    let eps = enumerate_endpoints(flow).map_err(|e| e.to_string())?;
    println!("=== {} Endpoints ({}) ===", flow.label(), eps.len());
    for (idx, ep) in eps.iter().enumerate() {
        let tag = if ep.is_uac1_um2_match {
            " [UM2 AUTO]"
        } else {
            ""
        };
        println!("  [{idx}] {}{tag}", ep.friendly_name);
        println!("      ID:            {}", ep.id);
        if !ep.instance_id.is_empty() {
            println!("      Instance:      {}", ep.instance_id);
        }
        println!(
            "      Periods:       min={:.2} ms  default={:.2} ms",
            ep.min_period_ms(),
            ep.default_period_ms()
        );
        println!(
            "      Excl 16-bit:   48k={}  44.1k={}",
            if ep.supports_exclusive_48k_16bit {
                "YES"
            } else {
                "no"
            },
            if ep.supports_exclusive_44k1_16bit {
                "YES"
            } else {
                "no"
            }
        );
    }
    println!();
    Ok(())
}

fn run_benchmark(cli: &Cli) -> Result<ExitCode, String> {
    if cli.sample_rate != 48_000 && cli.sample_rate != 44_100 {
        return Err(format!(
            "unsupported sample rate {} Hz (use 48000 or 44100)",
            cli.sample_rate
        ));
    }
    if !(1..=4).contains(&cli.buffer_multiplier) {
        return Err(format!(
            "buffer_multiplier must be in 1..=4 (got {})",
            cli.buffer_multiplier
        ));
    }

    if let Some(ch) = cli.mono_in
        && ch != 1
        && ch != 2
    {
        return Err(format!("--mono-in must be 1 or 2 (got {ch})"));
    }

    let capture_ep =
        resolve_endpoint(EndpointFlow::Capture, cli.input.as_deref()).map_err(|e| e.to_string())?;
    let render_ep =
        resolve_endpoint(EndpointFlow::Render, cli.output.as_deref()).map_err(|e| e.to_string())?;

    let mix_in_ep = if let Some(ref filter) = cli.mix_in {
        let ep = resolve_endpoint(EndpointFlow::Render, Some(filter)).map_err(|e| e.to_string())?;
        if ep.id.eq_ignore_ascii_case(&render_ep.id) {
            return Err(format!(
                "--mix-in resolved to the same device as --output ('{}'); pick a secondary/virtual playback device",
                render_ep.friendly_name
            ));
        }
        Some(ep)
    } else {
        None
    };

    let mix_gain = cli.mix_gain.clamp(0.0, 2.0);
    println!("uac1-bench — Phase 0/2 Full-Duplex WASAPI Exclusive Benchmark");
    println!("  Capture:           {}", capture_ep.friendly_name);
    println!("  Render:            {}", render_ep.friendly_name);
    if let Some(ref ep) = mix_in_ep {
        println!("  Mix-In (Loopback): {} (gain={mix_gain:.2})", ep.friendly_name);
    }
    println!(
        "  Mode:              {:?} (gain={:.2}{})",
        cli.mode,
        cli.gain.clamp(0.0, 1.0),
        cli.mono_in
            .map(|c| format!(", mono-in={c}"))
            .unwrap_or_default()
    );
    println!("  Requested:         {} Hz, 16-bit PCM, 2ch, mult={}x", cli.sample_rate, cli.buffer_multiplier);
    println!("  Duration:          {} s", cli.duration);
    println!();

    let telemetry = TelemetrySink::local();
    let events = Arc::new(BenchEvents::new());
    let callback = BenchCallback::new(cli.mode, cli.gain, cli.mono_in, cli.sample_rate);
    let mut excl_backend = WasapiExclusiveBackend::default();
    let mut shared_backend = WasapiSharedBackend::default();

    let mix_in_cfg = if cli.shared {
        None
    } else {
        mix_in_ep.as_ref().map(|ep| MixInStreamConfig {
            loopback_device_id: ep.id.clone(),
            initial_gain: mix_gain,
        })
    };
    let stream_cfg = StreamConfig {
        capture_device_id: capture_ep.id,
        render_device_id: render_ep.id,
        sample_rate: cli.sample_rate,
        buffer_multiplier: cli.buffer_multiplier,
        mix_in: mix_in_cfg,
    };

    let info = if cli.shared {
        shared_backend
            .start(
                stream_cfg,
                callback,
                telemetry.clone(),
                Arc::clone(&events) as Arc<dyn StreamEvents>,
            )
            .map_err(|e| e.to_string())?
    } else {
        excl_backend
            .start(
                stream_cfg,
                callback,
                telemetry.clone(),
                Arc::clone(&events) as Arc<dyn StreamEvents>,
            )
            .map_err(|e| e.to_string())?
    };

    let nominal_period_us = info.hw_period_frames as f64 * 1_000_000.0 / info.sample_rate as f64;
    let hw_period_ms = nominal_period_us / 1_000.0;
    let cb_ms = info.callback_frames as f64 * 1_000.0 / info.sample_rate as f64;

    println!("Stream started:");
    println!(
        "  HW Capture buf:    {} frames ({:.2} ms)",
        info.capture_buffer_frames,
        info.capture_buffer_frames as f64 * 1000.0 / info.sample_rate as f64
    );
    println!(
        "  HW Render buf:     {} frames ({:.2} ms)",
        info.render_buffer_frames, hw_period_ms
    );
    println!(
        "  Callback block:    {} frames ({:.2} ms)",
        info.callback_frames, cb_ms
    );
    println!(
        "  Est. round-trip:   {:.2} ms (in={} fr + out={} fr, excl. ~1 ms USB framing)",
        info.estimated_roundtrip_ms, info.input_latency_frames, info.output_latency_frames
    );
    println!();

    let start = Instant::now();
    let total = Duration::from_secs(cli.duration);
    let mut next_tick = start + Duration::from_secs(1);

    while start.elapsed() < total {
        if events.invalidated.load(Ordering::Acquire) || events.failed.load(Ordering::Acquire) {
            break;
        }
        let now = Instant::now();
        if now < next_tick {
            let sleep_for = (next_tick - now).min(total.saturating_sub(start.elapsed()));
            thread::sleep(sleep_for);
        }
        next_tick += Duration::from_secs(1);

        let snap = telemetry.snapshot();
        let elapsed_s = start.elapsed().as_secs().min(cli.duration);
        let dmin = snap
            .callback_delta_min_us
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into());
        let lb_status = if mix_in_ep.is_some() {
            format!(
                " | lb={}({})",
                if snap.mix_in_active { "ON" } else { "off" },
                snap.loopback_xruns
            )
        } else {
            String::new()
        };
        println!(
            "[{elapsed_s:>2}/{:>2}s] cb={:<6} | delta={}/{:.0}/{} us | exec={:.0}/{} us | pk={:.0}/{:.0} dBFS | cap={}(d/o/u/t={}/{}/{}/{}) ren={}{lb_status}",
            cli.duration,
            snap.total_callbacks,
            dmin,
            snap.callback_delta_avg_us,
            snap.callback_delta_max_us,
            snap.callback_exec_avg_us,
            snap.callback_exec_max_us,
            peak_to_dbfs(snap.peak_in_l.max(snap.peak_in_r)),
            peak_to_dbfs(snap.peak_out_l.max(snap.peak_out_r)),
            snap.capture_xruns,
            snap.capture_discontinuities,
            snap.capture_overruns,
            snap.capture_underflows,
            snap.capture_drift_trims,
            snap.render_xruns,
        );
    }

    if cli.shared {
        let _ = shared_backend.stop();
    } else {
        let _ = excl_backend.stop();
    }
    let final_snap = telemetry.snapshot();
    let total_xruns = final_snap.capture_xruns + final_snap.render_xruns;
    let invalidated = events.invalidated.load(Ordering::Acquire)
        || final_snap.state == DriverState::Invalidated;
    let failed = events.failed.load(Ordering::Acquire);

    let max_jitter_us = final_snap
        .callback_delta_min_us
        .map(|dmin| {
            let lo = (nominal_period_us - dmin as f64).abs();
            let hi = (final_snap.callback_delta_max_us as f64 - nominal_period_us).abs();
            lo.max(hi)
        })
        .unwrap_or(0.0);

    let verdict = if invalidated || failed || final_snap.total_callbacks == 0 {
        "FAIL"
    } else if total_xruns == 0 && max_jitter_us < nominal_period_us * 0.5 {
        "PASS"
    } else {
        "WARN"
    };

    println!();
    println!("=== Summary ===");
    println!("  Total callbacks:   {}", final_snap.total_callbacks);
    println!("  Nominal period:    {:.0} us ({:.2} ms)", nominal_period_us, hw_period_ms);
    println!(
        "  Delta (min/avg/max): {} / {:.1} / {} us  (max jitter: {:.0} us)",
        final_snap
            .callback_delta_min_us
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        final_snap.callback_delta_avg_us,
        final_snap.callback_delta_max_us,
        max_jitter_us
    );
    println!(
        "  Exec  (avg/max):   {:.1} / {} us",
        final_snap.callback_exec_avg_us, final_snap.callback_exec_max_us
    );
    println!(
        "  Capture XRuns:     {} (disc={} ovr={} und={} trim={})",
        final_snap.capture_xruns,
        final_snap.capture_discontinuities,
        final_snap.capture_overruns,
        final_snap.capture_underflows,
        final_snap.capture_drift_trims,
    );
    println!(
        "  Capture RB depth:  {}..{} frames",
        final_snap
            .capture_rb_min_frames
            .map(|v| v.to_string())
            .unwrap_or_else(|| "-".into()),
        final_snap.capture_rb_max_frames
    );
    println!("  Render XRuns:      {}", final_snap.render_xruns);
    if mix_in_ep.is_some() {
        println!("  Loopback XRuns:    {}", final_snap.loopback_xruns);
    }
    if invalidated {
        println!("  Event:             device was invalidated during run");
    }
    if failed {
        println!("  Event:             fatal stream error occurred");
    }
    println!("  Verdict:           {verdict}");

    Ok(if verdict == "FAIL" {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    })
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.list {
        let mut ok = true;
        if let Err(e) = print_endpoints(EndpointFlow::Capture) {
            eprintln!("error listing capture endpoints: {e}");
            ok = false;
        }
        if let Err(e) = print_endpoints(EndpointFlow::Render) {
            eprintln!("error listing render endpoints: {e}");
            ok = false;
        }
        return if ok {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }

    match run_benchmark(&cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
