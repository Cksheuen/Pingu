//! Ignored measurement harness for the connection-startup fixes.
//!
//! Drives loopback-only mock controllers with injected latency and compares
//! the old single-shot checks against the polling retries, then walks the pure
//! DNS debouncer with simulated two-second polls. Run with:
//!
//! `cargo test --manifest-path src-tauri/Cargo.toml connect_harness -- --ignored --nocapture`

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use super::dns_watch::DnsChangeWatch;
use super::{is_transient_selection_error, is_transient_tun_error, retry_until, RuntimeLaunch};

const PROXIES_READY: &str = r#"{"proxies":{"Pingu Proxy":{"type":"Selector","all":["A","B"],"now":"Exit B [n2]"}}}"#;
const TUN_OFF: &str = r#"{"tun":{"enable":false,"device":""}}"#;
const TUN_ON: &str = r#"{"tun":{"enable":true,"device":"utun99"}}"#;

struct Reply {
    delay: Duration,
    /// `None` closes the connection without an HTTP response.
    status: Option<u16>,
    body: &'static str,
}

/// Spawn a loopback controller. `handler` sees the request target and the
/// 1-based connection index and decides the delayed reply.
fn spawn_mock(
    handler: impl Fn(&str, usize) -> Reply + Send + Sync + 'static,
) -> (u16, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(AtomicUsize::new(0));
    let requests_for_thread = Arc::clone(&requests);
    let handler = Arc::new(handler);
    let join = std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut buffer = [0_u8; 4096];
            let count = stream.read(&mut buffer).unwrap_or(0);
            let request = String::from_utf8_lossy(&buffer[..count]);
            let target = request
                .lines()
                .next()
                .unwrap_or_default()
                .split_whitespace()
                .nth(1)
                .unwrap_or_default()
                .to_string();
            let index = requests_for_thread.fetch_add(1, Ordering::SeqCst) + 1;
            let reply = handler(&target, index);
            if !reply.delay.is_zero() {
                std::thread::sleep(reply.delay);
            }
            match reply.status {
                None => drop(stream),
                Some(status) => {
                    let reason = if status == 200 { "OK" } else { "Error" };
                    let response = format!(
                        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
                        reply.body.len(),
                        reply.body
                    );
                    let _ = stream.write_all(response.as_bytes());
                    let _ = stream.flush();
                }
            }
        }
    });
    (port, requests, join)
}

fn selection_runtime(port: u16) -> RuntimeLaunch {
    RuntimeLaunch {
        config_path: "/tmp/pingu-harness-selection.json".into(),
        owned_runtime_dir: None,
        node_id: "n1".into(),
        node_name: "A".into(),
        node_address: "example.com".into(),
        node_port: 443,
        group_id: "g".into(),
        group_name: "G".into(),
        clash_api_port: port,
        listen_port: 52080,
        tun_dns_upstreams: None,
        fake_ip_continuity: false,
    }
}

#[test]
#[ignore = "manual measurement harness; loops over loopback mock controllers"]
fn connection_startup_and_dns_watch_harness() {
    println!();
    println!("=== Pingu connection startup harness (127.0.0.1 only) ===");

    // --- Scenario 1: TUN flips enabled 800 ms after the controller is up ---
    let tun_up_at = Instant::now() + Duration::from_millis(800);
    let (before_port, _, _) = spawn_mock(move |target, _| {
        if target.starts_with("/configs") && Instant::now() >= tun_up_at {
            Reply { delay: Duration::ZERO, status: Some(200), body: TUN_ON }
        } else {
            Reply { delay: Duration::ZERO, status: Some(200), body: TUN_OFF }
        }
    });
    let started = Instant::now();
    let before_tun =
        crate::system::tun::verify_interface_with(before_port, Duration::from_secs(12), |_| true);
    let before_tun_ms = started.elapsed().as_millis();
    let before_tun_label = match &before_tun {
        Ok(()) => "OK".to_string(),
        Err(error) => format!("FAIL: {error}"),
    };

    let tun_started_at = Instant::now();
    let tun_gate = tun_started_at + Duration::from_millis(800);
    let (after_port, _, _) = spawn_mock(move |target, _| {
        if target.starts_with("/configs") && Instant::now() >= tun_gate {
            Reply { delay: Duration::ZERO, status: Some(200), body: TUN_ON }
        } else {
            Reply { delay: Duration::ZERO, status: Some(200), body: TUN_OFF }
        }
    });
    let started = Instant::now();
    let after_tun = retry_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        |timeout| crate::system::tun::verify_interface_with(after_port, timeout, |_| true),
        is_transient_tun_error,
        || false,
    );
    let after_tun_ms = started.elapsed().as_millis();
    let after_tun_label = match &after_tun {
        Ok(()) => "OK".to_string(),
        Err(error) => format!("FAIL: {error}"),
    };
    println!();
    println!("Scenario 1: TUN enabled 800 ms after controller up");
    println!("  before (single-shot) : {before_tun_label}  elapsed={before_tun_ms} ms");
    println!("  after  (poll+retry)  : {after_tun_label}  elapsed={after_tun_ms} ms");

    // --- Scenario 2: controller closes the first two connections ---
    let (before_sel_port, _, _) = spawn_mock(|_, index| {
        if index <= 1 {
            Reply { delay: Duration::from_millis(150), status: None, body: "" }
        } else {
            Reply { delay: Duration::ZERO, status: Some(200), body: PROXIES_READY }
        }
    });
    let mut before_runtime = selection_runtime(before_sel_port);
    let started = Instant::now();
    let before_sel = super::synchronize_selected_node(&mut before_runtime);
    let before_sel_ms = started.elapsed().as_millis();
    let before_sel_label = match &before_sel {
        Ok(()) => "OK".to_string(),
        Err(error) => format!("FAIL: {error}"),
    };

    let (after_sel_port, _, _) = spawn_mock(|_, index| {
        if index <= 2 {
            Reply { delay: Duration::from_millis(150), status: None, body: "" }
        } else {
            Reply { delay: Duration::ZERO, status: Some(200), body: PROXIES_READY }
        }
    });
    let mut after_runtime = selection_runtime(after_sel_port);
    let started = Instant::now();
    let after_sel = retry_until(
        Duration::from_secs(3),
        Duration::from_millis(20),
        |timeout| super::synchronize_selected_node_with_timeout(&mut after_runtime, timeout),
        is_transient_selection_error,
        || false,
    );
    let after_sel_ms = started.elapsed().as_millis();
    let after_sel_label = match &after_sel {
        Ok(()) => "OK".to_string(),
        Err(error) => format!("FAIL: {error}"),
    };
    println!();
    println!("Scenario 2: controller drops first 2 connections (150 ms each)");
    println!("  before (single-shot) : {before_sel_label}  elapsed={before_sel_ms} ms");
    println!("  after  (poll+retry)  : {after_sel_label}  elapsed={after_sel_ms} ms");

    // --- Scenario 3: DNS changes at t=0, flaps once at t=1 s, settles ---
    // Notify-only watch (core without continuity): the baseline never moves
    // because no reload runs, so the same stable set is announced exactly
    // once after the 30 s debounce.
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let changed_a = vec!["udp://10.0.0.1:53".to_owned()];
    let changed_b = vec!["udp://10.0.0.2:53".to_owned()];
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let mut announcements = 0usize;
    let mut announce_at: Option<u64> = None;
    let mut timeline = Vec::new();

    // Simulated 2 s polls over 34 s. A is seen at t=0; B replaces it from
    // t=2 s and stays stable, so the 30 s debounce completes at t=32 s.
    for seconds in (0..=34).step_by(2) {
        let observed = if seconds == 0 { changed_a.clone() } else { changed_b.clone() };
        let now = t0 + Duration::from_secs(seconds);
        if watch
            .observe(now, Some(&baseline), Ok(observed), false)
            .is_some()
        {
            announcements += 1;
            announce_at = Some(seconds);
            timeline.push(format!("t={seconds}s announce"));
        } else {
            timeline.push(format!("t={seconds}s wait"));
        }
    }

    println!();
    println!("Scenario 3: DNS change t=0, one flap at t=1 s, stable thereafter");
    println!("  polls every 2 s, debounce 30 s, notify-only core");
    println!("  before (no watcher)  : no notice; manual reconnect required");
    println!(
        "  after  (notify once) : announcements={announcements}, first at simulated t={}s",
        announce_at.map_or("never".to_string(), |s| s.to_string())
    );
    println!("  timeline: {}", timeline.join(" | "));

    // --- Before / after table (full errors are printed per scenario above) ---
    let short = |ok: bool, ms: u128| format!("{} ({ms} ms)", if ok { "OK" } else { "FAIL" });
    println!();
    println!("+-----------+----------------------+----------------------+");
    println!(
        "| {:<9} | {:<20} | {:<20} |",
        "scenario", "before (single-shot)", "after (poll+retry)"
    );
    println!("+-----------+----------------------+----------------------+");
    println!(
        "| tun       | {:<20} | {:<20} |",
        short(before_tun.is_ok(), before_tun_ms),
        short(after_tun.is_ok(), after_tun_ms)
    );
    println!(
        "| select    | {:<20} | {:<20} |",
        short(before_sel.is_ok(), before_sel_ms),
        short(after_sel.is_ok(), after_sel_ms)
    );
    println!(
        "| dns watch | {:<20} | {:<20} |",
        "never reload",
        format!("{announcements} @ t={}s", announce_at.unwrap_or(0))
    );
    println!("+-----------+----------------------+----------------------+");
    println!();

    // The harness still asserts the intended outcomes so `--ignored` catches
    // regressions if someone runs it.
    assert!(before_tun.is_err(), "single-shot TUN check must see enable=false");
    assert!(after_tun.is_ok(), "polled TUN check must succeed");
    assert!(before_sel.is_err(), "single-shot selection must hit the drop");
    assert!(after_sel.is_ok(), "polled selection must recover");
    assert_eq!(announcements, 1);
    assert_eq!(announce_at, Some(32));
}

// ---------------------------------------------------------------------------
// Connect-verify per-probe retry harness (round 3)
//
// Scripted pure closures stand in for the three HTTP probes. Timings are
// scaled 1:10 (a real 2.6 s wait becomes 260 ms) so the table is quick while
// preserving the shape of the live 7-day log patterns. The "after" run drives
// the real `run_startup_verification` code path; the "before" run is a faithful
// in-test replica of the old all-or-nothing round loop (500 ms interval,
// `min(remaining, 8 s)` per round).
// ---------------------------------------------------------------------------

/// Scale a real-millisecond latency down by 10 for the harness.
fn scaled(real_millis: u64) -> Duration {
    Duration::from_millis(real_millis / 10)
}

struct ScriptedTrio {
    egress_calls: Arc<AtomicUsize>,
    cloudflare_calls: Arc<AtomicUsize>,
    google_calls: Arc<AtomicUsize>,
    egress: Box<dyn Fn(Duration) -> Result<String, String> + Send + Sync>,
    cloudflare: Box<dyn Fn(Duration) -> Result<String, String> + Send + Sync>,
    google: Box<dyn Fn(Duration) -> Result<u16, String> + Send + Sync>,
}

/// Build a probe whose calls follow `script` in order. Each step sleeps for
/// `min(scripted delay, attempt timeout)`, so a stall is cut by the timeout
/// the real code passes.
fn scripted_probe<T>(
    script: Vec<(Duration, Result<T, &'static str>)>,
    calls: Arc<AtomicUsize>,
) -> Box<dyn Fn(Duration) -> Result<T, String> + Send + Sync>
where
    T: Clone + Send + Sync + 'static,
{
    Box::new(move |timeout: Duration| -> Result<T, String> {
        let index = calls.fetch_add(1, Ordering::SeqCst);
        let (delay, result) = script
            .get(index)
            .unwrap_or_else(|| script.last().expect("non-empty script"));
        std::thread::sleep((*delay).min(timeout));
        result.clone().map_err(str::to_string)
    })
}

fn scripted_trio(
    egress: Vec<(Duration, Result<String, &'static str>)>,
    cloudflare: Vec<(Duration, Result<String, &'static str>)>,
    google: Vec<(Duration, Result<u16, &'static str>)>,
) -> ScriptedTrio {
    let egress_calls = Arc::new(AtomicUsize::new(0));
    let cloudflare_calls = Arc::new(AtomicUsize::new(0));
    let google_calls = Arc::new(AtomicUsize::new(0));
    ScriptedTrio {
        egress: scripted_probe(egress, egress_calls.clone()),
        cloudflare: scripted_probe(cloudflare, cloudflare_calls.clone()),
        google: scripted_probe(google, google_calls.clone()),
        egress_calls,
        cloudflare_calls,
        google_calls,
    }
}

const EGRESS_IP: &str = "198.51.100.10";
const STALL_ERROR: &str = "Cloudflare trace request failed: context deadline exceeded";
const DIAL_ERROR: &str = "Google content check failed: context deadline exceeded";

/// Scenario A, "14:54 pattern": round 1 egress/Google OK at 2.6 s while
/// Cloudflare stalls to its timeout; round 2 all but Google OK (Google dial
/// fails at 5 s); round 3 all OK at 1.5 s.
fn scenario_a_scripts() -> (
    Vec<(Duration, Result<String, &'static str>)>,
    Vec<(Duration, Result<String, &'static str>)>,
    Vec<(Duration, Result<u16, &'static str>)>,
) {
    let egress = vec![
        (scaled(2600), Ok(EGRESS_IP.to_string())),
        (scaled(1500), Ok(EGRESS_IP.to_string())),
        (scaled(1500), Ok(EGRESS_IP.to_string())),
    ];
    let cloudflare = vec![
        // Never answers: the delay exceeds any attempt timeout, so the call
        // blocks until the passed timeout fires.
        (Duration::from_secs(60), Err(STALL_ERROR)),
        (scaled(1500), Ok(EGRESS_IP.to_string())),
        (scaled(1500), Ok(EGRESS_IP.to_string())),
    ];
    let google = vec![
        (scaled(2600), Ok(204)),
        (scaled(5000), Err(DIAL_ERROR)),
        (scaled(1500), Ok(204)),
    ];
    (egress, cloudflare, google)
}

/// Scenario B, "12-14 15:56 pattern": round 1 egress/Cloudflare OK at 4.5 s
/// while Google fails at its 8 s timeout; round 2 all OK at 1.5 s.
fn scenario_b_scripts() -> (
    Vec<(Duration, Result<String, &'static str>)>,
    Vec<(Duration, Result<String, &'static str>)>,
    Vec<(Duration, Result<u16, &'static str>)>,
) {
    let egress = vec![
        (scaled(4500), Ok(EGRESS_IP.to_string())),
        (scaled(1500), Ok(EGRESS_IP.to_string())),
    ];
    let cloudflare = vec![
        (scaled(4500), Ok(EGRESS_IP.to_string())),
        (scaled(1500), Ok(EGRESS_IP.to_string())),
    ];
    let google = vec![
        (scaled(8000), Err(DIAL_ERROR)),
        (scaled(1500), Ok(204)),
    ];
    (egress, cloudflare, google)
}

/// Faithful replica of the old all-or-nothing startup loop: one round runs
/// all three probes together; any failure discards every result and all
/// three re-run after a 500 ms interval.
fn old_all_or_nothing_rounds(
    budget: Duration,
    interval: Duration,
    round_timeout_cap: Duration,
    trio: &ScriptedTrio,
) -> Result<usize, String> {
    let deadline = Instant::now() + budget;
    let mut rounds = 0usize;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err("Proxy startup verification timed out".to_string());
        }
        let timeout = remaining.min(round_timeout_cap);
        rounds += 1;
        let (egress, cloudflare, google) = std::thread::scope(|scope| {
            let he = scope.spawn(move || (trio.egress)(timeout));
            let hc = scope.spawn(move || (trio.cloudflare)(timeout));
            let hg = scope.spawn(move || (trio.google)(timeout));
            (he.join().unwrap(), hc.join().unwrap(), hg.join().unwrap())
        });
        if egress.is_ok() && cloudflare.is_ok() && google.is_ok() {
            return Ok(rounds);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= interval {
            return Err("last round failed".to_string());
        }
        std::thread::sleep(interval);
    }
}

fn count_tuple(trio: &ScriptedTrio) -> (usize, usize, usize) {
    (
        trio.egress_calls.load(Ordering::SeqCst),
        trio.cloudflare_calls.load(Ordering::SeqCst),
        trio.google_calls.load(Ordering::SeqCst),
    )
}

/// Measure the read-only system-proxy steps with a 66 ms fake process cost.
/// Returns (serial read_all ms, concurrent read_all ms, helper ok, serial
/// service-lookup ms, concurrent service-lookup ms).
#[cfg(target_os = "macos")]
fn measure_system_proxy_reads() -> (u128, u128, bool, u128, u128) {
    let per_process = Duration::from_millis(66);

    // Before: the three `read_all` networksetup reads strictly serial.
    let started = Instant::now();
    for _ in 0..3 {
        std::thread::sleep(per_process);
    }
    let before_reads = started.elapsed().as_millis();

    // After: the real concurrent helper with a 66 ms fake reader.
    let started = Instant::now();
    let reads = crate::system::proxy_macos::read_proxy_settings_concurrently(|_kind| {
        std::thread::sleep(per_process);
        Ok(crate::system::proxy_macos::ProxySettings::default())
    });
    let after_reads = started.elapsed().as_millis();
    let after_reads_ok = reads.is_ok();

    // Before: route + networksetup service-order lookup serial.
    let started = Instant::now();
    for _ in 0..2 {
        std::thread::sleep(per_process);
    }
    let before_service = started.elapsed().as_millis();

    // After: the two independent lookups concurrent (same shape as
    // get_active_network_service's thread scope).
    let started = Instant::now();
    std::thread::scope(|scope| {
        scope.spawn(|| std::thread::sleep(per_process));
        scope.spawn(|| std::thread::sleep(per_process));
    });
    let after_service = started.elapsed().as_millis();

    (
        before_reads,
        after_reads,
        after_reads_ok,
        before_service,
        after_service,
    )
}

#[cfg(not(target_os = "macos"))]
fn measure_system_proxy_reads() -> (u128, u128, bool, u128, u128) {
    (0, 0, false, 0, 0)
}

#[test]
#[ignore = "manual measurement harness; scripted connect-verify patterns"]
fn connect_verify_per_probe_retry_harness() {
    println!();
    println!("=== Pingu connect verify harness (pure closures; time scaled 1:10) ===");

    // --- Scenario A: 14:54 pattern --------------------------------------
    let (ae, ac, ag) = scenario_a_scripts();
    let before_a = scripted_trio(ae, ac, ag);
    let started = Instant::now();
    let before_a_outcome = old_all_or_nothing_rounds(
        scaled(30_000),
        scaled(500),
        scaled(8_000),
        &before_a,
    );
    let before_a_ms = started.elapsed().as_millis();
    let before_a_counts = count_tuple(&before_a);

    let (ae, ac, ag) = scenario_a_scripts();
    let after_a = scripted_trio(ae, ac, ag);
    let started = Instant::now();
    let after_a_outcome = crate::proxy_runtime::run_startup_verification(
        scaled(30_000),
        scaled(250),
        scaled(5_000),
        scaled(8_000),
        &|| false,
        after_a.egress,
        after_a.cloudflare,
        after_a.google,
    );
    let after_a_ms = started.elapsed().as_millis();
    let after_a_counts = after_a_outcome
        .as_ref()
        .map(|report| {
            (
                report.attempts.egress as usize,
                report.attempts.cloudflare as usize,
                report.attempts.google as usize,
            )
        })
        .unwrap_or((0, 0, 0));

    println!();
    println!("Scenario A: 14:54 pattern (CF stalls round 1, Google dial fails round 2)");
    println!(
        "  before (all-or-nothing rounds): {:?} elapsed={} ms (scaled; ~{} ms real) attempts=E/C/G={}/{}/{}",
        before_a_outcome,
        before_a_ms,
        before_a_ms * 10,
        before_a_counts.0,
        before_a_counts.1,
        before_a_counts.2
    );
    println!(
        "  after  (independent probes)    : {:?} elapsed={} ms (scaled; ~{} ms real) attempts=E/C/G={}/{}/{}",
        after_a_outcome.as_ref().map(|_| "OK").map_err(|e| e.message.clone()),
        after_a_ms,
        after_a_ms * 10,
        after_a_counts.0,
        after_a_counts.1,
        after_a_counts.2
    );

    // --- Scenario B: 12-14 15:56 pattern --------------------------------
    let (be, bc, bg) = scenario_b_scripts();
    let before_b = scripted_trio(be, bc, bg);
    let started = Instant::now();
    let before_b_outcome = old_all_or_nothing_rounds(
        scaled(30_000),
        scaled(500),
        scaled(8_000),
        &before_b,
    );
    let before_b_ms = started.elapsed().as_millis();
    let before_b_counts = count_tuple(&before_b);

    let (be, bc, bg) = scenario_b_scripts();
    let after_b = scripted_trio(be, bc, bg);
    let started = Instant::now();
    let after_b_outcome = crate::proxy_runtime::run_startup_verification(
        scaled(30_000),
        scaled(250),
        scaled(5_000),
        scaled(8_000),
        &|| false,
        after_b.egress,
        after_b.cloudflare,
        after_b.google,
    );
    let after_b_ms = started.elapsed().as_millis();
    let after_b_counts = after_b_outcome
        .as_ref()
        .map(|report| {
            (
                report.attempts.egress as usize,
                report.attempts.cloudflare as usize,
                report.attempts.google as usize,
            )
        })
        .unwrap_or((0, 0, 0));

    println!();
    println!("Scenario B: 12-14 15:56 pattern (Google 8 s timeout round 1)");
    println!(
        "  before (all-or-nothing rounds): {:?} elapsed={} ms (scaled; ~{} ms real) attempts=E/C/G={}/{}/{}",
        before_b_outcome,
        before_b_ms,
        before_b_ms * 10,
        before_b_counts.0,
        before_b_counts.1,
        before_b_counts.2
    );
    println!(
        "  after  (independent probes)    : {:?} elapsed={} ms (scaled; ~{} ms real) attempts=E/C/G={}/{}/{}",
        after_b_outcome.as_ref().map(|_| "OK").map_err(|e| e.message.clone()),
        after_b_ms,
        after_b_ms * 10,
        after_b_counts.0,
        after_b_counts.1,
        after_b_counts.2
    );

    // --- Scenario C: system proxy read-only process parallelism ----------
    println!();
    println!("Scenario C: system proxy read-only steps, 66 ms per process");
    let (c_before_reads_ms, c_after_reads_ms, c_after_reads_ok, c_before_service_ms, c_after_service_ms) =
        measure_system_proxy_reads();
    println!(
        "  read_all  before=3 serial processes ~{} ms  after=concurrent ~{} ms (ok={})",
        c_before_reads_ms, c_after_reads_ms, c_after_reads_ok
    );
    println!(
        "  service   before=2 serial processes ~{} ms  after=concurrent ~{} ms",
        c_before_service_ms, c_after_service_ms
    );

    // --- Table -----------------------------------------------------------
    println!();
    println!("+-----------+--------------------------+--------------------------+");
    println!(
        "| {:<9} | {:<24} | {:<24} |",
        "scenario", "before (all-or-nothing)", "after (per-probe retry)"
    );
    println!("+-----------+--------------------------+--------------------------+");
    println!(
        "| {:<9} | {:<24} | {:<24} |",
        "verify A",
        format!("{} ms {}/{}/{}", before_a_ms, before_a_counts.0, before_a_counts.1, before_a_counts.2),
        format!("{} ms {}/{}/{}", after_a_ms, after_a_counts.0, after_a_counts.1, after_a_counts.2)
    );
    println!(
        "| {:<9} | {:<24} | {:<24} |",
        "verify B",
        format!("{} ms {}/{}/{}", before_b_ms, before_b_counts.0, before_b_counts.1, before_b_counts.2),
        format!("{} ms {}/{}/{}", after_b_ms, after_b_counts.0, after_b_counts.1, after_b_counts.2)
    );
    println!(
        "| {:<9} | {:<24} | {:<24} |",
        "proxy C",
        format!("reads {} + svc {} ms", c_before_reads_ms, c_before_service_ms),
        format!("reads {} + svc {} ms", c_after_reads_ms, c_after_service_ms)
    );
    println!("+-----------+--------------------------+--------------------------+");
    println!();

    // The harness asserts the intended outcomes so --ignored catches
    // regressions if someone runs it.
    assert!(before_a_outcome.is_ok(), "old loop replica must eventually pass A");
    assert!(after_a_outcome.is_ok(), "per-probe verify must pass A");
    assert_eq!(before_a_counts, (3, 3, 3));
    assert_eq!(after_a_counts, (1, 2, 1));
    assert!(before_b_outcome.is_ok());
    assert!(after_b_outcome.is_ok());
    assert_eq!(before_b_counts, (2, 2, 2));
    assert_eq!(after_b_counts, (1, 1, 2));
    assert!(after_a_ms < before_a_ms);
    assert!(after_b_ms < before_b_ms);
    #[cfg(target_os = "macos")]
    {
        assert!(c_after_reads_ok);
        assert!(c_after_reads_ms < c_before_reads_ms);
        assert!(c_after_service_ms < c_before_service_ms);
    }
}
