//! The desktop app's wire format: a flat, `camelCase` snapshot of [`MonitorState`] plus the
//! derived views (rolling windows, hypothetical cost, per-model breakdown) both panels
//! need. Keeping it here means the GUI never re-implements the arithmetic.

use serde::Serialize;

use crate::aggregate::WindowStats;
use crate::api::ModelInfo;
use crate::db::{FailureSource, LifetimeTotals};
use crate::hardware::HardwareSnapshot;
use crate::pricing::{FRONTIER_MODELS, hypothetical_cost};
use crate::service::{FeedEntry, MonitorState};

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    pub session_id: i64,
    pub session_started_at: String,
    pub now: String,
    pub base_url: String,
    pub proxy_listen: String,
    pub version: Option<String>,
    pub server_status: &'static str,
    pub server_error: Option<String>,
    pub paused: bool,
    pub lifetime: LifetimeDto,
    pub hardware: HardwareDto,
    pub models: Vec<ModelDto>,
    pub recent_model_id: Option<String>,
    pub feed: Vec<FeedDto>,
    /// Requests still running, oldest first. Empty while paused, like the feed.
    pub active: Vec<ActiveDto>,
    pub windows: WindowsDto,
    pub per_model: Vec<ModelStatsDto>,
    pub cost: Vec<CostDto>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LifetimeDto {
    pub session_count: u64,
    pub total_requests: u64,
    pub total_prompt_tokens: u64,
    pub total_gen_tokens: u64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HardwareDto {
    pub system_cpu_percent: f32,
    pub system_mem_used_bytes: u64,
    pub system_mem_total_bytes: u64,
    pub system_mem_available_bytes: u64,
    pub ollama_process_count: usize,
    pub ollama_cpu_percent: f32,
    pub ollama_rss_bytes: u64,
    pub gpu_util_pct: Option<f32>,
    pub gpu_mem_used_bytes: Option<u64>,
    pub gpu_name: Option<String>,
    pub ane_power_mw: Option<f32>,
    pub gpu_power_w: Option<f32>,
    pub cpu_power_w: Option<f32>,
    pub sys_power_w: Option<f32>,
    pub gpu_temp_c: Option<f32>,
    pub cpu_temp_c: Option<f32>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelDto {
    pub id: String,
    pub kind: Option<String>,
    pub format: Option<String>,
    pub quantization: Option<String>,
    pub max_context_length: Option<u64>,
    pub state: String,
    pub size_bytes: Option<u64>,
    pub vram_bytes: Option<u64>,
    pub expires_at: Option<String>,
    pub recent: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FeedDto {
    pub at: String,
    pub kind: &'static str,
    pub model_id: Option<String>,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub tokens_per_sec: f64,
    pub ttft_sec: f64,
    pub total_time_sec: f64,
    pub stop_reason: String,
    pub approx: bool,
    pub status: Option<u16>,
    pub source: Option<&'static str>,
    pub path: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveDto {
    pub id: u64,
    pub started_at: String,
    pub path: String,
    pub model_id: Option<String>,
    /// Streamed chunks so far; the UI marks it approximate.
    pub gen_tokens: u64,
    pub bytes: u64,
    /// Wall-clock seconds since the request arrived.
    pub elapsed_sec: f64,
    /// Live TTFT: seconds from arrival to the first response byte, once seen.
    pub first_byte_sec: Option<f64>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowsDto {
    pub one_minute: WindowDto,
    pub five_minute: WindowDto,
    pub fifteen_minute: WindowDto,
    pub session: WindowDto,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowDto {
    pub request_count: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub mean_tps: f64,
    pub p95_tps: f64,
    pub mean_ttft_sec: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStatsDto {
    pub model_id: String,
    pub request_count: u64,
    pub prompt_tokens: u64,
    pub gen_tokens: u64,
    pub mean_tps: f64,
    pub p95_tps: f64,
    pub mean_ttft_sec: f64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CostDto {
    pub model: &'static str,
    pub input_usd: f64,
    pub output_usd: f64,
    pub total_usd: f64,
}

impl Snapshot {
    pub fn capture(state: &MonitorState, now: chrono::DateTime<chrono::Utc>) -> Self {
        let windows = state.aggregator.snapshot(now);
        let recent =
            crate::api::resolve_model_id(&state.models, state.last_inference_model_id.as_deref());

        let models = state
            .models
            .iter()
            .map(|m| ModelDto::from_model(m, recent == Some(m.id.as_str())))
            .collect();

        let feed = state.feed.iter().map(FeedDto::from_entry).collect();

        // Paused freezes the dashboard, live rows included: a row appearing or vanishing
        // under a frozen feed would be noise, not information.
        let active = if state.paused {
            Vec::new()
        } else {
            state
                .inflight
                .snapshot()
                .into_iter()
                .map(|r| ActiveDto {
                    id: r.id,
                    started_at: r.started_at.to_rfc3339(),
                    path: r.path,
                    model_id: r.model_id,
                    gen_tokens: r.gen_tokens,
                    bytes: r.bytes,
                    elapsed_sec: (now - r.started_at).num_milliseconds() as f64 / 1000.0,
                    first_byte_sec: r.first_byte_sec,
                })
                .collect()
        };

        let per_model = windows
            .per_model
            .iter()
            .map(|(model_id, w)| ModelStatsDto {
                model_id: model_id.clone(),
                request_count: w.request_count,
                prompt_tokens: w.prompt_tokens,
                gen_tokens: w.gen_tokens,
                mean_tps: w.mean_tps,
                p95_tps: w.p95_tps,
                mean_ttft_sec: w.mean_ttft_sec,
            })
            .collect();

        let cost = FRONTIER_MODELS
            .iter()
            .filter_map(|key| {
                let price = state.pricing.get(key)?;
                let c = hypothetical_cost(
                    windows.session.prompt_tokens,
                    windows.session.gen_tokens,
                    &price,
                );
                Some(CostDto {
                    model: key,
                    input_usd: c.input_usd,
                    output_usd: c.output_usd,
                    total_usd: c.total_usd,
                })
            })
            .collect();

        Self {
            session_id: state.session_id,
            session_started_at: state.session_started_at.to_rfc3339(),
            now: now.to_rfc3339(),
            base_url: state.base_url.clone(),
            proxy_listen: state.proxy_listen.clone(),
            version: state.version.clone(),
            server_status: state.server_status.as_str(),
            server_error: state.server_error.clone(),
            paused: state.paused,
            lifetime: LifetimeDto {
                session_count: state.lifetime.session_count,
                total_requests: state.lifetime.total_requests,
                total_prompt_tokens: state.lifetime.total_prompt_tokens,
                total_gen_tokens: state.lifetime.total_gen_tokens,
            },
            hardware: HardwareDto {
                system_cpu_percent: state.hardware.system_cpu_percent,
                system_mem_used_bytes: state.hardware.system_mem_used_bytes,
                system_mem_total_bytes: state.hardware.system_mem_total_bytes,
                system_mem_available_bytes: state.hardware.system_mem_available_bytes,
                ollama_process_count: state.hardware.ollama_process_count,
                ollama_cpu_percent: state.hardware.ollama_cpu_percent,
                ollama_rss_bytes: state.hardware.ollama_rss_bytes,
                gpu_util_pct: state.hardware.gpu_util_pct,
                gpu_mem_used_bytes: state.hardware.gpu_mem_used_bytes,
                gpu_name: state.hardware.gpu_name.clone(),
                ane_power_mw: state.hardware.ane_power_mw,
                gpu_power_w: state.hardware.gpu_power_w,
                cpu_power_w: state.hardware.cpu_power_w,
                sys_power_w: state.hardware.sys_power_w,
                gpu_temp_c: state.hardware.gpu_temp_c,
                cpu_temp_c: state.hardware.cpu_temp_c,
            },
            models,
            recent_model_id: recent.map(str::to_string),
            feed,
            active,
            windows: WindowsDto {
                one_minute: WindowDto::from(&windows.one_minute),
                five_minute: WindowDto::from(&windows.five_minute),
                fifteen_minute: WindowDto::from(&windows.fifteen_minute),
                session: WindowDto::from(&windows.session),
            },
            per_model,
            cost,
        }
    }
}

impl ModelDto {
    fn from_model(m: &ModelInfo, recent: bool) -> Self {
        Self {
            id: m.id.clone(),
            kind: m.kind.clone(),
            format: m.compatibility_type.clone(),
            quantization: m.quantization.clone(),
            max_context_length: m.max_context_length,
            state: m.state.clone(),
            size_bytes: m.size_bytes,
            vram_bytes: m.vram_bytes,
            expires_at: m.expires_at.clone(),
            recent,
        }
    }
}

impl FeedDto {
    fn from_entry(entry: &FeedEntry) -> Self {
        match entry {
            FeedEntry::Completed(record) => Self {
                at: record.completed_at.to_rfc3339(),
                kind: "completed",
                model_id: Some(record.model_id.clone()),
                prompt_tokens: record.prompt_tokens,
                gen_tokens: record.gen_tokens,
                tokens_per_sec: record.tokens_per_sec,
                ttft_sec: record.ttft_sec,
                total_time_sec: record.total_time_sec,
                stop_reason: record.stop_reason.clone(),
                approx: record.envelope == "openai-sse-approx",
                status: None,
                source: None,
                path: None,
            },
            FeedEntry::Failed(failure) => Self {
                at: failure.failed_at.to_rfc3339(),
                kind: "failed",
                model_id: failure.model_id.clone(),
                prompt_tokens: 0,
                gen_tokens: 0,
                tokens_per_sec: 0.0,
                ttft_sec: 0.0,
                total_time_sec: 0.0,
                stop_reason: failure.summary(),
                approx: false,
                status: Some(failure.status),
                source: Some(match failure.source {
                    FailureSource::Ollama => "ollama",
                    FailureSource::Proxy => "proxy",
                }),
                path: Some(failure.path.clone()),
            },
        }
    }
}

impl From<&WindowStats> for WindowDto {
    fn from(w: &WindowStats) -> Self {
        Self {
            request_count: w.request_count,
            prompt_tokens: w.prompt_tokens,
            gen_tokens: w.gen_tokens,
            mean_tps: w.mean_tps,
            p95_tps: w.p95_tps,
            mean_ttft_sec: w.mean_ttft_sec,
        }
    }
}

impl From<&LifetimeTotals> for LifetimeDto {
    fn from(t: &LifetimeTotals) -> Self {
        Self {
            session_count: t.session_count,
            total_requests: t.total_requests,
            total_prompt_tokens: t.total_prompt_tokens,
            total_gen_tokens: t.total_gen_tokens,
        }
    }
}

impl From<&HardwareSnapshot> for HardwareDto {
    fn from(h: &HardwareSnapshot) -> Self {
        Self {
            system_cpu_percent: h.system_cpu_percent,
            system_mem_used_bytes: h.system_mem_used_bytes,
            system_mem_total_bytes: h.system_mem_total_bytes,
            system_mem_available_bytes: h.system_mem_available_bytes,
            ollama_process_count: h.ollama_process_count,
            ollama_cpu_percent: h.ollama_cpu_percent,
            ollama_rss_bytes: h.ollama_rss_bytes,
            gpu_util_pct: h.gpu_util_pct,
            gpu_mem_used_bytes: h.gpu_mem_used_bytes,
            gpu_name: h.gpu_name.clone(),
            ane_power_mw: h.ane_power_mw,
            gpu_power_w: h.gpu_power_w,
            cpu_power_w: h.cpu_power_w,
            sys_power_w: h.sys_power_w,
            gpu_temp_c: h.gpu_temp_c,
            cpu_temp_c: h.cpu_temp_c,
        }
    }
}
