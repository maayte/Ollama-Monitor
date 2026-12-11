//! The monitor's core, shared by both front ends.
//!
//! [`MonitorState`] is the canonical state machine — the live feed, rolling windows,
//! model list, hardware snapshot and lifetime totals. [`start`] owns every background task
//! that feeds it: the proxy, the model poller, the hardware sampler, the lifetime poller
//! and the loop that persists records. A front end only reads `state` and sends
//! [`ServiceCmd`]s, so the terminal dashboard and the desktop app cannot drift apart.

use std::collections::VecDeque;
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use crate::aggregate::Aggregator;
use crate::api::{ModelInfo, ModelsSnapshot};
use crate::db::{DbHandle, FailedRequest, InferenceRecord, LifetimeTotals};
use crate::hardware::{self, HardwareSnapshot, TelemetryMode};
use crate::inflight::InFlight;
use crate::pricing::PricingTable;

/// How many rows the live feed keeps. The TUI shows as many as fit; the desktop app
/// scrolls the same list.
pub const FEED_CAPACITY: usize = 30;

const TICK: Duration = Duration::from_millis(250);
const LIFETIME_POLL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    Unknown,
    Reachable,
    Unreachable,
}

impl ServerStatus {
    /// Wire name used by the desktop app's snapshot.
    pub fn as_str(self) -> &'static str {
        match self {
            ServerStatus::Unknown => "unknown",
            ServerStatus::Reachable => "reachable",
            ServerStatus::Unreachable => "unreachable",
        }
    }
}

/// One row of the live feed: a completed inference or a failed request.
#[derive(Debug, Clone)]
pub enum FeedEntry {
    Completed(InferenceRecord),
    Failed(FailedRequest),
}

impl FeedEntry {
    pub fn completed_at(&self) -> DateTime<Utc> {
        match self {
            FeedEntry::Completed(r) => r.completed_at,
            FeedEntry::Failed(f) => f.failed_at,
        }
    }
}

pub struct MonitorState {
    pub session_id: i64,
    /// When this session row was opened; the desktop app shows it as uptime.
    pub session_started_at: DateTime<Utc>,
    pub base_url: String,
    pub proxy_listen: String,
    pub version: Option<String>,
    pub aggregator: Aggregator,
    pub pricing: Arc<PricingTable>,
    /// Newest first.
    pub feed: VecDeque<FeedEntry>,
    pub models: Vec<ModelInfo>,
    pub server_status: ServerStatus,
    pub server_error: Option<String>,
    pub last_inference_model_id: Option<String>,
    pub paused: bool,
    /// Inference requests the proxy is carrying right now. Fed by the proxy, read by the
    /// snapshot; not part of the persisted history.
    pub inflight: Arc<InFlight>,
    pub lifetime: LifetimeTotals,
    pub hardware: HardwareSnapshot,
    pub now: DateTime<Utc>,
}

impl MonitorState {
    pub fn new(
        session_id: i64,
        base_url: String,
        proxy_listen: String,
        pricing: Arc<PricingTable>,
    ) -> Self {
        Self {
            session_id,
            session_started_at: Utc::now(),
            base_url,
            proxy_listen,
            version: None,
            aggregator: Aggregator::new(),
            pricing,
            feed: VecDeque::with_capacity(FEED_CAPACITY),
            models: Vec::new(),
            server_status: ServerStatus::Unknown,
            server_error: None,
            last_inference_model_id: None,
            paused: false,
            inflight: Arc::new(InFlight::new()),
            lifetime: LifetimeTotals::default(),
            hardware: HardwareSnapshot::default(),
            now: Utc::now(),
        }
    }

    pub fn ingest_models(&mut self, snap: ModelsSnapshot) {
        match snap {
            ModelsSnapshot::Loaded { version, models } => {
                self.server_status = ServerStatus::Reachable;
                self.server_error = None;
                if version.is_some() {
                    self.version = version;
                }
                self.models = models;
            }
            ModelsSnapshot::Unreachable { reason } => {
                // Keep the last model list and version: a blip shouldn't blank the panel.
                self.server_status = ServerStatus::Unreachable;
                self.server_error = Some(reason);
            }
        }
    }

    /// UI-side ingest only; the service loop persists every record, paused or not.
    pub fn ingest_record(&mut self, record: InferenceRecord) {
        if self.paused {
            return;
        }
        self.last_inference_model_id = Some(record.model_id.clone());
        self.aggregator.ingest(record.clone());
        self.push_feed(FeedEntry::Completed(record));
    }

    /// A request that got a 4xx or 5xx. It only goes in the feed: there are no stats for
    /// the rolling metrics or the cost panel. The service loop persists it, paused or not.
    pub fn ingest_failure(&mut self, failure: FailedRequest) {
        if self.paused {
            return;
        }
        // A native request's model is unknown (its body isn't read); the ▸ stays put.
        if let Some(model) = &failure.model_id {
            self.last_inference_model_id = Some(model.clone());
        }
        self.push_feed(FeedEntry::Failed(failure));
    }

    fn push_feed(&mut self, entry: FeedEntry) {
        if self.feed.len() == FEED_CAPACITY {
            self.feed.pop_back();
        }
        self.feed.push_front(entry);
    }

    pub fn reset_session(&mut self) {
        self.feed.clear();
        self.aggregator.reset();
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused = paused;
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
    }
}

/// Events for consumers that need each record as it arrives (the headless printer, the
/// desktop app's notifications). The feed in [`MonitorState`] is a lossy view of the same
/// stream and doesn't need a subscription.
#[derive(Debug, Clone)]
pub enum MonitorEvent {
    Record(InferenceRecord),
    Failure(FailedRequest),
}

#[derive(Debug)]
pub enum ServiceCmd {
    SetPaused(bool),
    ResetSession,
}

pub struct ServiceOptions {
    pub listener: std::net::TcpListener,
    pub ollama_url: String,
    pub proxy_listen: String,
    pub pricing: Arc<PricingTable>,
    pub db: DbHandle,
    pub session_id: i64,
    /// Model polling and hardware sampling. Off in headless mode, where nothing displays
    /// them and the macOS telemetry child would prompt for sudo for nothing.
    pub poll_background: bool,
    pub telemetry: TelemetryMode,
    pub shutdown_tx: watch::Sender<bool>,
    pub shutdown_rx: watch::Receiver<bool>,
}

/// A cheap, cloneable view of a running service: what a front end holds.
#[derive(Clone)]
pub struct ServiceView {
    pub state: Arc<RwLock<MonitorState>>,
    pub events: broadcast::Sender<MonitorEvent>,
    cmd_tx: mpsc::UnboundedSender<ServiceCmd>,
    shutdown_tx: watch::Sender<bool>,
    shutdown_rx: watch::Receiver<bool>,
}

impl ServiceView {
    /// Read access to the live state. Never hold the guard across an `.await`.
    pub fn read(&self) -> RwLockReadGuard<'_, MonitorState> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn write(&self) -> std::sync::RwLockWriteGuard<'_, MonitorState> {
        self.state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn request_shutdown(&self) {
        let _ = self.shutdown_tx.send(true);
    }

    pub fn shutdown_requested(&self) -> bool {
        *self.shutdown_rx.borrow()
    }

    pub fn shutdown_receiver(&self) -> watch::Receiver<bool> {
        self.shutdown_rx.clone()
    }

    pub fn set_paused(&self, paused: bool) {
        let _ = self.cmd_tx.send(ServiceCmd::SetPaused(paused));
    }

    pub fn toggle_pause(&self) {
        let paused = self.read().paused;
        self.set_paused(!paused);
    }

    pub fn reset_session(&self) {
        let _ = self.cmd_tx.send(ServiceCmd::ResetSession);
    }
}

/// A running monitor. Dropping it without [`ServiceHandle::shutdown`] leaves the workers
/// running; the desktop app always shuts down on exit.
pub struct ServiceHandle {
    pub view: ServiceView,
    pub db: DbHandle,
    pub session_id: i64,
    workers: Vec<JoinHandle<()>>,
}

impl ServiceHandle {
    /// Stop every worker (up to 3 s), then close the session row. Safe to call twice.
    pub async fn shutdown(&mut self) {
        let _ = self.view.shutdown_tx.send(true);
        let workers = std::mem::take(&mut self.workers);
        if tokio::time::timeout(
            Duration::from_secs(3),
            futures_util::future::join_all(workers),
        )
        .await
        .is_err()
        {
            warn!("workers did not exit within 3s; forcing shutdown");
        }
        if let Err(err) = self.db.end_session(self.session_id).await {
            warn!(error = %err, "failed to close session");
        }
    }
}

/// Wire the proxy, the pollers and the persistence loop together. Everything runs on the
/// caller's tokio runtime.
pub fn start(opts: ServiceOptions) -> ServiceHandle {
    let state = Arc::new(RwLock::new(MonitorState::new(
        opts.session_id,
        opts.ollama_url.clone(),
        opts.proxy_listen.clone(),
        opts.pricing.clone(),
    )));

    let (records_tx, records_rx) = mpsc::channel::<InferenceRecord>(256);
    let (failures_tx, failures_rx) = mpsc::channel::<FailedRequest>(256);
    let (events, _) = broadcast::channel::<MonitorEvent>(256);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<ServiceCmd>();

    let mut workers = Vec::new();

    // proxy
    let inflight = state
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .inflight
        .clone();
    let serve = crate::proxy::serve(
        opts.listener,
        opts.ollama_url.clone(),
        opts.session_id,
        records_tx.clone(),
        failures_tx,
        inflight,
        opts.shutdown_rx.clone(),
    );
    workers.push(tokio::spawn(async move {
        if let Err(err) = serve.await {
            tracing::error!("proxy stopped: {err:#}");
        }
    }));

    if opts.poll_background {
        let (models_tx, models_rx) = mpsc::channel::<ModelsSnapshot>(8);
        let (hw_tx, hw_rx) = mpsc::channel::<HardwareSnapshot>(8);
        workers.push(tokio::spawn(crate::api::poll_models(
            opts.ollama_url.clone(),
            models_tx,
            opts.shutdown_rx.clone(),
        )));
        workers.push(tokio::spawn(hardware::sample(
            hw_tx,
            opts.shutdown_rx.clone(),
            opts.telemetry,
        )));

        let (lifetime_tx, lifetime_rx) = mpsc::channel::<LifetimeTotals>(4);
        workers.push(spawn_lifetime_poller(
            opts.db.clone(),
            lifetime_tx,
            opts.shutdown_rx.clone(),
        ));

        workers.push(tokio::spawn(run_loop(
            state.clone(),
            opts.db.clone(),
            events.clone(),
            cmd_rx,
            opts.shutdown_rx.clone(),
            records_rx,
            failures_rx,
            models_rx,
            hw_rx,
            lifetime_rx,
        )));
    } else {
        // Headless: no model/hardware/lifetime channels exist, so the loop gets closed
        // receivers and simply never hears from them.
        let (_models_tx, models_rx) = mpsc::channel::<ModelsSnapshot>(1);
        let (_hw_tx, hw_rx) = mpsc::channel::<HardwareSnapshot>(1);
        let (_lifetime_tx, lifetime_rx) = mpsc::channel::<LifetimeTotals>(1);
        workers.push(tokio::spawn(run_loop(
            state.clone(),
            opts.db.clone(),
            events.clone(),
            cmd_rx,
            opts.shutdown_rx.clone(),
            records_rx,
            failures_rx,
            models_rx,
            hw_rx,
            lifetime_rx,
        )));
    }

    info!(session_id = opts.session_id, "monitor service started");

    ServiceHandle {
        view: ServiceView {
            state,
            events,
            cmd_tx,
            shutdown_tx: opts.shutdown_tx,
            shutdown_rx: opts.shutdown_rx,
        },
        db: opts.db,
        session_id: opts.session_id,
        workers,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_loop(
    state: Arc<RwLock<MonitorState>>,
    db: DbHandle,
    events: broadcast::Sender<MonitorEvent>,
    mut cmd_rx: mpsc::UnboundedReceiver<ServiceCmd>,
    mut shutdown_rx: watch::Receiver<bool>,
    mut records_rx: mpsc::Receiver<InferenceRecord>,
    mut failures_rx: mpsc::Receiver<FailedRequest>,
    mut models_rx: mpsc::Receiver<ModelsSnapshot>,
    mut hw_rx: mpsc::Receiver<HardwareSnapshot>,
    mut lifetime_rx: mpsc::Receiver<LifetimeTotals>,
) {
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut command_channel_open = true;

    loop {
        tokio::select! {
            biased;
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() { break; }
            }
            maybe_cmd = cmd_rx.recv(), if command_channel_open => {
                match maybe_cmd {
                    Some(ServiceCmd::SetPaused(paused)) => with_state(&state, |s| s.set_paused(paused)),
                    Some(ServiceCmd::ResetSession) => with_state(&state, |s| s.reset_session()),
                    None => { command_channel_open = false; }
                }
            }
            Some(record) = records_rx.recv() => {
                // Persist first: the feed can drop old rows, the database never does.
                if let Err(err) = db.persist(record.clone()).await {
                    warn!(error = %err, "failed to persist inference record");
                }
                with_state(&state, |s| s.ingest_record(record.clone()));
                let _ = events.send(MonitorEvent::Record(record));
            }
            Some(failure) = failures_rx.recv() => {
                if let Err(err) = db.persist_failure(failure.clone()).await {
                    warn!(error = %err, "failed to persist failed request");
                }
                with_state(&state, |s| s.ingest_failure(failure.clone()));
                let _ = events.send(MonitorEvent::Failure(failure));
            }
            Some(snap) = models_rx.recv() => with_state(&state, |s| s.ingest_models(snap)),
            Some(hw) = hw_rx.recv() => with_state(&state, |s| s.hardware = hw),
            Some(totals) = lifetime_rx.recv() => with_state(&state, |s| s.lifetime = totals),
            _ = tick.tick() => {
                // Keep the clock (and therefore the rolling windows) moving even when
                // nothing else arrives.
                with_state(&state, |s| s.now = Utc::now());
            }
        }
    }
    debug!("service loop exited");
}

fn with_state<T>(state: &Arc<RwLock<MonitorState>>, f: impl FnOnce(&mut MonitorState) -> T) -> T {
    let mut guard = state
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    f(&mut guard)
}

fn spawn_lifetime_poller(
    db: DbHandle,
    tx: mpsc::Sender<LifetimeTotals>,
    mut shutdown_rx: watch::Receiver<bool>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let reader = match db.open_reader() {
            Ok(c) => c,
            Err(err) => {
                warn!(error = %err, "could not open db reader for lifetime totals");
                return;
            }
        };
        let mut next = Instant::now();
        loop {
            let totals_res = tokio::task::block_in_place(|| crate::db::lifetime_totals(&reader));
            match totals_res {
                Ok(t) => {
                    if tx.send(t).await.is_err() {
                        return;
                    }
                }
                Err(err) => warn!(error = %err, "lifetime totals query failed"),
            }
            next += LIFETIME_POLL;
            tokio::select! {
                biased;
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() { return; }
                }
                _ = tokio::time::sleep_until(next) => {}
            }
        }
    })
}
