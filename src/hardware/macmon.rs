//! Unprivileged hardware telemetry on macOS via [`macmon`](https://github.com/vladkens/macmon),
//! if it's installed (Homebrew ships it). `macmon pipe -i <ms>` emits one JSON object per
//! interval on stdout with, among much else, the GPU's active residency — the same IOReport
//! metric `powermetrics` prints as `GPU HW active residency` — plus GPU/CPU/ANE/chip power
//! in watts, GPU memory in use and average CPU/GPU temperatures. All of it without sudo.
//!
//! When macmon is present it is the preferred macOS backend: it covers everything the
//! privileged `powermetrics` child provided (utilisation, ANE) and more (power, temps), so
//! the terminal app skips its sudo prompt and the desktop app gets figures that were
//! previously `n/a`. When it's absent the old order applies: `powermetrics` under
//! [`TelemetryMode::Privileged`], IOKit sampling as the unprivileged fallback.
//!
//! Values are optional per line: older macmon builds may lack keys, and power figures read
//! `0.0` while idle, which is still a reading.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use serde::Deserialize;
use tokio::process::Command;
use tracing::debug;

use super::{SAMPLE_INTERVAL, Telemetry};

pub(super) const PROGRAM: &str = "macmon";

/// Resolved absolute path of the macmon binary, looked up once. `None` when not
/// installed. A bare `macmon` is not enough: GUI apps run with a minimal PATH, and the
/// Homebrew prefix (`/opt/homebrew/bin`) is often missing from it.
fn program_path() -> Option<&'static Path> {
    static PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    PATH.get_or_init(|| {
        which("macmon").or_else(|| {
            ["/opt/homebrew/bin/macmon", "/usr/local/bin/macmon"]
                .into_iter()
                .map(PathBuf::from)
                .find(|p| p.is_file())
        })
    })
    .as_deref()
}

/// Whether `macmon` can be found: on `PATH`, or in the Homebrew prefixes (the GUI and TUI
/// may run without a login shell's PATH).
pub fn available() -> bool {
    program_path().is_some()
}

fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

/// `macmon pipe -i 2000`: one JSON object per SAMPLE_INTERVAL, forever. Like the other
/// telemetry children it gets no stdin and its own process group, so it never competes
/// with a TUI's terminal; unlike `powermetrics` it needs no privilege at all.
pub(super) fn command() -> Command {
    let mut cmd = Command::new(program_path().unwrap_or_else(|| Path::new(PROGRAM)));
    cmd.args(["pipe", "-i"]);
    cmd.arg(SAMPLE_INTERVAL.as_millis().to_string());
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::null());
    cmd.process_group(0);
    cmd.kill_on_drop(true);
    cmd
}

/// One `macmon pipe` JSON line. Kept loose (`Option` everywhere, unknown keys ignored) so
/// older macmon versions parse.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MacmonLine {
    gpu_active_ratio: Option<f64>,
    gpu_mem_in_use: Option<f64>,
    gpu_power: Option<f64>,
    ane_power: Option<f64>,
    cpu_power: Option<f64>,
    sys_power: Option<f64>,
    temp: Option<MacmonTemp>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct MacmonTemp {
    cpu_temp_avg: Option<f64>,
    gpu_temp_avg: Option<f64>,
}

/// The latest readings from the child.
#[derive(Debug, Default)]
pub(super) struct State {
    telemetry: Telemetry,
    gpu_power_w: Option<f32>,
    cpu_power_w: Option<f32>,
    sys_power_w: Option<f32>,
    gpu_temp_c: Option<f32>,
    cpu_temp_c: Option<f32>,
}

impl State {
    /// Returns whether `line` carried a reading. The line must be a JSON *object*: serde
    /// would otherwise also accept a bare array by filling the fields positionally, and a
    /// malformed line must never produce readings.
    pub(super) fn apply_line(&mut self, line: &str) -> bool {
        if !line.trim_start().starts_with('{') {
            return false;
        }
        let Ok(v) = serde_json::from_str::<MacmonLine>(line) else {
            return false;
        };

        let mut any = false;
        if let Some(ratio) = v.gpu_active_ratio {
            // 0.0–1.0 → percent.
            self.telemetry.gpu_util_pct = Some((ratio * 100.0).clamp(0.0, 100.0) as f32);
            any = true;
        }
        if let Some(bytes) = v.gpu_mem_in_use {
            self.telemetry.gpu_mem_used_bytes = Some(bytes.max(0.0) as u64);
            any = true;
        }
        if let Some(w) = v.ane_power {
            // macmon reports watts; the rest of the app speaks mW.
            self.telemetry.ane_power_mw = Some((w.max(0.0) * 1000.0) as f32);
            any = true;
        }
        if let Some(w) = v.gpu_power {
            self.gpu_power_w = Some(w.max(0.0) as f32);
            any = true;
        }
        if let Some(w) = v.cpu_power {
            self.cpu_power_w = Some(w.max(0.0) as f32);
            any = true;
        }
        if let Some(w) = v.sys_power {
            self.sys_power_w = Some(w.max(0.0) as f32);
            any = true;
        }
        if let Some(temp) = v.temp {
            if let Some(c) = temp.gpu_temp_avg {
                self.gpu_temp_c = Some(c as f32);
                any = true;
            }
            if let Some(c) = temp.cpu_temp_avg {
                self.cpu_temp_c = Some(c as f32);
                any = true;
            }
        }

        if any {
            debug!(util = ?self.telemetry.gpu_util_pct, gpu_w = ?self.gpu_power_w, "macmon sample");
        }
        any
    }

    pub(super) fn publish(&self) -> Telemetry {
        self.telemetry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from a real M4 Max under GPU inference load (`macmon pipe -i 300`), with
    /// ANE bumped off 0.0 so the watt→milliwatt path is exercised.
    const FIXTURE: &str = include_str!("../../fixtures/macmon-gpu-load.json");

    #[test]
    fn parses_real_pipe_output() {
        let mut state = State::default();
        assert!(state.apply_line(FIXTURE));

        let t = state.publish();
        assert_eq!(t.gpu_util_pct, Some(100.0)); // gpu_active_ratio 1.0
        assert_eq!(t.gpu_mem_used_bytes, Some(28_916_973_568));
        assert_eq!(t.ane_power_mw, Some(1234.5)); // 1.2345 W → mW

        assert!((state.gpu_power_w.unwrap() - 52.754_494).abs() < 1e-4);
        assert!((state.cpu_power_w.unwrap() - 2.039_662).abs() < 1e-4);
        assert!((state.sys_power_w.unwrap() - 82.974_87).abs() < 1e-4);
        assert!((state.gpu_temp_c.unwrap() - 46.026_672).abs() < 1e-4);
        assert!((state.cpu_temp_c.unwrap() - 41.402_38).abs() < 1e-4);
    }

    #[test]
    fn ignores_unknown_and_missing_fields() {
        let mut state = State::default();
        // A line from an older macmon without any of the fields we read.
        assert!(!state.apply_line(r#"{"timestamp":"2026-01-01T00:00:00Z"}"#));
        assert_eq!(state.publish(), Telemetry::default());

        // Partial line: only the fields present move.
        assert!(state.apply_line(r#"{"gpu_power": 1.5}"#));
        assert_eq!(state.gpu_power_w, Some(1.5));
        assert_eq!(state.cpu_power_w, None);
        assert_eq!(state.sys_power_w, None);
        assert_eq!(state.gpu_temp_c, None);
        assert_eq!(state.cpu_temp_c, None);
        assert_eq!(
            state.publish(),
            Telemetry::default(),
            "gpu_power is not a Telemetry field"
        );
    }

    #[test]
    fn malformed_line_is_not_a_reading() {
        let mut state = State::default();
        assert!(!state.apply_line("not json at all"));
        assert!(!state.apply_line("[1, 2, 3]"));
        assert_eq!(state.publish(), Telemetry::default());
    }

    #[test]
    fn clamps_and_never_negative() {
        let mut state = State::default();
        assert!(state.apply_line(
            r#"{"gpu_active_ratio": 2.5, "gpu_mem_in_use": -5, "ane_power": -1, "gpu_power": -2}"#
        ));
        let t = state.publish();
        assert_eq!(t.gpu_util_pct, Some(100.0));
        assert_eq!(t.gpu_mem_used_bytes, Some(0));
        assert_eq!(t.ane_power_mw, Some(0.0));
        assert_eq!(state.gpu_power_w, Some(0.0));
    }

    /// Against the real macmon, if installed:
    /// `cargo test live_macmon -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_macmon_sample() {
        assert!(available(), "macmon not installed");
        let program = program_path().expect("resolved");
        let out = std::process::Command::new(program)
            .args(["pipe", "-i", "300"])
            .output()
            .unwrap();
        // pipe runs forever; this only succeeds if it exits, so just parse one line.
        let line = String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap()
            .to_string();
        let mut state = State::default();
        assert!(state.apply_line(&line));
        println!("{state:?}");
    }
}
