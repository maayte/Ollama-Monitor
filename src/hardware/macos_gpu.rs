//! Unprivileged GPU readings on macOS from IOKit's `IOAccelerator` node.
//!
//! `ioreg -r -d 1 -c IOAccelerator -w 0` prints the accelerator's registry entry, whose
//! `PerformanceStatistics` dictionary carries `Device Utilization %` (the driver's own
//! instantaneous load figure) and `In use system memory` (wired GPU allocations, which on
//! Apple Silicon is the unified-memory share the GPU is holding).
//!
//! This is not the same metric as powermetrics' `GPU HW active residency` — that one
//! averages activity over the sample window and needs root — but it needs no privileges,
//! and it is a real reading reported by the GPU driver rather than a guess. The sampler
//! prefers residency when the privileged backend is running and falls back to this.
//!
//! Cost is one short-lived `ioreg` process per tick (~20 ms), so it runs on the blocking
//! side of the sampler rather than in the async loop.

use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct GpuSample {
    /// 0–100, from `Device Utilization %`.
    pub util_pct: Option<f32>,
    /// Bytes, from `In use system memory`.
    pub mem_used_bytes: Option<u64>,
    /// The chip name as IOKit reports it, e.g. `Apple M4 Max`.
    pub model: Option<String>,
}

/// One reading, or `None` when the node is missing (Intel Macs, VMs) or `ioreg` fails.
pub fn read() -> Option<GpuSample> {
    let output = Command::new("ioreg")
        .args(["-r", "-d", "1", "-c", "IOAccelerator", "-w", "0"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse(&String::from_utf8_lossy(&output.stdout))
}

/// Parse the registry text. Exposed for tests; the input is the exact `ioreg` shape.
pub fn parse(text: &str) -> Option<GpuSample> {
    let stats_line = text
        .lines()
        .find(|line| line.contains("\"PerformanceStatistics\""))?;

    let util_pct =
        number_after(stats_line, "\"Device Utilization %\"=").map(|v| (v as f32).clamp(0.0, 100.0));
    let mem_used_bytes = number_after(stats_line, "\"In use system memory\"=");
    if util_pct.is_none() && mem_used_bytes.is_none() {
        return None;
    }

    let model = text.lines().find_map(|line| {
        let rest = line.trim().strip_prefix("\"model\" = \"")?;
        let name = rest.split('"').next()?;
        (!name.is_empty()).then(|| name.to_string())
    });

    Some(GpuSample {
        util_pct,
        mem_used_bytes,
        model,
    })
}

/// The unsigned integer that directly follows `key`, e.g. `key="Device Utilization %"=`.
fn number_after(line: &str, key: &str) -> Option<u64> {
    let start = line.find(key)? + key.len();
    let digits: String = line[start..]
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real M4 Max `ioreg -r -d 1 -c IOAccelerator -w 0`.
    const SAMPLE: &str = r#"
+-o AGXAcceleratorG16X  <class AGXAcceleratorG16X, id 0x1000005f7, registered, matched, active, busy 0 (3017 ms), retain 140>
    {
      "AGCInfo" = {"fLastSubmissionPID"=95896,"fSubmissionsSinceLastCheck"=0,"fBusyCount"=0}
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=64614596608,"Tiler Utilization %"=8,"recoveryCount"=0,"lastRecoveryTime"=0,"Renderer Utilization %"=11,"TiledSceneBytes"=1310720,"Device Utilization %"=11,"SplitSceneCount"=0,"Allocated PB Size"=274333696,"In use system memory"=55640489984}
      "gpu-core-count" = 40
      "model" = "Apple M4 Max"
    }
"#;

    #[test]
    fn parses_real_registry_shape() {
        let gpu = parse(SAMPLE).expect("sample parses");
        assert_eq!(gpu.util_pct, Some(11.0));
        assert_eq!(gpu.mem_used_bytes, Some(55_640_489_984));
        assert_eq!(gpu.model.as_deref(), Some("Apple M4 Max"));
    }

    #[test]
    fn missing_node_is_none() {
        assert!(parse("").is_none());
        assert!(parse("+-o SomethingElse\n  {\n  }\n").is_none());
    }

    #[test]
    fn missing_keys_degrade_to_none() {
        let text = "      \"PerformanceStatistics\" = {\"Other\"=1}\n";
        assert!(parse(text).is_none());

        let text = "      \"PerformanceStatistics\" = {\"Device Utilization %\"=7}\n";
        let gpu = parse(text).unwrap();
        assert_eq!(gpu.util_pct, Some(7.0));
        assert_eq!(gpu.mem_used_bytes, None);
        assert_eq!(gpu.model, None);
    }

    #[test]
    fn util_is_clamped() {
        let text = "      \"PerformanceStatistics\" = {\"Device Utilization %\"=250}\n";
        assert_eq!(parse(text).unwrap().util_pct, Some(100.0));
    }

    /// Against this machine's real GPU: `cargo test live_gpu -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn live_gpu_sample() {
        let gpu = read().expect("IOAccelerator node");
        println!("{gpu:?}");
        assert!(gpu.model.is_some(), "chip name should be present");
    }
}
