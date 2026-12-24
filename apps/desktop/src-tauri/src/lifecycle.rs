use std::collections::HashMap;
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::commands::config::AppState;
use crate::mihomo::process::MihomoProcess;
use crate::proxy_runtime::NetworkContentCheck;
use crate::proxy_runtime::{
    find_available_port, prepare_runtime_generation_with_port,
    verify_startup_proxy_content, verify_startup_proxy_content_with_cancellation,
    VerifyAttemptCounts, PreparedRuntime,
};
use crate::storage::app_config::AppConfig;
use crate::system::{MacOsSystemProxyControl, SystemProxyControl};
use crate::traffic_monitor::{TrafficMonitor, TrafficSample};

pub(crate) mod dns_watch;
use dns_watch::DnsChangeWatch;

#[derive(Debug, Clone, Default)]
pub struct RuntimeSnapshot {
    pub connected_at: Option<Instant>,
    pub running_node_id: Option<String>,
    pub running_node_name: Option<String>,
    pub running_group_id: Option<String>,
    pub clash_api_port: Option<u16>,
    pub listen_port: Option<u16>,
    pub config_path: Option<PathBuf>,
    /// Explicit ownership token for the unique generated directory backing the
    /// active process. Never derived from an arbitrary config path.
    pub owned_runtime_dir: Option<PathBuf>,
    /// Random app-issued identity for routing connection operations without
    /// accepting controller ports from IPC.
    pub controller_scope: Option<String>,
    pub generation: u64,
    /// Traffic belongs to the same live core across routing revisions.
    pub traffic_generation: u64,
    /// System DNS upstreams baked into the active TUN config; None in system
    /// mode or before a TUN generation.
    pub tun_dns_upstreams: Option<Vec<String>>,
    /// Whether the root worker enabled the persistent fake-IP store on the
    /// core it started (reported in its `started` handshake from `mihomo -v`).
    /// False on every other core, including an unpatched helper build, in
    /// which case DNS changes only notify.
    pub fake_ip_continuity: bool,
}

/// Why a routing reload is requested. The DNS watch uses a distinct origin so
/// a failed reload never tears the live core down (a queued user disconnect
/// behind the reload was the source of the earlier bad-fd flood).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReloadOrigin {
    User,
    DnsWatch,
}

struct DrainingCore {
    process: Arc<MihomoProcess>,
    clash_api_port: Option<u16>,
    controller_scope: Option<String>,
    owned_runtime_dir: Option<PathBuf>,
}

#[derive(Clone)]
struct ControllerTarget {
    scope: String,
    port: u16,
}

#[derive(Clone, PartialEq, Eq)]
struct ConnectionRoute {
    scope: String,
    connection_id: String,
}

pub struct ProxyState {
    process: Mutex<Arc<MihomoProcess>>,
    draining_cores: Arc<Mutex<Vec<Arc<DrainingCore>>>>,
    connection_routes: Mutex<HashMap<String, ConnectionRoute>>,
    /// Ownership during the narrow start/verify window before a runtime is
    /// published. Retained when process exit cannot be confirmed.
    pending_runtime_dir: Mutex<Option<PathBuf>>,
    pub operation_lock: Arc<Mutex<()>>,
    pub runtime: Mutex<RuntimeSnapshot>,
    pub system_proxy: Arc<dyn SystemProxyControl>,
    pub listen_port: u16,
    traffic: TrafficMonitor,
    /// Latched once Quit/startup-exit shutdown begins. A lifecycle operation
    /// already queued on `operation_lock` must fail fast after acquiring the
    /// lock instead of starting a new mihomo while the app exits.
    shutdown_intent: AtomicBool,
    /// Number of disconnects waiting for the operation lock. Raised before
    /// locking so a connect in its retry window cancels promptly; each guard
    /// is dropped once its disconnect holds the lock. A counter (not a bool)
    /// keeps two concurrent disconnects correct and a stale increment from
    /// cancelling a later connect.
    disconnect_intent: AtomicUsize,
    owns_system_proxy: AtomicBool,
    /// One-shot handoff of the successful connect-time content checks for the
    /// immediately following preflight request. At most 3 s fresh.
    preflight_handoff: Mutex<Option<PreflightHandoff>>,
    phase: Mutex<Option<&'static str>>,
}

pub struct OperationPhase<'a>(&'a ProxyState);
impl Drop for OperationPhase<'_> {
    fn drop(&mut self) {
        if let Ok(mut phase) = self.0.phase.lock() {
            *phase = None;
        }
    }
}

/// Decrements the pending-disconnect counter when the disconnect has either
/// acquired the operation lock or abandoned the attempt.
pub(crate) struct DisconnectIntentGuard<'a> {
    state: &'a ProxyState,
}
impl Drop for DisconnectIntentGuard<'_> {
    fn drop(&mut self) {
        self.state
            .disconnect_intent
            .fetch_sub(1, Ordering::SeqCst);
    }
}
impl ProxyState {
    pub fn operation_phase(&self, phase: &'static str) -> OperationPhase<'_> {
        if let Ok(mut current) = self.phase.lock() {
            *current = Some(phase);
        }
        OperationPhase(self)
    }
    pub fn phase(&self) -> Option<&'static str> {
        self.phase.lock().ok().and_then(|p| *p)
    }
    pub fn routing_changed(&self, node: Option<(String, String)>) -> Result<(), String> {
        self.clear_preflight_handoff();
        let mut runtime = self.runtime.lock().map_err(|e| e.to_string())?;
        runtime.generation = runtime.generation.saturating_add(1);
        if let Some((id, name)) = node {
            runtime.running_node_id = Some(id);
            runtime.running_node_name = Some(name);
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct PreflightHandoff {
    pub generation: u64,
    pub listen_port: u16,
    pub node_id: String,
    pub group_id: String,
    pub recorded_at: Instant,
    pub checks: Vec<NetworkContentCheck>,
}

/// Max freshness for the one-shot connect-to-preflight handoff.
pub const PREFLIGHT_HANDOFF_TTL: Duration = Duration::from_secs(3);

impl ProxyState {
    pub fn production() -> Self {
        Self::new(
            MihomoProcess::new(),
            Arc::new(MacOsSystemProxyControl),
            2080,
        )
    }

    pub fn production_with_lock(operation_lock: Arc<Mutex<()>>) -> Self {
        Self {
            process: Mutex::new(Arc::new(MihomoProcess::new())),
            draining_cores: Arc::new(Mutex::new(Vec::new())),
            connection_routes: Mutex::new(HashMap::new()),
            pending_runtime_dir: Mutex::new(None),
            operation_lock,
            runtime: Mutex::new(RuntimeSnapshot::default()),
            system_proxy: Arc::new(MacOsSystemProxyControl),
            listen_port: 2080,
            traffic: TrafficMonitor::new(),
            shutdown_intent: AtomicBool::new(false),
            disconnect_intent: AtomicUsize::new(0),
            owns_system_proxy: AtomicBool::new(false),
            preflight_handoff: Mutex::new(None),
            phase: Mutex::new(None),
        }
    }

    pub fn new(
        process: MihomoProcess,
        system_proxy: Arc<dyn SystemProxyControl>,
        listen_port: u16,
    ) -> Self {
        Self {
            process: Mutex::new(Arc::new(process)),
            draining_cores: Arc::new(Mutex::new(Vec::new())),
            connection_routes: Mutex::new(HashMap::new()),
            pending_runtime_dir: Mutex::new(None),
            operation_lock: Arc::new(Mutex::new(())),
            runtime: Mutex::new(RuntimeSnapshot::default()),
            system_proxy,
            listen_port,
            traffic: TrafficMonitor::new(),
            shutdown_intent: AtomicBool::new(false),
            disconnect_intent: AtomicUsize::new(0),
            owns_system_proxy: AtomicBool::new(false),
            preflight_handoff: Mutex::new(None),
            phase: Mutex::new(None),
        }
    }

    pub fn new_with_lock(
        process: MihomoProcess,
        system_proxy: Arc<dyn SystemProxyControl>,
        listen_port: u16,
        operation_lock: Arc<Mutex<()>>,
    ) -> Self {
        Self {
            process: Mutex::new(Arc::new(process)),
            draining_cores: Arc::new(Mutex::new(Vec::new())),
            connection_routes: Mutex::new(HashMap::new()),
            pending_runtime_dir: Mutex::new(None),
            operation_lock,
            runtime: Mutex::new(RuntimeSnapshot::default()),
            system_proxy,
            listen_port,
            traffic: TrafficMonitor::new(),
            shutdown_intent: AtomicBool::new(false),
            disconnect_intent: AtomicUsize::new(0),
            owns_system_proxy: AtomicBool::new(false),
            preflight_handoff: Mutex::new(None),
            phase: Mutex::new(None),
        }
    }

    fn clear_owned_system_proxy(&self) -> Result<(), String> {
        if !self.owns_system_proxy.load(Ordering::SeqCst) {
            return Ok(());
        }
        self.system_proxy.clear()?;
        self.owns_system_proxy.store(false, Ordering::SeqCst);
        Ok(())
    }

    /// True once Quit/startup-exit shutdown has been requested.
    pub fn is_shutting_down(&self) -> bool {
        self.shutdown_intent.load(Ordering::SeqCst)
    }

    fn mark_shutting_down(&self) {
        self.shutdown_intent.store(true, Ordering::SeqCst);
    }

    /// Raise a pending-disconnect intent before waiting for the operation
    /// lock. The returned guard drops the count once the disconnect holds the
    /// lock (or the lock attempt fails), so the intent never outlives it.
    fn raise_disconnect_intent(&self) -> DisconnectIntentGuard<'_> {
        self.disconnect_intent.fetch_add(1, Ordering::SeqCst);
        DisconnectIntentGuard { state: self }
    }

    /// A disconnect is queued but has not yet acquired the operation lock.
    pub(crate) fn disconnect_pending(&self) -> bool {
        self.disconnect_intent.load(Ordering::SeqCst) > 0
    }

    fn connect_cancelled(&self) -> bool {
        self.is_shutting_down() || self.disconnect_pending()
    }

    /// Latch shutdown intent BEFORE waiting for the operation lock, so an
    /// operation queued ahead of shutdown cannot win and start a new runtime.
    fn guard_after_lock(&self) -> Result<(), String> {
        if self.is_shutting_down() {
            Err("Pingu is shutting down".to_string())
        } else {
            Ok(())
        }
    }

    /// Consume the one-shot connect handoff if it exactly matches the runtime
    /// the preflight is about to describe and is still fresh.
    pub fn take_preflight_handoff(
        &self,
        generation: u64,
        listen_port: u16,
        node_id: &str,
        group_id: &str,
    ) -> Option<Vec<NetworkContentCheck>> {
        let mut handoff = self.preflight_handoff.lock().ok()?;
        let candidate = handoff.take()?;
        let fresh = candidate.recorded_at.elapsed() <= PREFLIGHT_HANDOFF_TTL;
        let matches = candidate.generation == generation
            && candidate.listen_port == listen_port
            && candidate.node_id == node_id
            && candidate.group_id == group_id;
        if fresh && matches {
            Some(candidate.checks)
        } else {
            None
        }
    }

    fn store_preflight_handoff(
        &self,
        runtime: &RuntimeLaunch,
        generation: u64,
        checks: Vec<NetworkContentCheck>,
    ) {
        if let Ok(mut handoff) = self.preflight_handoff.lock() {
            *handoff = Some(PreflightHandoff {
                generation,
                listen_port: runtime.listen_port,
                node_id: runtime.node_id.clone(),
                group_id: runtime.group_id.clone(),
                recorded_at: Instant::now(),
                checks,
            });
        }
    }

    fn clear_preflight_handoff(&self) {
        if let Ok(mut handoff) = self.preflight_handoff.lock() {
            *handoff = None;
        }
    }

    /// Latest traffic sample for the active runtime generation. Never blocks
    /// on network I/O; speeds/totals come from the lifecycle-owned background
    /// reader and reset to zero when disconnected or after a generation switch.
    pub fn traffic_snapshot(&self) -> TrafficSample {
        match self.runtime_snapshot() {
            Ok(snapshot) if snapshot.connected_at.is_some() => {
                self.traffic.snapshot(snapshot.traffic_generation)
            }
            _ => TrafficSample::default(),
        }
    }

    pub fn runtime_snapshot(&self) -> Result<RuntimeSnapshot, String> {
        self.runtime
            .lock()
            .map(|snapshot| snapshot.clone())
            .map_err(|error| error.to_string())
    }

    pub fn is_running(&self) -> bool {
        self.active_process()
            .map(|process| process.is_running())
            .unwrap_or(false)
    }

    pub fn get_logs(&self) -> Vec<crate::mihomo::process::LogEntry> {
        self.active_process()
            .map(|process| process.get_logs())
            .unwrap_or_default()
    }

    pub fn clear_logs(&self) {
        if let Ok(process) = self.active_process() {
            process.clear_logs();
        }
    }

    /// Append a lifecycle/app-level line through the same in-memory ring and
    /// daily log file as core output. Used for startup visibility, which must
    /// be present even before a core process exists.
    pub fn add_app_log(&self, level: &str, message: &str) {
        if let Ok(process) = self.active_process() {
            process.add_log(level, message);
        }
    }

    pub fn active_listen_port(&self) -> u16 {
        self.runtime_snapshot()
            .ok()
            .and_then(|snapshot| snapshot.listen_port)
            .unwrap_or(self.listen_port)
    }

    fn active_process(&self) -> Result<Arc<MihomoProcess>, String> {
        self.process
            .lock()
            .map(|process| Arc::clone(&process))
            .map_err(|error| error.to_string())
    }

    fn managed_controller_targets_locked(&self) -> Result<Vec<ControllerTarget>, String> {
        let mut targets = Vec::new();
        let snapshot = self.runtime_snapshot()?;
        if snapshot.connected_at.is_some() && self.active_process()?.is_running() {
            if let (Some(scope), Some(port)) = (snapshot.controller_scope, snapshot.clash_api_port)
            {
                targets.push(ControllerTarget { scope, port });
            }
        }
        let draining = self
            .draining_cores
            .lock()
            .map_err(|error| error.to_string())?;
        for core in draining.iter() {
            if !core.process.is_running() {
                continue;
            }
            if let (Some(scope), Some(port)) = (&core.controller_scope, core.clash_api_port) {
                targets.push(ControllerTarget {
                    scope: scope.clone(),
                    port,
                });
            }
        }
        Ok(targets)
    }

    /// Aggregate the app-owned active and draining controllers under the same
    /// operation lock used by lifecycle transitions. Returned IDs are opaque
    /// capabilities stored in an app-side route table; they contain no port.
    pub fn list_managed_connections(
        &self,
    ) -> Result<crate::mihomo::controller::Connections, String> {
        let _operation = self
            .operation_lock
            .lock()
            .map_err(|_| "Operation unavailable".to_string())?;
        self.guard_after_lock()?;
        let targets = self.managed_controller_targets_locked()?;
        if targets.is_empty() {
            return Err("Connect Mihomo first.".into());
        }

        let mut snapshots = Vec::new();
        let mut errors = Vec::new();
        for target in targets {
            match crate::mihomo::controller::connections(target.port) {
                Ok(snapshot) => snapshots.push((target, snapshot)),
                Err(error) => errors.push(format!(
                    "A managed Mihomo controller could not be queried: {error}"
                )),
            }
        }
        // Never publish a deceptively fresh partial snapshot: the UI retains
        // its previous complete snapshot on error, and the route map stays
        // untouched so an existing opaque ID can still be closed safely.
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }

        let existing = self
            .connection_routes
            .lock()
            .map_err(|_| "Connection routes unavailable".to_string())?
            .clone();
        let reverse = existing
            .iter()
            .map(|(opaque_id, route)| {
                (
                    (route.scope.clone(), route.connection_id.clone()),
                    opaque_id.clone(),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut refreshed = HashMap::new();
        let mut aggregate = crate::mihomo::controller::Connections {
            upload_total: 0,
            download_total: 0,
            connections: Vec::new(),
        };
        for (target, snapshot) in snapshots {
            aggregate.upload_total = aggregate.upload_total.saturating_add(snapshot.upload_total);
            aggregate.download_total = aggregate
                .download_total
                .saturating_add(snapshot.download_total);
            for mut connection in snapshot.connections {
                let route = ConnectionRoute {
                    scope: target.scope.clone(),
                    connection_id: connection.id,
                };
                let opaque_id = reverse
                    .get(&(route.scope.clone(), route.connection_id.clone()))
                    .cloned()
                    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
                refreshed.insert(opaque_id.clone(), route);
                connection.id = opaque_id;
                aggregate.connections.push(connection);
            }
        }
        *self
            .connection_routes
            .lock()
            .map_err(|_| "Connection routes unavailable".to_string())? = refreshed;
        Ok(aggregate)
    }

    pub fn close_managed_connection(&self, opaque_id: &str) -> Result<(), String> {
        let _operation = self
            .operation_lock
            .lock()
            .map_err(|_| "Operation unavailable".to_string())?;
        self.guard_after_lock()?;
        let route = self
            .connection_routes
            .lock()
            .map_err(|_| "Connection routes unavailable".to_string())?
            .get(opaque_id)
            .cloned()
            .ok_or("Connection is no longer managed.")?;
        let target = self
            .managed_controller_targets_locked()?
            .into_iter()
            .find(|target| target.scope == route.scope);
        let Some(target) = target else {
            if let Ok(mut routes) = self.connection_routes.lock() {
                routes.remove(opaque_id);
            }
            return Err("Connection is no longer managed.".into());
        };
        crate::mihomo::controller::close(target.port, Some(&route.connection_id))?;
        if let Ok(mut routes) = self.connection_routes.lock() {
            routes.remove(opaque_id);
        }
        Ok(())
    }

    pub fn close_all_managed_connections(&self) -> Result<(), String> {
        let _operation = self
            .operation_lock
            .lock()
            .map_err(|_| "Operation unavailable".to_string())?;
        self.guard_after_lock()?;
        let targets = self.managed_controller_targets_locked()?;
        if targets.is_empty() {
            return Err("Connect Mihomo first.".into());
        }
        let mut errors = Vec::new();
        for target in &targets {
            if let Err(error) = crate::mihomo::controller::close(target.port, None) {
                errors.push(error);
            }
        }
        if errors.is_empty() {
            let scopes = targets
                .iter()
                .map(|target| target.scope.as_str())
                .collect::<Vec<_>>();
            if let Ok(mut routes) = self.connection_routes.lock() {
                routes.retain(|_, route| !scopes.contains(&route.scope.as_str()));
            }
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    fn stop_all_processes(&self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Ok(process) = self.active_process() {
            let owned_runtime_dir = self
                .runtime_snapshot()
                .ok()
                .and_then(|snapshot| snapshot.owned_runtime_dir);
            match process.stop() {
                Ok(()) => {
                    if let Err(error) = remove_owned_runtime_dir(owned_runtime_dir.as_deref()) {
                        errors.push(error);
                    }
                    let pending_runtime_dir = self
                        .pending_runtime_dir
                        .lock()
                        .map_err(|error| error.to_string())?
                        .clone();
                    if pending_runtime_dir != owned_runtime_dir {
                        if let Err(error) = remove_owned_runtime_dir(pending_runtime_dir.as_deref())
                        {
                            errors.push(error);
                        }
                    }
                    if errors.is_empty() {
                        if let Ok(mut pending) = self.pending_runtime_dir.lock() {
                            *pending = None;
                        }
                    }
                }
                Err(error) => {
                    // Keep artifacts while process exit is not confirmed.
                    errors.push(error);
                }
            }
        }
        let draining = self
            .draining_cores
            .lock()
            .map_err(|error| error.to_string())?
            .clone();
        for core in draining {
            match core.process.stop() {
                Ok(()) => {
                    if let Err(error) = remove_owned_runtime_dir(core.owned_runtime_dir.as_deref())
                    {
                        errors.push(error);
                    } else if let Ok(mut registered) = self.draining_cores.lock() {
                        registered.retain(|item| !Arc::ptr_eq(item, &core));
                    }
                }
                Err(error) => {
                    // Keep the core registered: its process exit is not yet
                    // confirmed, so both endpoint ownership and artifacts stay.
                    errors.push(error);
                }
            }
        }
        if errors.is_empty() {
            if let Ok(mut routes) = self.connection_routes.lock() {
                routes.clear();
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }
}

fn remove_owned_runtime_dir(path: Option<&Path>) -> Result<(), String> {
    let Some(path) = path else {
        return Ok(());
    };
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "Failed to remove owned runtime directory {}: {error}",
            path.display()
        )),
    }
}

fn cleanup_confirmed_dead_active_runtime(proxy_state: &ProxyState) -> Result<(), String> {
    let process = proxy_state.active_process()?;
    if process.is_running() {
        return Err("mihomo is already running".into());
    }
    // `is_running == false` can also mean `try_wait` failed. `stop()` is the
    // ownership barrier: its success now requires a successful wait (or an
    // already-confirmed empty child slot), and retains the child on wait error.
    process.stop()?;
    let snapshot = proxy_state.runtime_snapshot()?;
    remove_owned_runtime_dir(snapshot.owned_runtime_dir.as_deref())?;
    let pending_runtime_dir = proxy_state
        .pending_runtime_dir
        .lock()
        .map_err(|error| error.to_string())?
        .clone();
    if pending_runtime_dir != snapshot.owned_runtime_dir {
        remove_owned_runtime_dir(pending_runtime_dir.as_deref())?;
    }
    if let Ok(mut pending) = proxy_state.pending_runtime_dir.lock() {
        *pending = None;
    }
    if snapshot.connected_at.is_some()
        || snapshot.config_path.is_some()
        || snapshot.owned_runtime_dir.is_some()
    {
        set_runtime_disconnected(proxy_state)?;
    }
    Ok(())
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct LifecycleError {
    pub code: String,
    pub message: String,
    pub retryable: bool,
    pub config_applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_connections: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl LifecycleError {
    pub fn external(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self::failed(code, message, retryable)
    }

    fn failed(code: &str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            retryable,
            config_applied: false,
            active_connections: None,
            reason: None,
        }
    }
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}", self.message)
    }
}

pub struct RuntimeLaunch {
    pub config_path: PathBuf,
    pub owned_runtime_dir: Option<PathBuf>,
    pub node_id: String,
    pub node_name: String,
    pub node_address: String,
    pub node_port: u16,
    pub group_id: String,
    pub group_name: String,
    pub clash_api_port: u16,
    pub listen_port: u16,
    pub tun_dns_upstreams: Option<Vec<String>>,
    /// Capability of the core this launch will start; filled from the worker
    /// handshake after the privileged process starts.
    pub fake_ip_continuity: bool,
}

/// Pluggable clock so retry budgets can be driven deterministically in tests.
pub(crate) trait StartupClock {
    fn now(&self) -> Instant;
    fn sleep(&self, duration: Duration);
}

/// Production clock backed by the monotonic system clock and real sleeps.
pub(crate) struct RealStartupClock;

impl StartupClock for RealStartupClock {
    fn now(&self) -> Instant {
        Instant::now()
    }
    fn sleep(&self, duration: Duration) {
        std::thread::sleep(duration);
    }
}

/// Cap a single attempt's request timeout so one slow controller call can
/// never consume the whole startup budget.
const STARTUP_ATTEMPT_TIMEOUT_CAP: Duration = Duration::from_secs(2);
/// Floor so a zero remaining deadline still makes one real (bounded) attempt.
const STARTUP_ATTEMPT_TIMEOUT_MIN: Duration = Duration::from_millis(100);
/// Cancellation is observed at least this often inside a backoff sleep.
const RETRY_CANCEL_SLICE: Duration = Duration::from_millis(50);

/// Poll a startup step until it succeeds, fails with a non-transient error, or
/// the deadline expires. The last error is returned on timeout. A zero deadline
/// gives single-shot behaviour (the first attempt is still made). Each attempt
/// receives the remaining budget (capped/floored) as its request timeout, so a
/// request that blocks for its full timeout cannot blow past the deadline plus
/// one minimum attempt. `cancelled` aborts promptly (disconnect/quit).
fn retry_until<T>(
    deadline: Duration,
    interval: Duration,
    op: impl FnMut(Duration) -> Result<T, String>,
    transient: impl Fn(&str) -> bool,
    cancelled: impl Fn() -> bool,
) -> Result<T, String> {
    retry_until_with_clock(
        &RealStartupClock,
        deadline,
        interval,
        op,
        transient,
        cancelled,
    )
}

fn retry_until_with_clock<T, C: StartupClock>(
    clock: &C,
    deadline: Duration,
    interval: Duration,
    mut op: impl FnMut(Duration) -> Result<T, String>,
    transient: impl Fn(&str) -> bool,
    cancelled: impl Fn() -> bool,
) -> Result<T, String> {
    let started = clock.now();
    let mut last_error: Option<String> = None;
    loop {
        if cancelled() {
            return Err("Connect cancelled".to_string());
        }
        let remaining = deadline.saturating_sub(clock.now().duration_since(started));
        let timeout = remaining.min(STARTUP_ATTEMPT_TIMEOUT_CAP).max(STARTUP_ATTEMPT_TIMEOUT_MIN);
        let error = match op(timeout) {
            Ok(value) => return Ok(value),
            Err(error) => {
                if !transient(&error) {
                    return Err(error);
                }
                error
            }
        };
        // A transport timeout on the final sliver must not replace a more
        // specific transient answer from an earlier attempt.
        let keep_previous = is_transient_controller_error(&error)
            && last_error.as_deref().is_some_and(|previous| previous != error);
        if !keep_previous {
            last_error = Some(error);
        }
        if cancelled() {
            return Err("Connect cancelled".to_string());
        }
        let remaining = deadline.saturating_sub(clock.now().duration_since(started));
        if remaining.is_zero() {
            return Err(last_error.expect("at least one transient attempt ran"));
        }
        // Back off only for the budget left; slice the wait so disconnect/quit
        // is observed within RETRY_CANCEL_SLICE rather than after a full sleep.
        let mut sleep_left = interval.min(remaining);
        while sleep_left > Duration::ZERO {
            if cancelled() {
                return Err("Connect cancelled".to_string());
            }
            let slice = sleep_left.min(RETRY_CANCEL_SLICE);
            clock.sleep(slice);
            sleep_left = sleep_left.saturating_sub(slice);
        }
    }
}

/// Controller transport failures mean the API is not serving yet; an HTTP
/// status response is a definite controller answer and must not be retried.
fn is_transient_controller_error(error: &str) -> bool {
    error == "Mihomo controller unavailable."
}

fn is_transient_selection_error(error: &str) -> bool {
    is_transient_controller_error(error) || error == "Active selection unavailable"
}

fn is_transient_tun_error(error: &str) -> bool {
    is_transient_controller_error(error)
        || error.contains("did not enable its TUN interface")
        || error.contains("configured TUN interface is missing")
}

const STARTUP_POLL_INTERVAL: Duration = Duration::from_millis(200);
const NODE_SELECTION_DEADLINE: Duration = Duration::from_secs(5);
const TUN_READY_DEADLINE: Duration = Duration::from_secs(8);

/// Per-stage connect timings logged once after every connect attempt.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ConnectTiming {
    pub prepare_ms: u64,
    pub core_start_ms: u64,
    pub ready_ms: u64,
    pub select_ms: u64,
    pub tun_ms: u64,
    pub verify_ms: u64,
    pub system_proxy_ms: u64,
    pub total_ms: u64,
    /// Per-probe verify attempts in egress/Cloudflare/Google order; zero when
    /// verification never ran.
    pub verify_attempts: VerifyAttemptCounts,
}

impl ConnectTiming {
    pub(crate) fn line(&self) -> String {
        format!(
            "Connect timing (ms): prepare={}, core_start={}, ready={}, select={}, tun={}, verify={}, system_proxy={}, total={}, verify_attempts={}/{}/{}",
            self.prepare_ms,
            self.core_start_ms,
            self.ready_ms,
            self.select_ms,
            self.tun_ms,
            self.verify_ms,
            self.system_proxy_ms,
            self.total_ms,
            self.verify_attempts.egress,
            self.verify_attempts.cloudflare,
            self.verify_attempts.google
        )
    }
}

pub fn connect_core(app_state: &AppState, proxy_state: &ProxyState) -> Result<(), String> {
    let _operation = proxy_state
        .operation_lock
        .lock()
        .map_err(|error| format!("Lifecycle lock failed: {error}"))?;
    proxy_state.guard_after_lock()?;

    if proxy_state.is_running() {
        return Err("mihomo is already running".to_string());
    }
    let _phase = proxy_state.operation_phase("connecting");
    cleanup_confirmed_dead_active_runtime(proxy_state)?;

    let mut timing = ConnectTiming::default();
    let started = Instant::now();
    let outcome = connect_core_stages(app_state, proxy_state, &mut timing);
    timing.total_ms = started.elapsed().as_millis() as u64;
    // One line per attempt, success or failure; never mask the real outcome.
    // The error line is written on every connect path (startup, tray, UI) so
    // the persistent log carries the failure reason next to the timing line.
    if let Ok(process) = proxy_state.active_process() {
        process.add_log("info", &timing.line());
        if let Err(error) = &outcome {
            process.add_log("error", &format!("Connect failed: {error}"));
        }
    }
    outcome
}

fn connect_core_stages(
    app_state: &AppState,
    proxy_state: &ProxyState,
    timing: &mut ConnectTiming,
) -> Result<(), String> {
    let stage_started = Instant::now();
    let gate_config = app_state
        .config
        .lock()
        .map_err(|_| "Configuration unavailable")?
        .clone();
    crate::chain::prepare_gate(&gate_config)
        .map_err(|error| format!("Automatic network access failed: {error}"))?;
    let mut runtime = prepare_runtime_launch(app_state, proxy_state)?;
    timing.prepare_ms = stage_started.elapsed().as_millis() as u64;
    if let Err(error) = proxy_state.guard_after_lock() {
        return Err(cleanup_unstarted_runtime(&runtime, error));
    }

    let process = proxy_state.active_process()?;
    *proxy_state
        .pending_runtime_dir
        .lock()
        .map_err(|error| error.to_string())? = runtime.owned_runtime_dir.clone();
    let stage_started = Instant::now();
    let start_result = process.start(runtime.config_path.to_str().ok_or("Invalid path")?);
    timing.core_start_ms = stage_started.elapsed().as_millis() as u64;
    if let Err(error) = start_result {
        let error = cleanup_unstarted_runtime(&runtime, error);
        if !runtime
            .owned_runtime_dir
            .as_ref()
            .is_some_and(|path| path.exists())
        {
            if let Ok(mut pending) = proxy_state.pending_runtime_dir.lock() {
                *pending = None;
            }
        }
        return Err(error);
    }

    let stage_started = Instant::now();
    let ready_result =
        wait_for_candidate_ready(&process, runtime.listen_port, runtime.clash_api_port);
    timing.ready_ms = stage_started.elapsed().as_millis() as u64;
    if let Err(error) = ready_result {
        return Err(cleanup_runtime_failure_locked(
            proxy_state,
            runtime.owned_runtime_dir.as_deref(),
            error,
        ));
    }

    // The root worker probed the exact bundled core it spawns (`mihomo -v`)
    // and applied the store mode itself; the `started` handshake carries that
    // capability. A missing field (old helper) or an unprivileged system-proxy
    // core reads false, so the DNS watch stays notify-only until the helper is
    // updated.
    runtime.fake_ip_continuity = process.privileged_fake_ip_continuity();

    // The controller can answer /configs before /proxies is populated; wait
    // out that narrow startup window instead of tearing the core down.
    let stage_started = Instant::now();
    let select_result = retry_until(
        NODE_SELECTION_DEADLINE,
        STARTUP_POLL_INTERVAL,
        |timeout| synchronize_selected_node_with_timeout(&mut runtime, timeout),
        is_transient_selection_error,
        || proxy_state.connect_cancelled(),
    );
    timing.select_ms = stage_started.elapsed().as_millis() as u64;
    if let Err(error) = select_result {
        return Err(cleanup_runtime_failure_locked(
            proxy_state,
            runtime.owned_runtime_dir.as_deref(),
            error,
        ));
    }

    if gate_config.network_mode == crate::system::tun::NetworkMode::Tun {
        // Mihomo starts its REST API before it applies TUN, so a single check
        // can observe enable=false and kill a core that is still starting.
        let stage_started = Instant::now();
        let tun_result = retry_until(
            TUN_READY_DEADLINE,
            STARTUP_POLL_INTERVAL,
            |timeout| {
                crate::system::tun::verify_interface_with(
                    runtime.clash_api_port,
                    timeout,
                    crate::system::tun::interface_device_exists,
                )
            },
            is_transient_tun_error,
            || proxy_state.connect_cancelled(),
        );
        timing.tun_ms = stage_started.elapsed().as_millis() as u64;
        if let Err(error) = tun_result {
            return Err(cleanup_runtime_failure_locked(
                proxy_state,
                runtime.owned_runtime_dir.as_deref(),
                error,
            ));
        }
    }

    // A running local listener only means mihomo parsed the configuration.
    // Verify proxied content (IP, Cloudflare trace, and Google) before
    // claiming the relay is usable or changing the user's system proxy settings.
    let _verifying = proxy_state.operation_phase("verifying");
    let stage_started = Instant::now();
    let verify_report = match verify_startup_proxy_content_with_cancellation(
        runtime.listen_port,
        || proxy_state.connect_cancelled(),
    ) {
        Ok(report) => report,
        Err(failure) => {
            timing.verify_attempts = failure.attempts;
            timing.verify_ms = stage_started.elapsed().as_millis() as u64;
            // A disconnect/quit is a user intent, not a verification fault:
            // report the plain cancellation through the normal cleanup path.
            let error = if failure.cancelled {
                failure.message
            } else {
                format!("VPS content verification failed: {}", failure.message)
            };
            return Err(cleanup_runtime_failure_locked(
                proxy_state,
                runtime.owned_runtime_dir.as_deref(),
                error,
            ));
        }
    };
    timing.verify_attempts = verify_report.attempts;
    let verified_checks = match (|| -> Result<Vec<NetworkContentCheck>, String> {
        let value: serde_json::Value = serde_json::from_slice(
            &std::fs::read(&runtime.config_path).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        crate::egress::verify_runtime(&value, runtime.listen_port)?;
        Ok(verify_report.checks)
    })() {
        Ok(checks) => checks,
        Err(error) => {
            timing.verify_ms = stage_started.elapsed().as_millis() as u64;
            return Err(cleanup_runtime_failure_locked(
                proxy_state,
                runtime.owned_runtime_dir.as_deref(),
                format!("VPS content verification failed: {error}"),
            ))
        }
    };
    timing.verify_ms = stage_started.elapsed().as_millis() as u64;

    // TUN does not intercept applications dialing a stale loopback proxy.
    // Own the verified proxy endpoint in either mode, restoring it on exit.
    let stage_started = Instant::now();
    {
        proxy_state.owns_system_proxy.store(true, Ordering::SeqCst);
        if let Err(error) = proxy_state.system_proxy.set(runtime.listen_port) {
            timing.system_proxy_ms = stage_started.elapsed().as_millis() as u64;
            return Err(cleanup_runtime_failure_locked(
                proxy_state,
                runtime.owned_runtime_dir.as_deref(),
                format!("Failed to configure system proxy: {error}"),
            ));
        }
    }
    timing.system_proxy_ms = stage_started.elapsed().as_millis() as u64;

    if let Err(error) = set_runtime_connected(proxy_state, &runtime, false) {
        return Err(cleanup_runtime_failure_locked(
            proxy_state,
            runtime.owned_runtime_dir.as_deref(),
            format!("Failed to record runtime snapshot: {error}"),
        ));
    }
    // Hand the just-verified checks to the immediately following preflight so
    // the connect UI does not repeat the three network probes. One-shot, ≤3 s,
    // keyed by the exact runtime; never consulted for Gate renewal.
    let generation = proxy_state
        .runtime_snapshot()
        .map(|s| s.generation)
        .unwrap_or(0);
    proxy_state.store_preflight_handoff(&runtime, generation, verified_checks);
    crate::mihomo::rule_cache::refresh_stale(runtime.listen_port);

    proxy_state.active_process()?.add_log(
        "info",
        &format!(
            "Connected to {} ({}:{})",
            runtime.node_name, runtime.node_address, runtime.node_port
        ),
    );
    proxy_state.active_process()?.add_log(
        "info",
        &format!("Active rule group: {}", runtime.group_name),
    );
    proxy_state.active_process()?.add_log(
        "info",
        &format!("System proxy configured on port {}", runtime.listen_port),
    );

    Ok(())
}

pub fn disconnect_core(proxy_state: &ProxyState) -> Result<(), String> {
    // Raise before blocking on the lock so a connect stuck in startup retries
    // observes the pending disconnect and cancels. The guard is dropped once
    // the lock is held; the in-flight connect has then finished (or is about
    // to release the lock after its cancellation cleanup).
    let intent = proxy_state.raise_disconnect_intent();
    let _operation = proxy_state
        .operation_lock
        .lock()
        .map_err(|error| format!("Lifecycle lock failed: {error}"))?;
    drop(intent);
    let _phase = proxy_state.operation_phase("disconnecting");
    disconnect_locked(proxy_state, true)
}

pub fn shutdown_core(proxy_state: &ProxyState) -> Result<(), String> {
    // Latch first: a connect/reload queued on this lock must refuse after the
    // lock is acquired rather than resurrecting mihomo during app exit.
    proxy_state.mark_shutting_down();
    let _operation = proxy_state
        .operation_lock
        .lock()
        .map_err(|error| format!("Lifecycle lock failed: {error}"))?;
    disconnect_locked(proxy_state, false)
}

pub(crate) fn disconnect_locked(proxy_state: &ProxyState, write_log: bool) -> Result<(), String> {
    proxy_state.clear_preflight_handoff();
    let mut errors = Vec::new();

    let all_processes_stopped = match proxy_state.stop_all_processes() {
        Ok(()) => true,
        Err(error) => {
            errors.push(format!("Failed to stop mihomo: {error}"));
            false
        }
    };
    if let Err(error) = proxy_state.clear_owned_system_proxy() {
        errors.push(format!("Failed to clear system proxy: {error}"));
    }
    if all_processes_stopped {
        if let Err(error) = set_runtime_disconnected(proxy_state) {
            errors.push(format!("Failed to clear runtime snapshot: {error}"));
        }
    }

    if errors.is_empty() {
        if write_log {
            let _ = proxy_state
                .active_process()
                .map(|process| process.add_log("info", "Disconnected, system proxy cleared"));
        }
        Ok(())
    } else {
        let combined_error = errors.join("; ");
        let _ = proxy_state
            .active_process()
            .map(|process| process.add_log("error", &combined_error));
        Err(combined_error)
    }
}

pub fn reload_proxy_if_running(
    app_state: &AppState,
    proxy_state: &ProxyState,
) -> Result<(), String> {
    reload_proxy_if_running_with_origin(app_state, proxy_state, ReloadOrigin::User)
}

pub(crate) fn reload_proxy_if_running_with_origin(
    app_state: &AppState,
    proxy_state: &ProxyState,
    origin: ReloadOrigin,
) -> Result<(), String> {
    let _operation = proxy_state
        .operation_lock
        .lock()
        .map_err(|error| format!("Lifecycle lock failed: {error}"))?;
    proxy_state.guard_after_lock()?;

    if !proxy_state.is_running() {
        return Ok(());
    }

    let gate_config = app_state
        .config
        .lock()
        .map_err(|_| "Configuration unavailable")?
        .clone();
    crate::chain::prepare_gate(&gate_config)
        .map_err(|error| format!("Automatic network access failed: {error}"))?;

    // Validate generated routing, then reload the original listener in place.
    let _phase = proxy_state.operation_phase("switching");
    let runtime = prepare_runtime_launch(app_state, proxy_state)?;
    let previous = proxy_state.runtime_snapshot()?;
    hot_swap_runtime(proxy_state, runtime, previous, origin)?;

    proxy_state
        .active_process()?
        .add_log("info", "Reloaded verified routing on the existing listener");

    Ok(())
}

/// One DNS-watch tick. The observation runs only after the gate passes, so
/// system-proxy mode never shells out to `scutil`. The gate owns watcher
/// resetting so a disconnect/system-mode gap can never leave a stale pending
/// window that short-circuits the post-reconnect debounce.
///
/// On a core without fake-IP continuity the stable set is announced once per
/// set (the hotfix behaviour) and a one-time per-connect helper-outdated line
/// is logged; no lock is taken and the controller is never called. On a
/// capable core the watch schedules a throttled, backoff-aware in-place reload
/// through `reload`; the caller supplies that closure so the scheduler stays
/// testable with a counting stub.
pub(crate) fn poll_tun_dns(
    proxy_state: &ProxyState,
    watch: &mut DnsChangeWatch,
    now: Instant,
    observe: impl FnOnce() -> Result<Vec<String>, String>,
    reload: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    // Bind the watch to the connect identity first. A disconnect+reconnect
    // that completes inside a user phase or one 2 s tick never produces a
    // stopped observation, so the scope change is the reliable reset signal;
    // an in-place reload keeps the same scope and leaves watch state alone.
    let snapshot = proxy_state.runtime_snapshot()?;
    watch.note_scope(snapshot.controller_scope.as_deref());
    // A user phase owns the lifecycle right now: skip observation without
    // touching the watcher so an in-flight user reload keeps its own debounce
    // state (its scope is unchanged by the reload).
    if proxy_state.phase().is_some() {
        return Ok(());
    }
    let Some(baseline) = snapshot.tun_dns_upstreams.clone() else {
        // System-proxy mode (no TUN baseline): drop all watch state.
        watch.reset();
        return Ok(());
    };
    if !proxy_state.is_running() {
        // Core stopped: full reset so a reconnect starts a fresh debounce.
        watch.reset();
        return Ok(());
    }
    let continuity = snapshot.fake_ip_continuity;

    if !continuity && watch.outdated_notice_due() {
        let _ = proxy_state.active_process().map(|process| {
            process.add_log(
                "info",
                "Network helper core lacks fake-IP continuity; run --update-network-helper to apply DNS changes automatically",
            )
        });
    }

    let observed = observe();
    match watch.observe(now, Some(&baseline), observed, continuity) {
        Some(dns_watch::DnsDecision::Notify(_)) => {
            let _ = proxy_state.active_process().map(|process| {
                process.add_log("info", "System DNS changed; reconnect to apply")
            });
            Ok(())
        }
        Some(dns_watch::DnsDecision::Reload(servers)) => {
            let result = reload();
            watch.note_attempt(now, &servers, result.is_ok());
            match result {
                Ok(()) => {
                    let _ = proxy_state.active_process().map(|process| {
                        process.add_log(
                            "info",
                            "System DNS changed; routing reloaded without restarting the core",
                        )
                    });
                    Ok(())
                }
                Err(error) => {
                    let _ = proxy_state.active_process().map(|process| {
                        process.add_log(
                            "error",
                            &format!("Automatic DNS reload failed; will back off: {error}"),
                        )
                    });
                    Err(error)
                }
            }
        }
        None => Ok(()),
    }
}

pub fn apply_runtime_config_change<T>(
    app_state: &AppState,
    proxy_state: &ProxyState,
    mutate: impl FnOnce(&mut AppConfig) -> Result<T, String>,
) -> Result<T, LifecycleError> {
    let _operation = proxy_state.operation_lock.lock().map_err(|error| {
        LifecycleError::failed(
            "lifecycle_failed",
            format!("Lifecycle lock failed: {error}"),
            true,
        )
    })?;
    if proxy_state.is_shutting_down() {
        return Err(LifecycleError::failed(
            "lifecycle_failed",
            "Pingu is shutting down",
            false,
        ));
    }
    let _phase = proxy_state.operation_phase("switching");
    // Take only a short config lock to snapshot the candidate input. The
    // shared operation lock (already held) serializes every AppConfig writer,
    // so verification and the hot swap run without holding the config lock
    // and cannot freeze main-thread status/settings/tray reads, while the
    // on-disk/in-memory config cannot drift underneath us.
    let previous_config = {
        let config_guard = app_state
            .config
            .lock()
            .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
        config_guard.clone()
    };
    let mut candidate = previous_config.clone();
    let result = mutate(&mut candidate)
        .map_err(|error| LifecycleError::failed("validation_failed", error, false))?;

    if candidate.proxy_chain.enabled {
        crate::chain::pair(&candidate, &candidate.proxy_chain)
            .map_err(|error| LifecycleError::failed("validation_failed", error, false))?;
    }
    if !proxy_state.is_running() {
        candidate
            .save()
            .map_err(|error| LifecycleError::failed("config_save_failed", error, true))?;
        let mut config_guard = app_state
            .config
            .lock()
            .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
        *config_guard = candidate;
        return Ok(result);
    }

    let previous = proxy_state
        .runtime_snapshot()
        .map_err(|error| LifecycleError::failed("lifecycle_failed", error, true))?;
    // A new ingress has a different source IP at the Reality exit.
    if candidate.proxy_chain.enabled || previous_config.proxy_chain.enabled {
        crate::chain::prepare_gate(&candidate)
            .map_err(|error| LifecycleError::failed("validation_failed", error, false))?;
    }
    let next_generation = previous.generation.saturating_add(1);
    let runtime = prepare_runtime_launch_for_config(&candidate, proxy_state, next_generation)
        .map_err(|error| LifecycleError::failed("validation_failed", error, false))?;

    if let Err(error) = candidate.save() {
        let _ = remove_owned_runtime_dir(runtime.owned_runtime_dir.as_deref());
        return Err(LifecycleError::failed("config_save_failed", error, true));
    }
    if let Err(error) = hot_swap_runtime(proxy_state, runtime, previous, ReloadOrigin::User) {
        // Restore the pre-swap config so neither disk nor memory can describe
        // a runtime that never went live. The operation lock is still held, so
        // no other writer raced this swap.
        let restore_error = previous_config.save().err();
        if let Ok(mut config_guard) = app_state.config.lock() {
            *config_guard = previous_config;
        }
        let error = match restore_error {
            Some(restore) => format!("{error}; saved configuration rollback failed: {restore}"),
            None => error,
        };
        return Err(LifecycleError::failed("lifecycle_failed", error, true));
    }
    let mut config_guard = app_state
        .config
        .lock()
        .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
    *config_guard = candidate;
    let _ = proxy_state.active_process().map(|process| {
        process.add_log(
            "info",
            "Applied verified routing on the existing proxy port",
        )
    });
    Ok(result)
}

/// Mutate and persist [`AppConfig`] without touching the runtime. Takes the
/// shared operation lock so plain settings writes cannot interleave with a
/// hot swap's candidate/rollback window. The config mutex is held only while
/// cloning and while publishing the committed value — never across mutation
/// I/O or `save`.
pub fn mutate_config_only<T>(
    app_state: &AppState,
    mutate: impl FnOnce(&mut AppConfig) -> Result<T, String>,
) -> Result<T, LifecycleError> {
    let _operation = app_state
        .operation_lock
        .lock()
        .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
    let mut candidate = {
        let config = app_state
            .config
            .lock()
            .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
        config.clone()
    };
    let result = mutate(&mut candidate)
        .map_err(|error| LifecycleError::failed("validation_failed", error, false))?;
    // Commit to disk first; only then publish to in-memory state, so a failed
    // save leaves both unchanged.
    candidate
        .save()
        .map_err(|error| LifecycleError::failed("config_save_failed", error, true))?;
    let mut config = app_state
        .config
        .lock()
        .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
    *config = candidate;
    Ok(result)
}

/// Run an external (OS) side effect and a config update as one atomic critical
/// operation under the shared operation lock: the side effect happens after
/// the config mutex is released, then persistence commits before the in-memory
/// state is republished. Concurrent toggles therefore cannot reorder the OS
/// change and the persisted setting.
pub fn apply_config_with_side_effect<T>(
    app_state: &AppState,
    side_effect: impl FnOnce(&AppConfig) -> Result<(), String>,
    mutate: impl FnOnce(&mut AppConfig) -> Result<T, String>,
) -> Result<T, LifecycleError> {
    let _operation = app_state
        .operation_lock
        .lock()
        .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
    let current = {
        let config = app_state
            .config
            .lock()
            .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
        config.clone()
    };
    // The side effect reads the current configuration without holding the
    // config mutex; the operation lock keeps it coherent.
    side_effect(&current)
        .map_err(|error| LifecycleError::failed("side_effect_failed", error, true))?;

    let mut candidate = current;
    let result = mutate(&mut candidate)
        .map_err(|error| LifecycleError::failed("validation_failed", error, false))?;
    candidate
        .save()
        .map_err(|error| LifecycleError::failed("config_save_failed", error, true))?;
    let mut config = app_state
        .config
        .lock()
        .map_err(|error| LifecycleError::failed("lifecycle_failed", error.to_string(), true))?;
    *config = candidate;
    Ok(result)
}

#[cfg(test)]
const DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const DRAIN_POLL_INTERVAL: Duration = Duration::from_millis(500);

fn synchronize_selected_node(runtime: &mut RuntimeLaunch) -> Result<(), String> {
    synchronize_selected_node_with_timeout(runtime, Duration::from_secs(12))
}

/// Startup variant whose controller request is bounded by the remaining retry
/// budget; the reload path keeps the default 12 s timeout.
fn synchronize_selected_node_with_timeout(
    runtime: &mut RuntimeLaunch,
    timeout: Duration,
) -> Result<(), String> {
    if runtime.node_id == "__chain__" {
        return Ok(());
    }
    let groups =
        crate::mihomo::controller::groups_with_timeout(runtime.clash_api_port, timeout)?;
    let selected = groups
        .iter()
        .find(|g| g.name == "Pingu Proxy")
        .and_then(|g| g.now.as_deref())
        .ok_or("Active selection unavailable")?;
    if selected != format!("{} [{}]", runtime.node_name, runtime.node_id) {
        runtime.node_name = selected.to_string();
        runtime.node_id = "__subscriptions__".into();
    }
    Ok(())
}

/// Reload the active core in place. A generation is a routing revision, never
/// a reason to change the public listener or controller identity.
fn hot_swap_runtime(
    proxy_state: &ProxyState,
    mut runtime: RuntimeLaunch,
    previous: RuntimeSnapshot,
    origin: ReloadOrigin,
) -> Result<(), String> {
    let result = reload_runtime_in_place(proxy_state, &mut runtime, &previous, origin);
    let cleanup = remove_owned_runtime_dir(runtime.owned_runtime_dir.as_deref());
    match (result, cleanup) {
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => {
            // The routing commit succeeded; cleanup must not roll back only the
            // saved configuration while leaving the new runtime active.
            proxy_state.active_process()?.add_log("warn", &error);
            Ok(())
        }
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn reload_runtime_in_place(
    proxy_state: &ProxyState,
    runtime: &mut RuntimeLaunch,
    previous: &RuntimeSnapshot,
    origin: ReloadOrigin,
) -> Result<(), String> {
    reload_runtime_in_place_with(
        proxy_state,
        runtime,
        previous,
        origin,
        verify_startup_proxy_content,
    )
}

fn rollback_payload(
    payload: &str,
    groups: &[crate::mihomo::controller::StrategyGroup],
    continuity: bool,
) -> Result<String, String> {
    let mut value: serde_json::Value = serde_json::from_str(payload).map_err(|e| e.to_string())?;
    if let Some(configured) = value["proxy-groups"].as_array_mut() {
        for group in configured {
            if group["type"] == "select" {
                if let Some(now) = groups
                    .iter()
                    .find(|g| Some(g.name.as_str()) == group["name"].as_str())
                    .and_then(|g| g.now.as_ref())
                {
                    group["default-selected"] = serde_json::json!(now);
                }
            }
        }
    }
    // The rollback must preserve the store mode the running core was started
    // with, exactly like the forward payload: a first failed TUN reload must
    // not roll a persistent pool back to memory (which would stop recording
    // mappings and recreate the fake-IP mismatch on the next reconnect).
    if !value["profile"].is_object() {
        value["profile"] = serde_json::json!({});
    }
    value["profile"]["store-selected"] = serde_json::json!(false);
    value["profile"]["store-fake-ip"] =
        serde_json::json!(reload_store_fake_ip(continuity, &value));
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

/// Whether a reload may keep the persistent fake-IP store: the running core
/// must support continuity and the payload must actually run TUN. The root
/// worker is the only path that creates the stable cache, so a system-proxy
/// core stays memory-only even with a continuity-capable core.
fn reload_store_fake_ip(continuity: bool, payload: &serde_json::Value) -> bool {
    continuity && payload["tun"]["enable"] == true
}

fn reload_runtime_in_place_with(
    proxy_state: &ProxyState,
    runtime: &mut RuntimeLaunch,
    previous: &RuntimeSnapshot,
    origin: ReloadOrigin,
    verify: impl FnOnce(u16) -> Result<Vec<NetworkContentCheck>, String>,
) -> Result<(), String> {
    use crate::mihomo::{controller, private_write};
    let path = previous
        .config_path
        .as_ref()
        .ok_or("Active config unavailable")?;
    let port = previous
        .clash_api_port
        .ok_or("Active controller unavailable")?;
    let listen_port = previous.listen_port.ok_or("Active listener unavailable")?;
    let old_payload = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    // Ordinary selector PUTs do not rewrite the core startup file. Capture
    // the currently selected groups so rollback cannot resurrect an old node.
    // The rollback copy also keeps the running core's store mode.
    let old_payload =
        rollback_payload(&old_payload, &controller::groups(port)?, previous.fake_ip_continuity)?;
    let mut value: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&runtime.config_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    value["mixed-port"] = serde_json::json!(listen_port);
    value["external-controller"] = serde_json::json!(format!("127.0.0.1:{port}"));
    // Preserve the running core's fake-IP store mode across the reload so a
    // reload never flips the pool between memory and the persistent cache. The
    // persistent store is only enabled by the root TUN worker together with
    // its stable cache: a system-proxy core starts with store-fake-ip=false
    // (config_gen) even when the bundled core supports continuity, so the gate
    // also requires the reloaded payload to enable TUN.
    if !value["profile"].is_object() {
        value["profile"] = serde_json::json!({});
    }
    value["profile"]["store-selected"] = serde_json::json!(false);
    value["profile"]["store-fake-ip"] = serde_json::json!(reload_store_fake_ip(
        previous.fake_ip_continuity,
        &value
    ));
    let payload = serde_json::to_string_pretty(&value).map_err(|e| e.to_string())?;
    // Invalidate probes that may overlap even a subsequently rolled-back reload.
    proxy_state.routing_changed(None)?;
    let applied = (|| {
        controller::reload(port, &payload)?;
        if value["tun"]["enable"] == true { crate::system::tun::verify_interface(port)?; }
        let checks = if origin == ReloadOrigin::DnsWatch {
            // A DNS-watch reload only updates the local DNS upstreams after an
            // OS network switch. Do not roll back to the previous network's
            // stale DNS servers if the remote proxy exit is transiently slow.
            Vec::new()
        } else {
            let checks = verify(listen_port)?;
            crate::egress::verify_runtime(&value, listen_port)?;
            checks
        };
        runtime.clash_api_port = port;
        runtime.listen_port = listen_port;
        synchronize_selected_node(runtime)?;
        private_write(path, payload.as_bytes())?;
        Ok::<_, String>(checks)
    })();
    let checks = match applied {
        Ok(checks) => checks,
        Err(error) => {
            // Mihomo serializes ApplyConfig. This acknowledged rollback also
            // covers a reload whose HTTP response timed out after it applied.
            if let Err(rollback) = controller::reload(port, &old_payload)
                .and_then(|_| private_write(path, old_payload.as_bytes()))
            {
                let message = format!("Reload failed: {error}; rollback failed: {rollback}");
                if origin == ReloadOrigin::DnsWatch {
                    // A DNS-watch reload must never tear the live core down: a
                    // user disconnect queued behind the reload was the source
                    // of the earlier bad-fd flood. Keep the process and
                    // snapshot intact; the watcher records the failed attempt
                    // and backs off.
                    let _ = proxy_state
                        .active_process()
                        .map(|process| process.add_log("error", &message));
                    return Err(message);
                }
                return Err(cleanup_runtime_failure_locked(
                    proxy_state,
                    previous.owned_runtime_dir.as_deref(),
                    message,
                ));
            }
            return Err(format!("Reload failed; previous routing restored: {error}"));
        }
    };
    let mut snapshot = proxy_state.runtime.lock().map_err(|e| e.to_string())?;
    snapshot.running_node_id = Some(runtime.node_id.clone());
    snapshot.running_node_name = Some(runtime.node_name.clone());
    snapshot.running_group_id = Some(runtime.group_id.clone());
    // The regenerated config re-snapshots system DNS; publish it as the new
    // baseline so the watcher treats the applied upstreams as unchanged.
    snapshot.tun_dns_upstreams = runtime.tun_dns_upstreams.clone();
    snapshot.generation = snapshot.generation.saturating_add(1);
    let generation = snapshot.generation;
    drop(snapshot);
    let stable_runtime = RuntimeLaunch {
        listen_port,
        clash_api_port: port,
        config_path: path.clone(),
        owned_runtime_dir: previous.owned_runtime_dir.clone(),
        node_id: runtime.node_id.clone(),
        node_name: runtime.node_name.clone(),
        node_address: runtime.node_address.clone(),
        node_port: runtime.node_port,
        group_id: runtime.group_id.clone(),
        group_name: runtime.group_name.clone(),
        tun_dns_upstreams: runtime.tun_dns_upstreams.clone(),
        // Same core throughout an in-place reload; carry its capability.
        fake_ip_continuity: previous.fake_ip_continuity,
    };
    if !checks.is_empty() {
        proxy_state.store_preflight_handoff(&stable_runtime, generation, checks);
    }
    crate::mihomo::rule_cache::refresh_stale(listen_port);
    Ok(())
}

#[cfg(test)]
fn schedule_drain(
    draining_cores: Arc<Mutex<Vec<Arc<DrainingCore>>>>,
    operation_lock: Arc<Mutex<()>>,
    core: Arc<DrainingCore>,
) {
    if let Ok(mut draining) = draining_cores.lock() {
        draining.push(Arc::clone(&core));
    }

    std::thread::spawn(move || {
        let started_at = Instant::now();
        while started_at.elapsed() < DRAIN_TIMEOUT {
            let should_stop = {
                let Ok(_operation) = operation_lock.lock() else {
                    return;
                };
                let registered = draining_cores
                    .lock()
                    .map(|draining| draining.iter().any(|item| Arc::ptr_eq(item, &core)))
                    .unwrap_or(false);
                if !registered {
                    return;
                }
                if !core.process.is_running() {
                    true
                } else {
                    matches!(query_active_connections(core.clash_api_port), Ok(0))
                }
            };
            if should_stop {
                break;
            }
            std::thread::sleep(DRAIN_POLL_INTERVAL);
        }
        // Serialize confirmed exit, artifact cleanup, and endpoint removal with
        // list/close/hot-swap operations. No caller can target a replaced core
        // between the managed-target snapshot and its controller request.
        let Ok(_operation) = operation_lock.lock() else {
            return;
        };
        let registered = draining_cores
            .lock()
            .map(|draining| draining.iter().any(|item| Arc::ptr_eq(item, &core)))
            .unwrap_or(false);
        if !registered {
            return;
        }
        if core.process.stop().is_ok()
            && remove_owned_runtime_dir(core.owned_runtime_dir.as_deref()).is_ok()
        {
            if let Ok(mut draining) = draining_cores.lock() {
                draining.retain(|item| !Arc::ptr_eq(item, &core));
            }
        }
    });
}

fn query_active_connections(clash_api_port: Option<u16>) -> Result<usize, String> {
    let port = clash_api_port.ok_or("Clash API is unavailable")?;
    let url = format!("http://127.0.0.1:{port}/connections");
    let response: serde_json::Value = crate::mihomo::controller::authorize(ureq::get(&url))
        .timeout(Duration::from_millis(500))
        .call()
        .map_err(|error| format!("Failed to query active connections: {error}"))?
        .into_json()
        .map_err(|error| format!("Failed to parse active connections: {error}"))?;
    match response.get("connections") {
        Some(serde_json::Value::Null) => Ok(0),
        Some(serde_json::Value::Array(rows)) => Ok(rows.len()),
        _ => Err("Active connections response is missing connections".into()),
    }
}

pub fn prepare_runtime_launch(
    app_state: &AppState,
    proxy_state: &ProxyState,
) -> Result<RuntimeLaunch, String> {
    // Clone under a short lock: config generation (file write + mihomo
    // check) must not block readers that only need the current config.
    let config = app_state
        .config
        .lock()
        .map_err(|error| error.to_string())?
        .clone();
    let generation = proxy_state.runtime_snapshot()?.generation.saturating_add(1);
    let listen_port = proxy_state.listen_port;
    let prepared = prepare_runtime_generation_with_port(&config, Some(generation), listen_port)?;
    runtime_launch_from_prepared(prepared, proxy_state)
}

fn prepare_runtime_launch_for_config(
    config: &AppConfig,
    proxy_state: &ProxyState,
    generation: u64,
) -> Result<RuntimeLaunch, String> {
    runtime_launch_from_prepared(
        prepare_runtime_generation_with_port(
            config,
            Some(generation),
            find_available_port(proxy_state.listen_port)?,
        )?,
        proxy_state,
    )
}

fn runtime_launch_from_prepared(
    prepared: PreparedRuntime,
    proxy_state: &ProxyState,
) -> Result<RuntimeLaunch, String> {
    let runtime = RuntimeLaunch {
        config_path: prepared.config_path.clone(),
        owned_runtime_dir: prepared.owned_runtime_dir.clone(),
        node_id: prepared.node.id.clone(),
        node_name: prepared.node.name.clone(),
        node_address: prepared.node.address.clone(),
        node_port: prepared.node.port,
        group_id: prepared.rule_group.id.clone(),
        group_name: prepared.rule_group.name.clone(),
        clash_api_port: prepared.clash_api_port,
        listen_port: prepared.listen_port,
        tun_dns_upstreams: prepared.tun_dns_upstreams,
        // Filled from the worker's started handshake in connect_core_stages.
        fake_ip_continuity: false,
    };
    if let Err(error) = proxy_state
        .active_process()?
        .check(runtime.config_path.to_str().ok_or("Invalid path")?)
    {
        return Err(error.finish_owned_cleanup(runtime.owned_runtime_dir.clone()));
    }
    Ok(runtime)
}

fn set_runtime_connected(
    proxy_state: &ProxyState,
    runtime: &RuntimeLaunch,
    preserve_connected_at: bool,
) -> Result<(), String> {
    let mut snapshot = proxy_state
        .runtime
        .lock()
        .map_err(|error| error.to_string())?;
    let connected_at = if preserve_connected_at {
        snapshot.connected_at.unwrap_or_else(Instant::now)
    } else {
        Instant::now()
    };
    let generation = snapshot.generation.saturating_add(1);
    *snapshot = RuntimeSnapshot {
        connected_at: Some(connected_at),
        running_node_id: Some(runtime.node_id.clone()),
        running_node_name: Some(runtime.node_name.clone()),
        running_group_id: Some(runtime.group_id.clone()),
        clash_api_port: Some(runtime.clash_api_port),
        listen_port: Some(runtime.listen_port),
        config_path: Some(runtime.config_path.clone()),
        owned_runtime_dir: runtime.owned_runtime_dir.clone(),
        controller_scope: Some(uuid::Uuid::new_v4().to_string()),
        traffic_generation: generation,
        generation,
        tun_dns_upstreams: runtime.tun_dns_upstreams.clone(),
        fake_ip_continuity: runtime.fake_ip_continuity,
    };
    drop(snapshot);
    if let Ok(mut pending) = proxy_state.pending_runtime_dir.lock() {
        *pending = None;
    }
    proxy_state
        .traffic
        .attach(generation, runtime.clash_api_port);
    Ok(())
}

fn set_runtime_disconnected(proxy_state: &ProxyState) -> Result<(), String> {
    let mut snapshot = proxy_state
        .runtime
        .lock()
        .map_err(|error| error.to_string())?;
    // The generation is intentionally preserved: it must stay monotonic
    // across reconnects so caches keyed by a previous generation can never be
    // mistaken for the new runtime's results.
    let generation = snapshot.generation;
    *snapshot = RuntimeSnapshot {
        generation,
        ..RuntimeSnapshot::default()
    };
    drop(snapshot);
    proxy_state.traffic.detach();
    if let Ok(mut routes) = proxy_state.connection_routes.lock() {
        routes.clear();
    }
    Ok(())
}

fn cleanup_runtime_failure_locked(
    proxy_state: &ProxyState,
    owned_runtime_dir: Option<&Path>,
    error: String,
) -> String {
    proxy_state.clear_preflight_handoff();
    let mut errors = vec![error];

    let stopped = match proxy_state.stop_all_processes() {
        Ok(()) => {
            if let Err(cleanup_error) = remove_owned_runtime_dir(owned_runtime_dir) {
                errors.push(cleanup_error);
            }
            true
        }
        Err(stop_error) => {
            errors.push(format!(
                "Failed to stop mihomo during cleanup: {stop_error}"
            ));
            false
        }
    };
    if let Err(proxy_error) = proxy_state.clear_owned_system_proxy() {
        errors.push(format!(
            "Failed to clear system proxy during cleanup: {proxy_error}"
        ));
    }
    if stopped {
        if let Err(state_error) = set_runtime_disconnected(proxy_state) {
            errors.push(format!(
                "Failed to clear runtime snapshot during cleanup: {state_error}"
            ));
        }
    }

    let combined_error = errors.join("; ");
    let _ = proxy_state
        .active_process()
        .map(|process| process.add_log("error", &combined_error));
    combined_error
}

fn cleanup_unstarted_runtime(runtime: &RuntimeLaunch, error: String) -> String {
    match remove_owned_runtime_dir(runtime.owned_runtime_dir.as_deref()) {
        Ok(()) => error,
        Err(cleanup_error) => format!("{error}; {cleanup_error}"),
    }
}

fn wait_for_candidate_ready(
    process: &MihomoProcess,
    listen_port: u16,
    clash_api_port: u16,
) -> Result<(), String> {
    let address = SocketAddr::from(([127, 0, 0, 1], listen_port));
    let timeout = Duration::from_secs(5);
    let poll_interval = Duration::from_millis(100);
    let started_at = Instant::now();

    loop {
        if !process.is_running() {
            return Err(
                "mihomo exited during startup, please check the generated config or logs"
                    .to_string(),
            );
        }
        match TcpStream::connect_timeout(&address, poll_interval) {
            Ok(_) => {
                if !process.is_running() {
                    return Err(
                        "mihomo exited during startup, please check the generated config or logs"
                            .to_string(),
                    );
                }
                if query_active_connections(Some(clash_api_port)).is_ok() {
                    if !process.is_running() {
                        return Err(
                            "mihomo exited during startup, please check the generated config or logs"
                                .to_string(),
                        );
                    }
                    return Ok(());
                }
            }
            Err(_) => {}
        }
        if started_at.elapsed() >= timeout {
            return Err(format!(
                "Timed out waiting for the intended mihomo runtime on 127.0.0.1:{}",
                listen_port
            ));
        }
        std::thread::sleep(poll_interval);
    }
}

#[cfg(test)]
mod tests;

/// Coherent preflight snapshot taken under the operation lock: the fields
/// together identify the exact runtime the caller is about to describe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightContext {
    pub generation: u64,
    pub listen_port: u16,
    pub node_id: String,
    pub group_id: String,
}

impl ProxyState {
    /// Snapshot the active runtime identity under the shared operation lock so
    /// a hot swap cannot land between the identity read and the network probes
    /// that are then run without holding the lock.
    pub fn preflight_context(
        &self,
        _operation: &std::sync::MutexGuard<'_, ()>,
    ) -> Option<PreflightContext> {
        if self.shutdown_intent.load(Ordering::SeqCst) {
            return None;
        }
        // A stale `connected_at` must not outlive a crashed/stopped core.
        if !self.is_running() {
            return None;
        }
        let snapshot = self.runtime_snapshot().ok()?;
        if snapshot.connected_at.is_none() {
            return None;
        }
        Some(PreflightContext {
            generation: snapshot.generation,
            listen_port: snapshot.listen_port?,
            node_id: snapshot.running_node_id?,
            group_id: snapshot.running_group_id?,
        })
    }

    /// Verify the runtime described by a preflight snapshot is still the live
    /// one. Taken again under the operation lock after probes complete, so a
    /// switched/stopped runtime can never be reported as ready.
    pub fn preflight_context_still_current(
        &self,
        _operation: &std::sync::MutexGuard<'_, ()>,
        context: &PreflightContext,
    ) -> bool {
        match self.preflight_context(_operation) {
            Some(current) => &current == context,
            None => false,
        }
    }
}

#[cfg(test)]
mod perf_stage_tests;

#[cfg(test)]
mod connect_harness_tests;
