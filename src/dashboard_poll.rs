use std::{
    io,
    path::PathBuf,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Longest that quitting the dashboard waits for in-flight provider requests.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

use thiserror::Error;

use crate::{
    alerts::{AlertEngine, Clock, SystemClock},
    config::AppConfig,
    domain::{Provider, QuotaSnapshot, normalize_rows},
    notify::{DesktopNotifier, TerminalNotifier, deliver},
    providers::{
        codex::{CodexAdapter, CodexError, CodexObservation},
        github_copilot::{CopilotAdapter, CopilotError, CopilotObservation},
        vibe_account::{VibeAccountAdapter, VibeAccountError, VibeAccountObservation},
    },
    storage::Storage,
};

pub trait CodexProbe: Send + Sync + 'static {
    fn read(&self, observed_at: i64) -> Result<CodexObservation, CodexError>;
}

impl CodexProbe for CodexAdapter {
    fn read(&self, observed_at: i64) -> Result<CodexObservation, CodexError> {
        self.read_rate_limits(observed_at)
    }
}

pub trait CopilotProbe: Send + Sync + 'static {
    fn read(&self, observed_at: i64) -> Result<CopilotObservation, CopilotError>;
}

impl CopilotProbe for CopilotAdapter {
    fn read(&self, observed_at: i64) -> Result<CopilotObservation, CopilotError> {
        self.read_quota(observed_at)
    }
}

pub trait VibeProbe: Send + Sync + 'static {
    fn read(&self, observed_at: i64) -> Result<VibeAccountObservation, VibeAccountError>;
}

impl VibeProbe for VibeAccountAdapter {
    fn read(&self, observed_at: i64) -> Result<VibeAccountObservation, VibeAccountError> {
        self.read_budget(observed_at)
    }
}

/// Which supervised in-dashboard pollers are enabled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PollToggles {
    pub codex: bool,
    pub copilot: bool,
    pub vibe: bool,
}

#[derive(Debug, Error)]
pub enum DashboardPollError {
    #[error("unable to initialize the GitHub Copilot dashboard poller: {class}")]
    CopilotInitialization { class: &'static str },
    #[error("unable to start the {0} dashboard polling worker")]
    Start(&'static str),
    #[error("the {0} dashboard polling worker did not stop cleanly")]
    Join(&'static str),
}

pub struct DashboardPoller {
    workers: Vec<PollWorker>,
    shutdown_grace: Duration,
}

impl DashboardPoller {
    pub fn start(
        storage: Storage,
        executable: PathBuf,
        copilot_runtime: Option<PathBuf>,
        vibe_app_server: Option<PathBuf>,
        vibe_workdir: PathBuf,
        config: AppConfig,
        toggles: PollToggles,
    ) -> Result<Self, DashboardPollError> {
        let codex_probe = toggles
            .codex
            .then(|| Arc::new(CodexAdapter::new(executable)));
        let vibe_probe = toggles
            .vibe
            .then(|| Arc::new(VibeAccountAdapter::new(vibe_app_server, vibe_workdir)));
        let copilot_probe = if toggles.copilot {
            Some(Arc::new(CopilotAdapter::new(copilot_runtime).map_err(
                |error| DashboardPollError::CopilotInitialization {
                    class: error.class(),
                },
            )?))
        } else {
            None
        };
        Self::start_with(
            storage,
            codex_probe,
            copilot_probe,
            vibe_probe,
            config,
            SystemClock,
        )
    }

    fn start_with<CP, GP, VP, C>(
        storage: Storage,
        codex_probe: Option<Arc<CP>>,
        copilot_probe: Option<Arc<GP>>,
        vibe_probe: Option<Arc<VP>>,
        config: AppConfig,
        clock: C,
    ) -> Result<Self, DashboardPollError>
    where
        CP: CodexProbe,
        GP: CopilotProbe,
        VP: VibeProbe,
        C: Clock + Clone + Send + Sync + 'static,
    {
        let mut poller = Self {
            workers: Vec::with_capacity(3),
            shutdown_grace: SHUTDOWN_GRACE,
        };
        if let Some(probe) = vibe_probe {
            let worker_storage = storage.clone();
            let worker_config = config.clone();
            let worker_clock = clock.clone();
            poller
                .workers
                .push(PollWorker::spawn("Mistral Vibe", move |stop| {
                    run_vibe_poll_loop(
                        &worker_storage,
                        probe.as_ref(),
                        &worker_config,
                        &worker_clock,
                        stop.as_ref(),
                    );
                })?);
        }
        if let Some(probe) = codex_probe {
            let worker_storage = storage.clone();
            let worker_config = config.clone();
            let worker_clock = clock.clone();
            poller.workers.push(PollWorker::spawn("Codex", move |stop| {
                run_codex_poll_loop(
                    &worker_storage,
                    probe.as_ref(),
                    &worker_config,
                    &worker_clock,
                    stop.as_ref(),
                );
            })?);
        }
        if let Some(probe) = copilot_probe {
            let worker_storage = storage;
            let worker_config = config;
            poller
                .workers
                .push(PollWorker::spawn("GitHub Copilot", move |stop| {
                    run_copilot_poll_loop(
                        &worker_storage,
                        probe.as_ref(),
                        &worker_config,
                        &clock,
                        stop.as_ref(),
                    );
                })?);
        }
        Ok(poller)
    }

    /// A handle that asks every enabled worker to poll immediately.
    pub fn refresh_handle(&self) -> RefreshHandle {
        RefreshHandle {
            signals: self
                .workers
                .iter()
                .map(|worker| worker.stop.clone())
                .collect(),
        }
    }

    pub fn stop_and_join(mut self) -> Result<(), DashboardPollError> {
        self.stop_all();
        self.join_all()
    }

    fn stop_all(&self) {
        for worker in &self.workers {
            worker.stop.stop();
        }
    }

    /// Waits briefly for workers to finish. A worker still inside a provider
    /// request after the grace period is detached instead of holding the
    /// user's terminal: the process is about to exit, which closes the
    /// provider child's stdin and ends it.
    fn join_all(&mut self) -> Result<(), DashboardPollError> {
        let deadline = Instant::now() + self.shutdown_grace;
        while Instant::now() < deadline && self.workers.iter().any(|worker| !worker.is_finished()) {
            thread::sleep(Duration::from_millis(10));
        }
        let mut first_error = None;
        for worker in &mut self.workers {
            if !worker.is_finished() {
                worker.handle.take();
                continue;
            }
            if let Err(error) = worker.join()
                && first_error.is_none()
            {
                first_error = Some(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

impl Drop for DashboardPoller {
    fn drop(&mut self) {
        self.stop_all();
        let _ = self.join_all();
    }
}

/// Requests an immediate poll from the dashboard's workers. A worker that is
/// mid-request polls once more as soon as that request finishes.
pub struct RefreshHandle {
    signals: Vec<Arc<StopSignal>>,
}

impl RefreshHandle {
    pub fn request(&self) {
        for signal in &self.signals {
            signal.request_refresh();
        }
    }
}

struct PollWorker {
    provider: &'static str,
    stop: Arc<StopSignal>,
    handle: Option<JoinHandle<()>>,
}

impl PollWorker {
    fn spawn(
        provider: &'static str,
        run: impl FnOnce(Arc<StopSignal>) + Send + 'static,
    ) -> Result<Self, DashboardPollError> {
        let stop = Arc::new(StopSignal::default());
        let worker_stop = stop.clone();
        let handle = thread::Builder::new()
            .name(format!(
                "{}-dashboard-poll",
                provider.to_ascii_lowercase().replace(' ', "-")
            ))
            .spawn(move || run(worker_stop))
            .map_err(|_| DashboardPollError::Start(provider))?;
        Ok(Self {
            provider,
            stop,
            handle: Some(handle),
        })
    }

    fn is_finished(&self) -> bool {
        self.handle.as_ref().is_none_or(JoinHandle::is_finished)
    }

    fn join(&mut self) -> Result<(), DashboardPollError> {
        self.handle.take().map_or(Ok(()), |handle| {
            handle
                .join()
                .map_err(|_| DashboardPollError::Join(self.provider))
        })
    }
}

trait PollWait {
    /// Returns true when polling should stop.
    fn wait(&self, duration: Duration) -> bool;
    fn stopped(&self) -> bool;
}

#[derive(Default)]
struct SignalState {
    stopped: bool,
    refresh_requested: bool,
}

#[derive(Default)]
struct StopSignal {
    state: Mutex<SignalState>,
    wake: Condvar,
}

impl StopSignal {
    fn stop(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.stopped = true;
            self.wake.notify_all();
        }
    }

    /// Ends the current interval wait early so the worker polls now.
    fn request_refresh(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.refresh_requested = true;
            self.wake.notify_all();
        }
    }
}

impl PollWait for StopSignal {
    fn wait(&self, duration: Duration) -> bool {
        let Ok(state) = self.state.lock() else {
            return true;
        };
        if state.stopped {
            return true;
        }
        let Ok((mut state, _)) = self.wake.wait_timeout_while(state, duration, |state| {
            !state.stopped && !state.refresh_requested
        }) else {
            return true;
        };
        state.refresh_requested = false;
        state.stopped
    }

    fn stopped(&self) -> bool {
        self.state.lock().map_or(true, |state| state.stopped)
    }
}

fn run_codex_poll_loop<P: CodexProbe>(
    storage: &Storage,
    probe: &P,
    config: &AppConfig,
    clock: &impl Clock,
    wait: &impl PollWait,
) {
    let interval = Duration::from_secs(config.codex_refresh_seconds);
    while !wait.stopped() {
        poll_codex_once(storage, probe, config, clock);
        if wait.wait(interval) {
            break;
        }
    }
}

fn run_copilot_poll_loop<P: CopilotProbe>(
    storage: &Storage,
    probe: &P,
    config: &AppConfig,
    clock: &impl Clock,
    wait: &impl PollWait,
) {
    let interval = Duration::from_secs(config.copilot_refresh_seconds);
    while !wait.stopped() {
        poll_copilot_once(storage, probe, config, clock);
        if wait.wait(interval) {
            break;
        }
    }
}

fn run_vibe_poll_loop<P: VibeProbe>(
    storage: &Storage,
    probe: &P,
    config: &AppConfig,
    clock: &impl Clock,
    wait: &impl PollWait,
) {
    let interval = Duration::from_secs(config.vibe_refresh_seconds);
    while !wait.stopped() {
        poll_vibe_once(storage, probe, config, clock);
        if wait.wait(interval) {
            break;
        }
    }
}

fn poll_vibe_once(
    storage: &Storage,
    probe: &impl VibeProbe,
    config: &AppConfig,
    clock: &impl Clock,
) {
    let now = clock.now_millis();
    if storage
        .record_provider_attempt(Provider::MistralVibe, now)
        .is_err()
    {
        return;
    }
    let observation = match probe.read(now) {
        Ok(observation) => observation,
        Err(error) => {
            let _ = storage.record_provider_failure(Provider::MistralVibe, now, error.class());
            return;
        }
    };
    let batch = normalize_rows(observation.snapshots);
    if persist_success(storage, &batch.accepted, config, clock).is_err() {
        let _ = storage.record_provider_failure(Provider::MistralVibe, now, "storage");
        return;
    }
    let _ = storage.record_provider_success(Provider::MistralVibe, now);
}

fn poll_codex_once(
    storage: &Storage,
    probe: &impl CodexProbe,
    config: &AppConfig,
    clock: &impl Clock,
) {
    let now = clock.now_millis();
    if storage
        .record_provider_attempt(Provider::Codex, now)
        .is_err()
    {
        return;
    }
    let observation = match probe.read(now) {
        Ok(observation) => observation,
        Err(error) => {
            let _ = storage.record_provider_failure(Provider::Codex, now, codex_error_class(error));
            return;
        }
    };
    let batch = normalize_rows(observation.snapshots);
    if persist_success(storage, &batch.accepted, config, clock).is_err() {
        let _ = storage.record_provider_failure(Provider::Codex, now, "storage");
        return;
    }
    let _ = storage.record_provider_success(Provider::Codex, now);
}

fn poll_copilot_once(
    storage: &Storage,
    probe: &impl CopilotProbe,
    config: &AppConfig,
    clock: &impl Clock,
) {
    let now = clock.now_millis();
    if storage
        .record_provider_attempt(Provider::GitHubCopilot, now)
        .is_err()
    {
        return;
    }
    let observation = match probe.read(now) {
        Ok(observation) => observation,
        Err(error) => {
            let _ = storage.record_provider_failure(Provider::GitHubCopilot, now, error.class());
            return;
        }
    };
    let batch = normalize_rows(observation.snapshots);
    if persist_success(storage, &batch.accepted, config, clock).is_err() {
        let _ = storage.record_provider_failure(Provider::GitHubCopilot, now, "storage");
        return;
    }
    let _ = storage.record_provider_success(Provider::GitHubCopilot, now);
}

fn persist_success(
    storage: &Storage,
    snapshots: &[QuotaSnapshot],
    config: &AppConfig,
    clock: &impl Clock,
) -> Result<(), crate::storage::StorageError> {
    storage.insert_snapshots(snapshots)?;
    let events = AlertEngine::new(config.clone()).process(storage, snapshots, clock)?;
    let mut hidden_terminal = TerminalNotifier::new(io::sink(), false);
    let mut desktop = DesktopNotifier;
    let native = config
        .native_notifications
        .then_some(&mut desktop as &mut dyn crate::notify::Notifier);
    let _ = deliver(&events, &mut hidden_terminal, native);
    let now = clock.now_millis();
    let retention_millis = i64::from(config.retention_days).saturating_mul(86_400_000);
    let cutoff = now.saturating_sub(retention_millis).max(0);
    storage.prune_before(cutoff)?;
    storage.prune_alerts_before(cutoff)?;
    Ok(())
}

fn codex_error_class(error: CodexError) -> &'static str {
    match error {
        CodexError::Spawn => "spawn",
        CodexError::Transport { .. } => "transport",
        CodexError::Timeout { .. } => "timeout",
        CodexError::Protocol { .. } => "protocol",
        CodexError::Rpc { .. } => "rpc",
    }
}

#[cfg(test)]
#[path = "dashboard_polling_tests.rs"]
mod dashboard_polling_tests;
