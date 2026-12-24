use super::*;
use crate::proxy_runtime::VerifyAttemptCounts;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{BufRead, Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering as AtomicOrdering};
use std::thread::JoinHandle;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "pingu-lifecycle-ownership-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fake_core_script(dir: &Path) -> PathBuf {
    let path = dir.join("fake-core.sh");
    std::fs::write(
        &path,
        b"#!/bin/sh\ntrap 'exit 0' TERM INT\nwhile :; do sleep 1; done\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    path
}

fn start_fake_core(script: &Path, runtime_dir: &Path) -> Arc<MihomoProcess> {
    std::fs::create_dir_all(runtime_dir).unwrap();
    let config = runtime_dir.join("config.json");
    std::fs::write(&config, b"{}").unwrap();
    let process = Arc::new(MihomoProcess::with_binary_for_test(
        script.to_string_lossy().into_owned(),
    ));
    process.start(config.to_str().unwrap()).unwrap();
    process
}

struct ControllerFixture {
    port: u16,
    requests: Arc<Mutex<Vec<String>>>,
    accepted: Arc<AtomicUsize>,
    join: Option<std::thread::JoinHandle<()>>,
}

impl ControllerFixture {
    fn join(mut self) -> Vec<String> {
        if let Some(join) = self.join.take() {
            join.join().unwrap();
        }
        self.requests.lock().unwrap().clone()
    }
}

fn controller_fixture(
    get_bodies: Vec<String>,
    expected_requests: usize,
    fail: bool,
) -> ControllerFixture {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let accepted = Arc::new(AtomicUsize::new(0));
    let requests_for_thread = Arc::clone(&requests);
    let accepted_for_thread = Arc::clone(&accepted);
    let join = std::thread::spawn(move || {
        let mut bodies = VecDeque::from(get_bodies);
        let deadline = Instant::now() + Duration::from_secs(10);
        while accepted_for_thread.load(AtomicOrdering::SeqCst) < expected_requests
            && Instant::now() < deadline
        {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
            let mut bytes = [0_u8; 4096];
            let count = stream.read(&mut bytes).unwrap_or(0);
            let request = String::from_utf8_lossy(&bytes[..count]);
            let first_line = request.lines().next().unwrap_or_default().to_string();
            requests_for_thread.lock().unwrap().push(first_line.clone());
            accepted_for_thread.fetch_add(1, AtomicOrdering::SeqCst);
            if fail {
                let _ = stream.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else if first_line.starts_with("GET ") {
                let body = bodies.pop_front().unwrap_or_else(|| {
                    r#"{"uploadTotal":0,"downloadTotal":0,"connections":[]}"#.into()
                });
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(), body
                );
                let _ = stream.write_all(response.as_bytes());
            } else {
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            }
        }
    });
    ControllerFixture {
        port,
        requests,
        accepted,
        join: Some(join),
    }
}

fn connection_body(id: &str, host: &str, upload: u64, download: u64) -> String {
    format!(
        r#"{{"uploadTotal":{upload},"downloadTotal":{download},"connections":[{{"id":"{id}","metadata":{{"host":"{host}","destinationIP":"127.0.0.1","destinationPort":"443","sourceIP":"127.0.0.1","network":"tcp","type":"HTTP","process":"fixture"}},"chains":["proxy"],"rule":"Match","rulePayload":"","upload":{upload},"download":{download},"start":"now"}}]}}"#
    )
}

fn state_with_managed_cores(
    root: &Path,
    current_port: u16,
    draining_port: u16,
) -> (ProxyState, PathBuf, PathBuf) {
    let script = fake_core_script(root);
    let current_dir = root.join("runtime-current");
    let draining_dir = root.join("runtime-draining");
    let current = start_fake_core(&script, &current_dir);
    let draining = start_fake_core(&script, &draining_dir);
    let state = ProxyState::new(
        Arc::try_unwrap(current).ok().unwrap(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    *state.runtime.lock().unwrap() = RuntimeSnapshot {
        connected_at: Some(Instant::now()),
        clash_api_port: Some(current_port),
        config_path: Some(current_dir.join("config.json")),
        owned_runtime_dir: Some(current_dir.clone()),
        controller_scope: Some(uuid::Uuid::new_v4().to_string()),
        generation: 2,
        ..RuntimeSnapshot::default()
    };
    state
        .draining_cores
        .lock()
        .unwrap()
        .push(Arc::new(DrainingCore {
            process: draining,
            clash_api_port: Some(draining_port),
            controller_scope: Some(uuid::Uuid::new_v4().to_string()),
            owned_runtime_dir: Some(draining_dir.clone()),
        }));
    (state, current_dir, draining_dir)
}

#[derive(Default)]
struct RecordingSystemProxy {
    events: Mutex<Vec<String>>,
}

impl SystemProxyControl for RecordingSystemProxy {
    fn set(&self, port: u16) -> Result<(), String> {
        self.events.lock().unwrap().push(format!("set:{port}"));
        Ok(())
    }

    fn clear(&self) -> Result<(), String> {
        self.events.lock().unwrap().push("clear".to_string());
        Ok(())
    }
}

#[test]
fn runtime_snapshot_updates_atomically_and_preserves_start_on_reload() {
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    let first = RuntimeLaunch {
        config_path: "/tmp/a.json".into(),
        owned_runtime_dir: None,
        node_id: "node-a".into(),
        node_name: "A".into(),
        node_address: "example.com".into(),
        node_port: 443,
        group_id: "group-a".into(),
        group_name: "A".into(),
        clash_api_port: 9090,
        listen_port: 2080,
        tun_dns_upstreams: None,
        fake_ip_continuity: false,
    };
    set_runtime_connected(&state, &first, false).unwrap();
    let initial = state.runtime_snapshot().unwrap();

    let second = RuntimeLaunch {
        config_path: "/tmp/b.json".into(),
        node_id: "node-b".into(),
        group_id: "group-b".into(),
        clash_api_port: 9091,
        listen_port: 2081,
        ..first
    };
    set_runtime_connected(&state, &second, true).unwrap();
    let reloaded = state.runtime_snapshot().unwrap();

    assert_eq!(initial.connected_at, reloaded.connected_at);
    assert_eq!(reloaded.running_node_id.as_deref(), Some("node-b"));
    assert_eq!(reloaded.running_group_id.as_deref(), Some("group-b"));
    assert_eq!(reloaded.clash_api_port, Some(9091));
    assert_eq!(reloaded.listen_port, Some(2081));
    assert_eq!(state.active_listen_port(), 2081);
    assert_eq!(reloaded.generation, 2);
}

#[test]
fn idle_shutdown_does_not_clear_an_unowned_system_proxy() {
    let system = Arc::new(RecordingSystemProxy::default());
    let state = ProxyState::new(MihomoProcess::new(), system.clone(), 2080);
    shutdown_core(&state).unwrap();
    assert!(system.events.lock().unwrap().is_empty());
}
#[test]
fn shutdown_clears_only_a_proxy_claimed_by_this_runtime() {
    let system = Arc::new(RecordingSystemProxy::default());
    let state = ProxyState::new(MihomoProcess::new(), system.clone(), 2080);
    state.owns_system_proxy.store(true, Ordering::SeqCst);
    shutdown_core(&state).unwrap();
    assert_eq!(*system.events.lock().unwrap(), vec!["clear"]);
    shutdown_core(&state).unwrap();
    assert_eq!(system.events.lock().unwrap().len(), 1);
}

#[test]
fn validation_failure_removes_only_the_prestart_owned_directory() {
    let root = TestDir::new();
    let runtime_dir = root.path().join("runtime-candidate");
    let preview_dir = root.path().join("preview");
    let persisted = root.path().join("settings.json");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    std::fs::create_dir_all(&preview_dir).unwrap();
    std::fs::write(runtime_dir.join("config.json"), b"{}").unwrap();
    std::fs::write(preview_dir.join("keep"), b"preview").unwrap();
    std::fs::write(&persisted, b"persisted").unwrap();

    let state = ProxyState::new(
        MihomoProcess::with_binary_for_test("/usr/bin/false"),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    let prepared = PreparedRuntime {
        config_dir: runtime_dir.clone(),
        owned_runtime_dir: Some(runtime_dir.clone()),
        config_path: runtime_dir.join("config.json"),
        cache_path: runtime_dir.join("cache.db"),
        node: crate::mihomo::uri_parser::Node::default(),
        rule_group: crate::mihomo::config_gen::RuleGroup {
            id: "group".into(),
            name: "Group".into(),
            rules: vec![],
            default_strategy: "direct".into(),
            fake_ip_filter: vec![],
            nameserver_policy: vec![],
        },
        clash_api_port: 59091,
        listen_port: 52081,
        tun_dns_upstreams: None,
    };

    let error = match runtime_launch_from_prepared(prepared, &state) {
        Err(error) => error,
        Ok(_) => panic!("validation must reject the candidate"),
    };
    assert!(error.contains("rejected"), "got: {error}");
    assert!(!runtime_dir.exists());
    assert_eq!(std::fs::read(preview_dir.join("keep")).unwrap(), b"preview");
    assert_eq!(std::fs::read(persisted).unwrap(), b"persisted");
}

#[test]
fn reconnect_cleans_a_confirmed_dead_runtime_before_replacing_ownership() {
    let root = TestDir::new();
    let old_dir = root.path().join("runtime-old");
    let preview_dir = root.path().join("preview");
    std::fs::create_dir_all(&old_dir).unwrap();
    std::fs::create_dir_all(&preview_dir).unwrap();
    std::fs::write(old_dir.join("config.json"), b"{}").unwrap();
    std::fs::write(preview_dir.join("keep"), b"preview").unwrap();
    let process = MihomoProcess::with_binary_for_test("/usr/bin/false");
    process
        .start(old_dir.join("config.json").to_str().unwrap())
        .unwrap();
    let exit_deadline = Instant::now() + Duration::from_secs(2);
    while process.is_running() {
        assert!(Instant::now() < exit_deadline, "fixture child did not exit");
        std::thread::sleep(Duration::from_millis(5));
    }
    let state = ProxyState::new(process, Arc::new(RecordingSystemProxy::default()), 2080);
    *state.runtime.lock().unwrap() = RuntimeSnapshot {
        connected_at: Some(Instant::now()),
        config_path: Some(old_dir.join("config.json")),
        owned_runtime_dir: Some(old_dir.clone()),
        controller_scope: Some(uuid::Uuid::new_v4().to_string()),
        generation: 8,
        ..RuntimeSnapshot::default()
    };

    cleanup_confirmed_dead_active_runtime(&state).unwrap();

    assert!(!old_dir.exists());
    assert!(preview_dir.join("keep").exists());
    let snapshot = state.runtime_snapshot().unwrap();
    assert!(snapshot.connected_at.is_none());
    assert!(snapshot.owned_runtime_dir.is_none());
    assert_eq!(snapshot.generation, 8);
}

#[test]
fn draining_runtime_directory_survives_until_exit_and_active_directory_remains() {
    let root = TestDir::new();
    let script = fake_core_script(root.path());
    let old_dir = root.path().join("runtime-old");
    let active_dir = root.path().join("runtime-active");
    let old_process = start_fake_core(&script, &old_dir);
    std::fs::create_dir_all(&active_dir).unwrap();
    std::fs::write(active_dir.join("config.json"), b"{}").unwrap();
    let active = connection_body("still-open", "old.example", 1, 2);
    let empty = r#"{"uploadTotal":1,"downloadTotal":2,"connections":[]}"#.to_string();
    let fixture = controller_fixture(vec![active, empty], 2, false);
    let draining = Arc::new(Mutex::new(Vec::new()));
    let core = Arc::new(DrainingCore {
        process: old_process,
        clash_api_port: Some(fixture.port),
        controller_scope: Some(uuid::Uuid::new_v4().to_string()),
        owned_runtime_dir: Some(old_dir.clone()),
    });
    schedule_drain(Arc::clone(&draining), Arc::new(Mutex::new(())), core);

    let first_poll_deadline = Instant::now() + Duration::from_secs(2);
    while fixture.accepted.load(AtomicOrdering::SeqCst) < 1 {
        assert!(Instant::now() < first_poll_deadline, "drain never polled");
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(old_dir.exists(), "draining owner must retain its directory");
    assert!(active_dir.exists(), "active generation must not be deleted");

    let cleanup_deadline = Instant::now() + Duration::from_secs(3);
    while old_dir.exists() {
        assert!(
            Instant::now() < cleanup_deadline,
            "old runtime was not removed after confirmed exit"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(active_dir.exists());
    assert!(draining.lock().unwrap().is_empty());
    let requests = fixture.join();
    assert_eq!(requests.len(), 2);
}

#[test]
fn occupied_old_listener_and_dead_candidate_cannot_satisfy_readiness() {
    let root = TestDir::new();
    let occupied_old_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let old_port = occupied_old_listener.local_addr().unwrap().port();
    let selected = find_available_port(old_port).unwrap();
    assert_ne!(selected, old_port, "an occupied default must be skipped");

    let runtime_dir = root.path().join("runtime-dead-candidate");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let config_path = runtime_dir.join("config.json");
    std::fs::write(&config_path, b"{}").unwrap();
    let process = MihomoProcess::with_binary_for_test("/usr/bin/false");
    process.start(config_path.to_str().unwrap()).unwrap();
    let unused_api = TcpListener::bind("127.0.0.1:0").unwrap();
    let unused_api_port = unused_api.local_addr().unwrap().port();
    drop(unused_api);

    let error = wait_for_candidate_ready(&process, old_port, unused_api_port)
        .expect_err("another process's listener must not make a dead candidate ready");
    assert!(error.contains("exited during startup"), "got: {error}");
}

#[test]
fn drain_polling_stops_before_contacting_an_unregistered_reused_endpoint() {
    let root = TestDir::new();
    let script = fake_core_script(root.path());
    let old_dir = root.path().join("runtime-unregistered");
    let old_process = start_fake_core(&script, &old_dir);
    let active = connection_body("still-open", "old.example", 1, 2);
    let fixture = controller_fixture(vec![active], 1, false);
    let draining = Arc::new(Mutex::new(Vec::new()));
    let operation_lock = Arc::new(Mutex::new(()));
    let core = Arc::new(DrainingCore {
        process: Arc::clone(&old_process),
        clash_api_port: Some(fixture.port),
        controller_scope: Some(uuid::Uuid::new_v4().to_string()),
        owned_runtime_dir: Some(old_dir),
    });
    schedule_drain(
        Arc::clone(&draining),
        Arc::clone(&operation_lock),
        Arc::clone(&core),
    );

    let first_poll_deadline = Instant::now() + Duration::from_secs(2);
    while fixture.accepted.load(AtomicOrdering::SeqCst) < 1 {
        assert!(Instant::now() < first_poll_deadline, "drain never polled");
        std::thread::sleep(Duration::from_millis(5));
    }
    {
        let _operation = operation_lock.lock().unwrap();
        draining
            .lock()
            .unwrap()
            .retain(|item| !Arc::ptr_eq(item, &core));
    }
    std::thread::sleep(DRAIN_POLL_INTERVAL + Duration::from_millis(150));
    assert_eq!(
        fixture.accepted.load(AtomicOrdering::SeqCst),
        1,
        "no poll may occur after lifecycle unregisters the core"
    );
    assert_eq!(fixture.join().len(), 1);
    old_process.stop().unwrap();
}

#[test]
fn managed_connections_aggregate_route_close_and_reject_forged_or_stale_ids() {
    let root = TestDir::new();
    let current_fixture = controller_fixture(
        vec![
            connection_body("current-native", "current.example", 10, 20),
            connection_body("current-native", "current.example", 10, 20),
        ],
        3,
        false,
    );
    let draining_fixture = controller_fixture(
        vec![
            connection_body("old-native", "old.example", 3, 4),
            connection_body("old-native", "old.example", 3, 4),
        ],
        4,
        false,
    );
    let (state, _, _) =
        state_with_managed_cores(root.path(), current_fixture.port, draining_fixture.port);
    let outsider = TcpListener::bind("127.0.0.1:0").unwrap();
    outsider.set_nonblocking(true).unwrap();

    let first = state.list_managed_connections().unwrap();
    assert_eq!(first.upload_total, 13);
    assert_eq!(first.download_total, 24);
    assert_eq!(first.connections.len(), 2);
    assert!(first
        .connections
        .iter()
        .all(|connection| uuid::Uuid::parse_str(&connection.id).is_ok()));
    let old_id = first
        .connections
        .iter()
        .find(|connection| connection.host == "old.example")
        .unwrap()
        .id
        .clone();
    let first_ids = first
        .connections
        .iter()
        .map(|connection| (connection.host.clone(), connection.id.clone()))
        .collect::<HashMap<_, _>>();

    let second = state.list_managed_connections().unwrap();
    let second_ids = second
        .connections
        .iter()
        .map(|connection| (connection.host.clone(), connection.id.clone()))
        .collect::<HashMap<_, _>>();
    assert_eq!(
        first_ids, second_ids,
        "opaque IDs must remain stable per owner"
    );

    assert!(state.close_managed_connection("forged-id").is_err());
    assert!(
        matches!(outsider.accept(), Err(error) if error.kind() == std::io::ErrorKind::WouldBlock)
    );
    state.close_managed_connection(&old_id).unwrap();
    assert!(state.close_managed_connection(&old_id).is_err());
    state.close_all_managed_connections().unwrap();

    let current_requests = current_fixture.join();
    let draining_requests = draining_fixture.join();
    assert_eq!(
        current_requests,
        vec![
            "GET /connections HTTP/1.1",
            "GET /connections HTTP/1.1",
            "DELETE /connections HTTP/1.1"
        ]
    );
    assert_eq!(
        draining_requests,
        vec![
            "GET /connections HTTP/1.1",
            "GET /connections HTTP/1.1",
            "DELETE /connections/old-native HTTP/1.1",
            "DELETE /connections HTTP/1.1"
        ]
    );
    state.stop_all_processes().unwrap();
}

#[test]
fn any_managed_controller_failure_preserves_routes_and_returns_error() {
    let root = TestDir::new();
    let healthy = controller_fixture(
        vec![connection_body("current", "current.example", 1, 2)],
        1,
        false,
    );
    let failing = controller_fixture(vec![], 1, true);
    let (state, _, _) = state_with_managed_cores(root.path(), healthy.port, failing.port);
    state.connection_routes.lock().unwrap().insert(
        "existing-opaque-id".into(),
        ConnectionRoute {
            scope: state.runtime_snapshot().unwrap().controller_scope.unwrap(),
            connection_id: "current".into(),
        },
    );

    let error = state.list_managed_connections().unwrap_err();
    assert!(error.contains("managed Mihomo controller"), "got: {error}");
    let routes = state.connection_routes.lock().unwrap();
    assert_eq!(routes.len(), 1);
    assert!(routes.contains_key("existing-opaque-id"));
    drop(routes);
    healthy.join();
    failing.join();
    state.stop_all_processes().unwrap();
}

#[test]
fn rollback_keeps_the_latest_controller_selection_instead_of_the_startup_node() {
    let groups = vec![crate::mihomo::controller::StrategyGroup {
        name: "Pingu Proxy".into(),
        kind: "Selector".into(),
        now: Some("Exit B".into()),
        all: vec!["Exit A".into(), "Exit B".into()],
        alive: true,
        history: vec![],
    }];
    let old = r#"{"mixed-port":2080,"proxy-groups":[{"name":"Pingu Proxy","type":"select","proxies":["Exit A","Exit B"],"default-selected":"Exit A"}]}"#;
    let restored: serde_json::Value =
        serde_json::from_str(&rollback_payload(old, &groups, false).unwrap()).unwrap();
    assert_eq!(restored["proxy-groups"][0]["default-selected"], "Exit B");
    assert_eq!(restored["mixed-port"], 2080);
    // No TUN section in this fixture, so the store stays off even with the
    // continuity flag supplied by a caller.
    assert_eq!(restored["profile"]["store-fake-ip"], serde_json::json!(false));
}

#[test]
fn failed_in_place_reload_keeps_ports_and_previous_selection_but_invalidates_old_probes() {
    let controller = controller_fixture(
        vec![r#"{"proxies":{"Pingu Proxy":{"type":"Selector","all":["A","B"],"now":"B"}}}"#.into()],
        3,
        false,
    );
    let root = TestDir::new();
    let original = root.path().join("original.json");
    std::fs::write(&original, r#"{"mixed-port":2080,"proxy-groups":[{"name":"Pingu Proxy","type":"select","default-selected":"A"}]}"#).unwrap();
    let candidate = root.path().join("candidate.json");
    std::fs::write(
        &candidate,
        r#"{"mixed-port":2081,"rules":["MATCH,REJECT"]}"#,
    )
    .unwrap();
    let system = Arc::new(RecordingSystemProxy::default());
    let state = ProxyState::new(MihomoProcess::new(), system.clone(), 2080);
    let previous = RuntimeSnapshot {
        listen_port: Some(2080),
        clash_api_port: Some(controller.port),
        config_path: Some(original.clone()),
        generation: 7,
        running_node_id: Some("B".into()),
        ..RuntimeSnapshot::default()
    };
    *state.runtime.lock().unwrap() = previous.clone();
    let mut runtime = RuntimeLaunch {
        config_path: candidate,
        owned_runtime_dir: None,
        node_id: "C".into(),
        node_name: "C".into(),
        node_address: String::new(),
        node_port: 0,
        group_id: "new".into(),
        group_name: "new".into(),
        clash_api_port: 9091,
        listen_port: 2081,
        tun_dns_upstreams: None,
        fake_ip_continuity: false,
    };
    let error = reload_runtime_in_place_with(
        &state,
        &mut runtime,
        &previous,
        ReloadOrigin::User,
        |port| {
            assert_eq!(port, 2080);
            Err("content probe failed".into())
        },
    )
    .unwrap_err();
    assert!(error.contains("previous routing restored"));
    let current = state.runtime_snapshot().unwrap();
    assert_eq!(current.generation, 8);
    assert_eq!(current.listen_port, Some(2080));
    assert_eq!(current.running_node_id.as_deref(), Some("B"));
    assert!(system.events.lock().unwrap().is_empty());
    let restored: serde_json::Value =
        serde_json::from_slice(&std::fs::read(original).unwrap()).unwrap();
    assert_eq!(restored["proxy-groups"][0]["default-selected"], "B");
    assert_eq!(
        controller.join(),
        vec![
            "GET /proxies HTTP/1.1",
            "PUT /configs HTTP/1.1",
            "PUT /configs HTTP/1.1"
        ]
    );
}

#[test]
fn routing_revisions_keep_the_same_traffic_and_controller_identity() {
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    *state.runtime.lock().unwrap() = RuntimeSnapshot {
        generation: 9,
        traffic_generation: 4,
        listen_port: Some(2080),
        controller_scope: Some("same-core".into()),
        running_node_id: Some("A".into()),
        ..RuntimeSnapshot::default()
    };
    state
        .routing_changed(Some(("B".into(), "Exit B".into())))
        .unwrap();
    let runtime = state.runtime_snapshot().unwrap();
    assert_eq!(runtime.generation, 10);
    assert_eq!(runtime.traffic_generation, 4);
    assert_eq!(runtime.controller_scope.as_deref(), Some("same-core"));
    assert_eq!(runtime.running_node_id.as_deref(), Some("B"));
    assert_eq!(runtime.listen_port, Some(2080));
}

// ---------------------------------------------------------------------------
// Startup readiness polls (Fix B) and DNS refresh wiring (Fix A)
// ---------------------------------------------------------------------------

#[derive(Clone)]
enum MockReply {
    /// Accept, read the request, then close without answering.
    Close,
    /// Answer with a fixed HTTP status and JSON body.
    Http { status: u16, body: String },
}

/// Scripted loopback controller. Each connection consumes the next reply in
/// `script`, then keeps serving `fallback`; `calls` counts accepted requests.
struct ScriptedMock {
    port: u16,
    calls: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ScriptedMock {
    fn start(script: Vec<MockReply>, fallback: MockReply) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let calls = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let calls_thread = Arc::clone(&calls);
        let stop_thread = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut replies = script.into_iter();
            while !stop_thread.load(AtomicOrdering::SeqCst) {
                let Ok((mut stream, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(2));
                    continue;
                };
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let mut buffer = [0_u8; 4096];
                let _ = stream.read(&mut buffer);
                calls_thread.fetch_add(1, AtomicOrdering::SeqCst);
                let reply = replies.next().unwrap_or_else(|| fallback.clone());
                match reply {
                    MockReply::Close => drop(stream),
                    MockReply::Http { status, body } => {
                        let reason = match status {
                            200 => "OK",
                            401 => "Unauthorized",
                            503 => "Service Unavailable",
                            _ => "Error",
                        };
                        let response = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\n\
                             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = stream.write_all(response.as_bytes());
                        let _ = stream.flush();
                    }
                }
            }
        });
        Self {
            port,
            calls,
            stop,
            thread: Some(thread),
        }
    }

    fn shutdown(mut self) -> usize {
        self.stop.store(true, AtomicOrdering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.calls.load(AtomicOrdering::SeqCst)
    }
}

fn tun_config(enable: bool, device: &str) -> String {
    serde_json::json!({ "tun": { "enable": enable, "device": device } }).to_string()
}

fn selection_runtime(port: u16) -> RuntimeLaunch {
    RuntimeLaunch {
        config_path: PathBuf::from("/tmp/pingu-selection.json"),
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
fn tun_verify_polls_until_mihomo_enables_its_interface() {
    let mock = ScriptedMock::start(
        vec![
            MockReply::Http { status: 200, body: tun_config(false, "") },
            MockReply::Http { status: 200, body: tun_config(false, "") },
        ],
        MockReply::Http { status: 200, body: tun_config(true, "utun99") },
    );
    let port = mock.port;
    let result = retry_until(
        Duration::from_millis(500),
        Duration::from_millis(10),
        |timeout| crate::system::tun::verify_interface_with(port, timeout, |_| true),
        is_transient_tun_error,
        || false,
    );
    assert!(result.is_ok(), "{:?}", result);
    assert_eq!(mock.shutdown(), 3);
}

#[test]
fn tun_verify_retries_while_the_utun_device_is_absent() {
    let mock = ScriptedMock::start(
        vec![],
        MockReply::Http { status: 200, body: tun_config(true, "utun99") },
    );
    let port = mock.port;
    let calls = Arc::clone(&mock.calls);
    let result = retry_until(
        Duration::from_millis(400),
        Duration::from_millis(10),
        move |timeout| {
            crate::system::tun::verify_interface_with(port, timeout, |device| {
                device == "utun99" && calls.load(AtomicOrdering::SeqCst) >= 2
            })
        },
        is_transient_tun_error,
        || false,
    );
    assert!(result.is_ok(), "{:?}", result);
    mock.shutdown();
}

#[test]
fn tun_verify_timeout_returns_the_original_not_enabled_message() {
    let mock = ScriptedMock::start(
        vec![],
        MockReply::Http { status: 200, body: tun_config(false, "") },
    );
    let port = mock.port;
    let started = Instant::now();
    let error = retry_until(
        Duration::from_millis(200),
        Duration::from_millis(20),
        |timeout| crate::system::tun::verify_interface_with(port, timeout, |_| true),
        is_transient_tun_error,
        || false,
    )
    .unwrap_err();
    assert!(
        error.contains("did not enable its TUN interface"),
        "got: {error}"
    );
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(mock.shutdown() >= 1);
}

#[test]
fn selection_retries_transport_drops_then_succeeds() {
    let proxies = r#"{"proxies":{"Pingu Proxy":{"type":"Selector","all":["A","B"],"now":"Exit B [n2]"}}}"#;
    let mock = ScriptedMock::start(
        vec![MockReply::Close, MockReply::Close],
        MockReply::Http { status: 200, body: proxies.to_string() },
    );
    let mut runtime = selection_runtime(mock.port);
    let result = retry_until(
        Duration::from_millis(800),
        Duration::from_millis(10),
        |timeout| synchronize_selected_node_with_timeout(&mut runtime, timeout),
        is_transient_selection_error,
        || false,
    );
    assert!(result.is_ok(), "{:?}", result);
    assert_eq!(runtime.node_name, "Exit B [n2]");
    assert_eq!(runtime.node_id, "__subscriptions__");
    assert_eq!(mock.shutdown(), 3);
}

#[test]
fn http_status_error_is_not_retried_for_selection() {
    let mock = ScriptedMock::start(
        vec![],
        MockReply::Http {
            status: 401,
            body: r#"{"message":"unauthorized"}"#.into(),
        },
    );
    let mut runtime = selection_runtime(mock.port);
    let attempts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&attempts);
    let error = retry_until(
        Duration::from_millis(500),
        Duration::from_millis(10),
        |timeout| {
            counted.fetch_add(1, AtomicOrdering::SeqCst);
            synchronize_selected_node_with_timeout(&mut runtime, timeout)
        },
        is_transient_selection_error,
        || false,
    )
    .unwrap_err();
    assert!(error.contains("HTTP 401"), "got: {error}");
    assert_eq!(attempts.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(mock.shutdown(), 1);
}

/// Running fake core plus a DNS baseline; stops the child on drop so the test
/// binary never leaves a sleeping shell behind.
struct RunningDnsState {
    state: ProxyState,
    _root: TestDir,
}

impl Drop for RunningDnsState {
    fn drop(&mut self) {
        let _ = self.state.active_process().map(|process| process.stop());
    }
}

fn running_dns_state(baseline: Vec<String>) -> RunningDnsState {
    running_dns_state_with_continuity(baseline, false)
}

fn running_dns_state_with_continuity(
    baseline: Vec<String>,
    fake_ip_continuity: bool,
) -> RunningDnsState {
    let root = TestDir::new();
    let script = fake_core_script(root.path());
    let runtime_dir = root.path().join("core");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let config = runtime_dir.join("config.json");
    std::fs::write(&config, b"{}").unwrap();
    let process = MihomoProcess::with_binary_for_test(script.to_string_lossy().into_owned());
    process.start(config.to_str().unwrap()).unwrap();
    let state = ProxyState::new(process, Arc::new(RecordingSystemProxy::default()), 2080);
    *state.runtime.lock().unwrap() = RuntimeSnapshot {
        tun_dns_upstreams: Some(baseline),
        fake_ip_continuity,
        ..RuntimeSnapshot::default()
    };
    RunningDnsState { state, _root: root }
}

fn dns_notice_count(state: &ProxyState) -> usize {
    state
        .get_logs()
        .iter()
        .filter(|entry| entry.level == "info" && entry.message == "System DNS changed; reconnect to apply")
        .count()
}

fn outdated_notice_count(state: &ProxyState) -> usize {
    state
        .get_logs()
        .iter()
        .filter(|entry| {
            entry.message
                == "Network helper core lacks fake-IP continuity; run --update-network-helper to apply DNS changes automatically"
        })
        .count()
}

/// Poll once with an observation that always returns `servers` and a reload
/// closure that counts calls. Returns the reload counter shared by the test.
fn dns_tick(
    state: &ProxyState,
    watch: &mut DnsChangeWatch,
    now: Instant,
    servers: &[String],
    reloads: &Arc<AtomicUsize>,
) -> Result<(), String> {
    let servers = servers.to_vec();
    let reloads = Arc::clone(reloads);
    poll_tun_dns(
        state,
        watch,
        now,
        || Ok(servers),
        move || {
            reloads.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        },
    )
}

/// Replace the active connect's scope without holding the snapshot lock across
/// a poll (which would re-enter the non-reentrant mutex).
fn set_runtime_scope(state: &ProxyState, scope: Option<&str>) {
    let mut runtime = state.runtime.lock().unwrap();
    runtime.controller_scope = scope.map(str::to_owned);
}

#[test]
fn dns_gate_closed_never_reloads_and_logs_reconnect_once_per_set_and_outdated_once() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let set_a = vec!["udp://10.0.0.1:53".to_owned()];
    let set_b = vec!["udp://10.0.0.2:53".to_owned()];
    let harness = running_dns_state(baseline.clone());
    let state = &harness.state;
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let reloads = Arc::new(AtomicUsize::new(0));

    // Set A is seeded at t=0 and stays stable; the 30 s debounce fires once
    // at t=30. Poll through t=120 s with the same set.
    for seconds in 0..=120u64 {
        dns_tick(
            state,
            &mut watch,
            t0 + Duration::from_secs(seconds),
            &set_a,
            &reloads,
        )
        .unwrap();
    }
    // A different stable set gets its own notification after its debounce.
    for seconds in 121..=180u64 {
        dns_tick(
            state,
            &mut watch,
            t0 + Duration::from_secs(seconds),
            &set_b,
            &reloads,
        )
        .unwrap();
    }

    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(dns_notice_count(state), 2);
    assert_eq!(outdated_notice_count(state), 1);
    assert!(state.is_running());
    let snapshot = state.runtime_snapshot().unwrap();
    assert_eq!(snapshot.tun_dns_upstreams, Some(baseline));
    assert!(
        state
            .get_logs()
            .iter()
            .all(|entry| !entry.message.contains("routing reloaded")),
        "notify-only watch must never log a reload: {:?}",
        state.get_logs()
    );
}

#[test]
fn dns_gate_open_runs_reload_closure_once_logs_success_and_keeps_core_up() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let next = vec!["udp://10.0.0.1:53".to_owned()];
    let harness = running_dns_state_with_continuity(baseline, true);
    let state = &harness.state;
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let reloads = Arc::new(AtomicUsize::new(0));

    // The 30 s debounce edge and the 10-minute rate gate are covered in
    // dns_watch/tests.rs; here only the gate wiring matters.
    dns_tick(state, &mut watch, t0, &next, &reloads).unwrap();
    dns_tick(state, &mut watch, t0 + Duration::from_secs(30), &next, &reloads).unwrap();
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(dns_notice_count(state), 0);
    assert!(
        state
            .get_logs()
            .iter()
            .any(|entry| entry.message == "System DNS changed; routing reloaded without restarting the core"),
        "{:?}",
        state.get_logs()
    );
    // A DNS-watch reload never tears the core down.
    assert!(state.is_running());
}

#[test]
fn dns_scope_change_without_stopped_tick_restarts_debounce() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let changed = vec!["udp://10.0.0.1:53".to_owned()];
    let harness = running_dns_state_with_continuity(baseline, true);
    let state = &harness.state;
    set_runtime_scope(state, Some("connect-1"));
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let reloads = Arc::new(AtomicUsize::new(0));

    // First connect: the stable set reloads once at t=30.
    dns_tick(state, &mut watch, t0, &changed, &reloads).unwrap();
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(30),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 1);

    // Reconnect inside the poll interval: a fresh scope appears with no
    // stopped tick and the fake core stays running.
    set_runtime_scope(state, Some("connect-2"));
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(40),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 1);
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(69),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 1);
    // The new debounce is 30 s from t=40, not gated by the t=30 attempt.
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(70),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 2);
    assert!(state.is_running());
}

#[test]
fn dns_scope_change_rearms_outdated_advisory_and_reconnect_notice() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let changed = vec!["udp://10.0.0.1:53".to_owned()];
    // Continuity absent: notify-only mode plus the once-per-connect advisory.
    let harness = running_dns_state(baseline);
    let state = &harness.state;
    set_runtime_scope(state, Some("connect-1"));
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let reloads = Arc::new(AtomicUsize::new(0));

    dns_tick(state, &mut watch, t0, &changed, &reloads).unwrap();
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(30),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(outdated_notice_count(state), 1);
    assert_eq!(dns_notice_count(state), 1);

    // A reconnect inside the interval gets a new scope; the advisory is
    // re-armed and logged again on the first tick of the new connect.
    set_runtime_scope(state, Some("connect-2"));
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(40),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(outdated_notice_count(state), 2);
    assert_eq!(dns_notice_count(state), 1);

    // The reconnect's own debounce must elapse before its notice refires.
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(69),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(dns_notice_count(state), 1);
    dns_tick(
        state,
        &mut watch,
        t0 + Duration::from_secs(70),
        &changed,
        &reloads,
    )
    .unwrap();
    assert_eq!(dns_notice_count(state), 2);
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 0);
}

#[test]
fn flapping_dns_change_never_announces_or_reloads() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let a = vec!["udp://10.0.0.1:53".to_owned()];
    let b = vec!["udp://10.0.0.2:53".to_owned()];
    let harness = running_dns_state(baseline);
    let state = &harness.state;
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let reloads = Arc::new(AtomicUsize::new(0));

    for (seconds, servers) in [
        (0, a.clone()),
        (2, b.clone()),
        (4, a.clone()),
        (6, b.clone()),
        (8, a),
    ] {
        dns_tick(
            state,
            &mut watch,
            t0 + Duration::from_secs(seconds),
            &servers,
            &reloads,
        )
        .unwrap();
    }
    assert_eq!(dns_notice_count(state), 0);
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 0);
}

#[test]
fn dns_poll_skips_while_a_user_phase_owns_the_lifecycle() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let harness = running_dns_state(baseline);
    let _phase = harness.state.operation_phase("switching");
    let mut watch = DnsChangeWatch::new();
    let observed = AtomicUsize::new(0);
    let reloads = Arc::new(AtomicUsize::new(0));
    let outcome = poll_tun_dns(
        &harness.state,
        &mut watch,
        Instant::now() + Duration::from_secs(60),
        || {
            observed.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(vec!["udp://10.0.0.1:53".to_owned()])
        },
        || {
            reloads.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        },
    );
    assert_eq!(outcome, Ok(()));
    assert_eq!(observed.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(dns_notice_count(&harness.state), 0);
}

#[test]
fn connect_timing_line_formats_every_stage_in_order() {
    let timing = ConnectTiming {
        prepare_ms: 1,
        core_start_ms: 2,
        ready_ms: 3,
        select_ms: 4,
        tun_ms: 5,
        verify_ms: 6,
        system_proxy_ms: 7,
        total_ms: 28,
        verify_attempts: VerifyAttemptCounts {
            egress: 1,
            cloudflare: 2,
            google: 3,
        },
    };
    assert_eq!(
        timing.line(),
        "Connect timing (ms): prepare=1, core_start=2, ready=3, select=4, tun=5, \
         verify=6, system_proxy=7, total=28, verify_attempts=1/2/3"
    );
}

// ---------------------------------------------------------------------------
// Hard startup deadline, disconnect cancellation, DNS gate reset, and reload
// origin (connection fix round 2)
// ---------------------------------------------------------------------------

/// Deterministic clock: `sleep` advances the stored instant instead of waiting.
struct FakeClock {
    start: Instant,
    now: Cell<Instant>,
}

impl FakeClock {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            start: now,
            now: Cell::new(now),
        }
    }

    fn elapsed(&self) -> Duration {
        self.now.get().duration_since(self.start)
    }
}

impl StartupClock for FakeClock {
    fn now(&self) -> Instant {
        self.now.get()
    }

    fn sleep(&self, duration: Duration) {
        self.now.set(self.now.get() + duration);
    }
}

#[test]
fn retry_deadline_bounds_each_attempt_timeout_and_total() {
    let clock = FakeClock::new();
    let started = clock.now();
    let deadline = Duration::from_secs(10);
    let interval = Duration::from_secs(1);
    let mut budgets: Vec<(Duration, Duration)> = Vec::new();
    let calls = AtomicUsize::new(0);

    let result = retry_until_with_clock(
        &clock,
        deadline,
        interval,
        |timeout| -> Result<(), String> {
            let remaining = deadline.saturating_sub(clock.now().duration_since(started));
            budgets.push((remaining, timeout));
            calls.fetch_add(1, AtomicOrdering::SeqCst);
            // An attempt that always times out consumes exactly its timeout.
            clock.sleep(timeout);
            Err("Mihomo controller unavailable.".to_string())
        },
        is_transient_controller_error,
        || false,
    );

    assert!(result.is_err());
    assert!(
        clock.now().duration_since(started) <= deadline + Duration::from_millis(50),
        "total exceeded deadline: {:?}",
        clock.now().duration_since(started)
    );
    for (remaining, timeout) in &budgets {
        assert!(
            timeout <= remaining,
            "attempt timeout {timeout:?} exceeds remaining {remaining:?}"
        );
    }
    assert_eq!(calls.load(AtomicOrdering::SeqCst), budgets.len());
}

#[test]
fn retry_zero_deadline_still_makes_one_floored_attempt() {
    let clock = FakeClock::new();
    let started = clock.now();
    let mut timeouts = Vec::new();

    let result = retry_until_with_clock(
        &clock,
        Duration::ZERO,
        Duration::from_millis(10),
        |timeout| -> Result<(), String> {
            timeouts.push(timeout);
            clock.sleep(timeout);
            Err("Mihomo controller unavailable.".to_string())
        },
        is_transient_controller_error,
        || false,
    );

    assert!(result.is_err());
    assert_eq!(timeouts.len(), 1);
    assert_eq!(timeouts[0], STARTUP_ATTEMPT_TIMEOUT_MIN);
    // Total overrun is at most the single floored attempt.
    assert!(clock.now().duration_since(started) <= STARTUP_ATTEMPT_TIMEOUT_MIN);
}

#[test]
fn retry_keeps_specific_tun_error_over_later_controller_timeouts() {
    let clock = FakeClock::new();
    let calls = AtomicUsize::new(0);
    let tun_message = "Mihomo did not enable its TUN interface. Check the core logs.";

    // 2.3 s budget with a 100 ms interval: a fast definite TUN answer, then a
    // capped 2 s transport timeout, then the final 100 ms floored sliver.
    let error = retry_until_with_clock(
        &clock,
        Duration::from_millis(2300),
        Duration::from_millis(100),
        |timeout| -> Result<(), String> {
            let attempt = calls.fetch_add(1, AtomicOrdering::SeqCst);
            if attempt == 0 {
                return Err(tun_message.to_string());
            }
            clock.sleep(timeout);
            Err("Mihomo controller unavailable.".to_string())
        },
        is_transient_tun_error,
        || false,
    )
    .unwrap_err();

    assert_eq!(error, tun_message);
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 3);
}

/// Clock that raises the real disconnect intent once fake time crosses 1 s,
/// while a backoff sleep slice is advancing. The raised guard is owned by the
/// clock so it stays held (and the intent stays pending) until the test ends.
struct IntentClock<'a> {
    fake: FakeClock,
    state: &'a ProxyState,
    intent: RefCell<Option<DisconnectIntentGuard<'a>>>,
    raised_at: Cell<Option<Instant>>,
    raise_after: Duration,
}

impl StartupClock for IntentClock<'_> {
    fn now(&self) -> Instant {
        self.fake.now()
    }

    fn sleep(&self, duration: Duration) {
        self.fake.sleep(duration);
        if self.raised_at.get().is_none() && self.fake.elapsed() >= self.raise_after {
            self.raised_at.set(Some(self.fake.now()));
            *self.intent.borrow_mut() = Some(self.state.raise_disconnect_intent());
        }
    }
}

#[test]
fn retry_cancels_during_backoff_when_disconnect_intent_is_raised() {
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    let clock = IntentClock {
        fake: FakeClock::new(),
        state: &state,
        intent: RefCell::new(None),
        raised_at: Cell::new(None),
        raise_after: Duration::from_secs(1),
    };
    let calls = AtomicUsize::new(0);

    let result = retry_until_with_clock(
        &clock,
        Duration::from_secs(10),
        Duration::from_millis(300),
        |timeout| -> Result<(), String> {
            calls.fetch_add(1, AtomicOrdering::SeqCst);
            clock.sleep(timeout.min(Duration::from_millis(50)));
            Err("Mihomo controller unavailable.".to_string())
        },
        is_transient_controller_error,
        || state.connect_cancelled(),
    );

    assert_eq!(result.unwrap_err(), "Connect cancelled");
    let raised_at = clock.raised_at.get().expect("disconnect intent was raised");
    assert!(
        clock.now().duration_since(raised_at) <= Duration::from_millis(200),
        "cancel was not observed within 200 ms fake time"
    );
    // The intent is still held by the slot, so the predicate stays true.
    assert!(state.disconnect_pending());
    // No attempt runs after cancellation: three attempts before the backoff
    // slice in which the intent was raised.
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 3);
}

#[test]
fn disconnect_core_clears_intent_before_a_later_connect() {
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );

    disconnect_core(&state).unwrap();
    assert!(!state.disconnect_pending());

    // The stale counter must not cancel the following connect attempt.
    let outcome = retry_until(
        Duration::from_millis(100),
        Duration::from_millis(10),
        |_| Ok::<(), String>(()),
        is_transient_controller_error,
        || state.connect_cancelled(),
    );
    assert!(outcome.is_ok());
}

#[test]
fn poll_tun_dns_in_system_proxy_mode_never_observes_or_reloads() {
    let harness = running_dns_state(vec!["udp://192.168.1.1:53".to_owned()]);
    // A running core without a TUN baseline is system-proxy mode.
    *harness.state.runtime.lock().unwrap() = RuntimeSnapshot::default();

    let mut watch = DnsChangeWatch::new();
    let observed = AtomicUsize::new(0);
    let reloads = Arc::new(AtomicUsize::new(0));
    let outcome = poll_tun_dns(
        &harness.state,
        &mut watch,
        Instant::now(),
        || {
            observed.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(vec!["udp://10.0.0.1:53".to_owned()])
        },
        || {
            reloads.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        },
    );

    assert_eq!(outcome, Ok(()));
    assert_eq!(observed.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 0);
    assert_eq!(dns_notice_count(&harness.state), 0);
}

#[test]
fn poll_tun_dns_reset_on_stop_forces_a_fresh_debounce_after_reconnect() {
    let baseline = vec!["udp://192.168.1.1:53".to_owned()];
    let changed = vec!["udp://10.0.0.1:53".to_owned()];
    let harness = running_dns_state(baseline);
    let state = &harness.state;
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let reloads = Arc::new(AtomicUsize::new(0));

    // The change is pending but has not crossed the 30 s window.
    dns_tick(state, &mut watch, t0, &changed, &reloads).unwrap();
    dns_tick(state, &mut watch, t0 + Duration::from_secs(4), &changed, &reloads).unwrap();
    assert_eq!(dns_notice_count(state), 0);

    // One tick while the core is stopped resets the watcher and never observes.
    let process = state.active_process().unwrap();
    process.stop().unwrap();
    let observed_while_down = AtomicUsize::new(0);
    let outcome = poll_tun_dns(
        state,
        &mut watch,
        t0 + Duration::from_secs(4),
        || {
            observed_while_down.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(changed.clone())
        },
        || Ok(()),
    );
    assert_eq!(outcome, Ok(()));
    assert_eq!(observed_while_down.load(AtomicOrdering::SeqCst), 0);

    // Reconnect the same fake core with the same changed set.
    let config = harness._root.path().join("core").join("config.json");
    process.start(config.to_str().unwrap()).unwrap();

    // A stale window would already be old enough to fire here; the reset means
    // the reconnect starts a brand-new 30 s debounce.
    dns_tick(state, &mut watch, t0 + Duration::from_secs(6), &changed, &reloads).unwrap();
    dns_tick(state, &mut watch, t0 + Duration::from_secs(9), &changed, &reloads).unwrap();
    assert_eq!(dns_notice_count(state), 0);
    dns_tick(state, &mut watch, t0 + Duration::from_secs(35), &changed, &reloads).unwrap();
    // First seen at t=6; t=35 is only 29 s later.
    assert_eq!(dns_notice_count(state), 0);
    dns_tick(state, &mut watch, t0 + Duration::from_secs(36), &changed, &reloads).unwrap();
    assert_eq!(dns_notice_count(state), 1);
    assert_eq!(reloads.load(AtomicOrdering::SeqCst), 0);
}

/// Running fake core plus scripted controller where the apply and rollback
/// PUTs both fail. The core is stopped by the harness Drop.
struct RollbackFailureHarness {
    state: ProxyState,
    previous: RuntimeSnapshot,
    runtime: RuntimeLaunch,
    mock: ScriptedMock,
    _core_root: TestDir,
    _config_root: TestDir,
}

impl Drop for RollbackFailureHarness {
    fn drop(&mut self) {
        let _ = self.state.active_process().map(|process| process.stop());
        self.mock.stop.store(true, AtomicOrdering::SeqCst);
        if let Some(thread) = self.mock.thread.take() {
            let _ = thread.join();
        }
    }
}

fn rollback_failure_harness() -> RollbackFailureHarness {
    let proxies = r#"{"proxies":{"Pingu Proxy":{"type":"Selector","all":["A","B"],"now":"B"}}}"#;
    let mock = ScriptedMock::start(
        vec![
            MockReply::Http {
                status: 200,
                body: proxies.to_string(),
            },
            MockReply::Http {
                status: 500,
                body: "apply failed".to_string(),
            },
            MockReply::Http {
                status: 500,
                body: "rollback failed".to_string(),
            },
        ],
        MockReply::Http {
            status: 500,
            body: "unexpected".to_string(),
        },
    );

    let core_root = TestDir::new();
    let script = fake_core_script(core_root.path());
    let core_dir = core_root.path().join("core");
    std::fs::create_dir_all(&core_dir).unwrap();
    let core_config = core_dir.join("config.json");
    std::fs::write(&core_config, b"{}").unwrap();
    let process = MihomoProcess::with_binary_for_test(script.to_string_lossy().into_owned());
    process.start(core_config.to_str().unwrap()).unwrap();
    let state = ProxyState::new(process, Arc::new(RecordingSystemProxy::default()), 2080);

    let config_root = TestDir::new();
    let original = config_root.path().join("original.json");
    std::fs::write(
        &original,
        r#"{"mixed-port":2080,"proxy-groups":[{"name":"Pingu Proxy","type":"select","default-selected":"A"}]}"#,
    )
    .unwrap();
    let candidate = config_root.path().join("candidate.json");
    std::fs::write(
        &candidate,
        r#"{"mixed-port":2081,"rules":["MATCH,REJECT"]}"#,
    )
    .unwrap();

    let previous = RuntimeSnapshot {
        listen_port: Some(2080),
        clash_api_port: Some(mock.port),
        config_path: Some(original),
        generation: 7,
        running_node_id: Some("B".into()),
        ..RuntimeSnapshot::default()
    };
    *state.runtime.lock().unwrap() = previous.clone();
    let runtime = RuntimeLaunch {
        config_path: candidate,
        owned_runtime_dir: None,
        node_id: "C".into(),
        node_name: "C".into(),
        node_address: String::new(),
        node_port: 0,
        group_id: "new".into(),
        group_name: "new".into(),
        clash_api_port: 9091,
        listen_port: 2081,
        tun_dns_upstreams: None,
        fake_ip_continuity: false,
    };

    RollbackFailureHarness {
        state,
        previous,
        runtime,
        mock,
        _core_root: core_root,
        _config_root: config_root,
    }
}

#[test]
fn user_reload_rollback_failure_tears_the_core_down() {
    let mut harness = rollback_failure_harness();
    let error = reload_runtime_in_place_with(
        &harness.state,
        &mut harness.runtime,
        &harness.previous,
        ReloadOrigin::User,
        |_| Ok(Vec::new()),
    )
    .unwrap_err();

    assert!(error.contains("rollback failed"), "got: {error}");
    assert!(!harness.state.is_running());
    let snapshot = harness.state.runtime_snapshot().unwrap();
    assert_eq!(snapshot.listen_port, None);
    assert_eq!(snapshot.clash_api_port, None);
}

#[test]
fn dns_reload_rollback_failure_never_tears_the_core_down() {
    let mut harness = rollback_failure_harness();
    harness.previous.fake_ip_continuity = true;
    let error = reload_runtime_in_place_with(
        &harness.state,
        &mut harness.runtime,
        &harness.previous,
        ReloadOrigin::DnsWatch,
        |_| Ok(Vec::new()),
    )
    .unwrap_err();

    assert!(error.contains("rollback failed"), "got: {error}");
    // The DNS watch must preserve the live core and its controller identity;
    // only a user-initiated reload owns the teardown on rollback failure.
    assert!(harness.state.is_running());
    let snapshot = harness.state.runtime_snapshot().unwrap();
    assert_eq!(snapshot.listen_port, Some(2080));
    assert_eq!(snapshot.clash_api_port, Some(harness.mock.port));
}

/// Loopback controller that records the raw body of every `PUT /configs`.
struct PayloadMock {
    port: u16,
    payloads: Arc<Mutex<Vec<String>>>,
    join: Option<JoinHandle<()>>,
}

impl Drop for PayloadMock {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn payload_mock() -> PayloadMock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let payloads = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&payloads);
    let join = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut puts = 0;
        while puts < 1 && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut length = 0usize;
            let mut expect_continue = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("expect:") && lower.contains("100-continue") {
                    expect_continue = true;
                }
            }
            if expect_continue {
                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                let _ = stream.flush();
            }
            let mut body = vec![0u8; length];
            if length > 0 {
                let _ = reader.read_exact(&mut body);
            }
            if request_line.starts_with("PUT ") {
                recorded
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).into_owned());
                puts += 1;
                let _ = stream.write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                );
            } else if request_line.starts_with("GET ") {
                let groups = r#"{"proxies":{"Pingu Proxy":{"type":"Selector","all":["A","B"],"now":"B"}}}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{groups}",
                    groups.len()
                );
                let _ = stream.write_all(response.as_bytes());
            }
        }
    });
    PayloadMock {
        port,
        payloads,
        join: Some(join),
    }
}

/// System-proxy mode (`tun.enable=false`) must keep the memory store and the
/// constant TUN section on reload even when the core reports continuity: the
/// persistent store and its stable cache exist only on the root TUN path. The
/// TUN-mode `true` case is covered by
/// `tun_reload_rollback_keeps_persistent_store_mode`.
#[test]
fn system_mode_reload_payload_keeps_memory_store_and_constant_tun() {
    let root = TestDir::new();
    let original_path = root.path().join("original.json");
    let candidate_path = root.path().join("candidate.json");
    let tun = serde_json::json!({
        "enable": false,
        "stack": "system",
        "auto-route": true,
        "auto-detect-interface": true,
        "mtu": 1500,
        "dns-hijack": ["any:53"],
        "inet6-address": "fdfe:dcba:9876::1/64"
    });
    let original = serde_json::json!({
        "mixed-port": 2080,
        "tun": tun,
        "dns": {"direct-nameserver": ["udp://192.0.2.53:53"]},
        "proxy-groups": [{"name": "Pingu Proxy", "type": "select", "default-selected": "A"}]
    });
    let candidate = serde_json::json!({
        "tun": tun,
        "dns": {"direct-nameserver": ["udp://198.51.100.7:53"]}
    });
    std::fs::write(&original_path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
    std::fs::write(&candidate_path, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();

    let mut mock = payload_mock();
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    // Continuity is true, but the payload does not run TUN: the store must
    // still stay off because no stable cache was created on this path.
    let previous = RuntimeSnapshot {
        listen_port: Some(2080),
        clash_api_port: Some(mock.port),
        config_path: Some(original_path.clone()),
        generation: 3,
        fake_ip_continuity: true,
        ..RuntimeSnapshot::default()
    };
    *state.runtime.lock().unwrap() = previous.clone();
    let mut runtime = RuntimeLaunch {
        config_path: candidate_path,
        owned_runtime_dir: None,
        // Skips the extra selected-node controller PUT.
        node_id: "__chain__".into(),
        node_name: "chain".into(),
        node_address: String::new(),
        node_port: 0,
        group_id: "g".into(),
        group_name: "G".into(),
        clash_api_port: 9091,
        listen_port: 2081,
        tun_dns_upstreams: Some(vec!["udp://198.51.100.7:53".to_owned()]),
        fake_ip_continuity: true,
    };

    reload_runtime_in_place_with(
        &state,
        &mut runtime,
        &previous,
        ReloadOrigin::DnsWatch,
        |_| Ok(Vec::new()),
    )
    .unwrap();

    // Join the capture thread before reading the recorded bodies.
    drop(mock.join.take().unwrap().join());
    let bodies = mock.payloads.lock().unwrap();
    assert_eq!(bodies.len(), 1);
    let outer: serde_json::Value = serde_json::from_str(&bodies[0]).unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();

    // System-proxy mode never enables the worker's stable cache, so the store
    // stays off regardless of the core's continuity capability.
    assert_eq!(payload["profile"]["store-fake-ip"], serde_json::json!(false));
    assert_eq!(payload["profile"]["store-selected"], serde_json::json!(false));
    assert_eq!(payload["tun"], original["tun"]);
    assert_eq!(payload["tun"], candidate["tun"]);
    // The DNS upstreams from the new generation are genuinely different.
    assert_ne!(
        payload["dns"]["direct-nameserver"],
        original["dns"]["direct-nameserver"]
    );

    // The applied payload is also what the runtime file now contains.
    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&original_path).unwrap()).unwrap();
    assert_eq!(on_disk["profile"]["store-fake-ip"], serde_json::json!(false));
}

#[test]
fn reload_store_fake_ip_gate_needs_continuity_and_enabled_tun() {
    let tun = serde_json::json!({"tun": {"enable": true}});
    let system = serde_json::json!({"tun": {"enable": false}});
    let missing_tun = serde_json::json!({});

    assert!(reload_store_fake_ip(true, &tun));
    assert!(!reload_store_fake_ip(false, &tun));
    assert!(!reload_store_fake_ip(true, &system));
    assert!(!reload_store_fake_ip(true, &missing_tun));
}

/// Loopback controller for a failed first PUT followed by a successful
/// rollback PUT. Records every PUT body so the forward and rollback store
/// modes can be compared.
struct RollbackStoreMock {
    port: u16,
    put_bodies: Arc<Mutex<Vec<String>>>,
    join: Option<JoinHandle<()>>,
}

impl Drop for RollbackStoreMock {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn rollback_store_mock() -> RollbackStoreMock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let put_bodies = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&put_bodies);
    let join = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut puts = 0;
        while puts < 2 && Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                continue;
            }
            let mut length = 0usize;
            let mut expect_continue = false;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                let lower = line.to_ascii_lowercase();
                if let Some(value) = lower.strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap_or(0);
                }
                if lower.starts_with("expect:") && lower.contains("100-continue") {
                    expect_continue = true;
                }
            }
            if expect_continue {
                let _ = stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
                let _ = stream.flush();
            }
            let mut body = vec![0u8; length];
            if length > 0 {
                let _ = reader.read_exact(&mut body);
            }
            if request_line.starts_with("GET ") {
                let groups = r#"{"proxies":{"Pingu Proxy":{"type":"Selector","all":["A","B"],"now":"B"}}}"#;
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{groups}",
                    groups.len()
                );
                let _ = stream.write_all(response.as_bytes());
            } else if request_line.starts_with("PUT ") {
                recorded
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&body).into_owned());
                puts += 1;
                // The forward apply fails; the rollback must be accepted.
                let status = if puts == 1 { 500 } else { 204 };
                let (reason, payload) = if status == 500 {
                    (
                        "Internal Server Error",
                        b"apply failed".as_slice(),
                    )
                } else {
                    ("No Content", b"".as_slice())
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                let _ = stream.write_all(response.as_bytes());
                if !payload.is_empty() {
                    let _ = stream.write_all(payload);
                }
            }
        }
    });
    RollbackStoreMock {
        port,
        put_bodies,
        join: Some(join),
    }
}

fn put_payload_store_fake_ip(raw_body: &str) -> serde_json::Value {
    let outer: serde_json::Value = serde_json::from_str(raw_body).unwrap();
    let payload: serde_json::Value =
        serde_json::from_str(outer["payload"].as_str().unwrap()).unwrap();
    payload["profile"]["store-fake-ip"].clone()
}

/// A failed first TUN reload must roll back with the same persistent store
/// mode the forward payload used: both PUT bodies carry
/// `profile.store-fake-ip=true` on a continuity-capable TUN core.
#[test]
fn tun_reload_rollback_keeps_persistent_store_mode() {
    let root = TestDir::new();
    let original_path = root.path().join("original.json");
    let candidate_path = root.path().join("candidate.json");
    let tun = serde_json::json!({
        "enable": true,
        "stack": "mixed",
        "auto-route": true,
        "auto-detect-interface": true,
        "strict-route": true,
        "mtu": 1500,
        "dns-hijack": ["any:53", "tcp://any:53"],
        "inet6-address": ["fdfe:dcba:9876::1/126"]
    });
    // The app's own connect-time file has the generated memory-store default.
    let original = serde_json::json!({
        "mixed-port": 2080,
        "tun": tun,
        "profile": {"store-selected": false, "store-fake-ip": false},
        "dns": {"direct-nameserver": ["udp://192.0.2.53:53"]},
        "proxy-groups": [{"name": "Pingu Proxy", "type": "select", "default-selected": "A"}]
    });
    let candidate = serde_json::json!({
        "mixed-port": 2081,
        "tun": tun,
        "profile": {"store-selected": false, "store-fake-ip": false},
        "dns": {"direct-nameserver": ["udp://198.51.100.7:53"]}
    });
    std::fs::write(&original_path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
    std::fs::write(&candidate_path, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();

    let mut mock = rollback_store_mock();
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    let previous = RuntimeSnapshot {
        listen_port: Some(2080),
        clash_api_port: Some(mock.port),
        config_path: Some(original_path.clone()),
        generation: 4,
        fake_ip_continuity: true,
        controller_scope: Some("connect-1".into()),
        ..RuntimeSnapshot::default()
    };
    *state.runtime.lock().unwrap() = previous.clone();
    let mut runtime = RuntimeLaunch {
        config_path: candidate_path,
        owned_runtime_dir: None,
        node_id: "__chain__".into(),
        node_name: "chain".into(),
        node_address: String::new(),
        node_port: 0,
        group_id: "g".into(),
        group_name: "G".into(),
        clash_api_port: 9091,
        listen_port: 2081,
        tun_dns_upstreams: Some(vec!["udp://198.51.100.7:53".to_owned()]),
        fake_ip_continuity: true,
    };

    let error = reload_runtime_in_place_with(
        &state,
        &mut runtime,
        &previous,
        ReloadOrigin::DnsWatch,
        |_| Ok(Vec::new()),
    )
    .unwrap_err();
    assert!(
        error.contains("previous routing restored"),
        "expected a successful rollback, got: {error}"
    );

    drop(mock.join.take().unwrap().join());
    let bodies = mock.put_bodies.lock().unwrap();
    assert_eq!(bodies.len(), 2, "forward PUT plus rollback PUT");
    let forward_store = put_payload_store_fake_ip(&bodies[0]);
    let rollback_store = put_payload_store_fake_ip(&bodies[1]);
    assert_eq!(forward_store, serde_json::json!(true));
    assert_eq!(
        rollback_store, forward_store,
        "rollback must keep the forward payload's store mode"
    );

    // The rollback also rewrote the app config with the same store mode.
    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&original_path).unwrap()).unwrap();
    assert_eq!(on_disk["profile"]["store-fake-ip"], serde_json::json!(true));
    assert_eq!(on_disk["tun"]["enable"], serde_json::json!(true));
}

#[test]
fn dns_watch_reload_commits_local_dns_even_when_proxy_verify_fails() {
    let root = TestDir::new();
    let original_path = root.path().join("original.json");
    let candidate_path = root.path().join("candidate.json");
    let original = serde_json::json!({
        "mixed-port": 2080,
        "tun": {"enable": false},
        "dns": {"direct-nameserver": ["udp://192.0.2.53:53"]},
        "proxy-groups": [{"name": "Pingu Proxy", "type": "select", "default-selected": "A"}]
    });
    let candidate = serde_json::json!({
        "tun": {"enable": false},
        "dns": {"direct-nameserver": ["udp://198.51.100.7:53"]}
    });
    std::fs::write(&original_path, serde_json::to_vec_pretty(&original).unwrap()).unwrap();
    std::fs::write(&candidate_path, serde_json::to_vec_pretty(&candidate).unwrap()).unwrap();

    let mut mock = payload_mock();
    let state = ProxyState::new(
        MihomoProcess::new(),
        Arc::new(RecordingSystemProxy::default()),
        2080,
    );
    let previous = RuntimeSnapshot {
        listen_port: Some(2080),
        clash_api_port: Some(mock.port),
        config_path: Some(original_path.clone()),
        generation: 5,
        fake_ip_continuity: true,
        tun_dns_upstreams: Some(vec!["udp://192.0.2.53:53".to_owned()]),
        ..RuntimeSnapshot::default()
    };
    *state.runtime.lock().unwrap() = previous.clone();
    let mut runtime = RuntimeLaunch {
        config_path: candidate_path,
        owned_runtime_dir: None,
        node_id: "__chain__".into(),
        node_name: "chain".into(),
        node_address: String::new(),
        node_port: 0,
        group_id: "g".into(),
        group_name: "G".into(),
        clash_api_port: 9091,
        listen_port: 2081,
        tun_dns_upstreams: Some(vec!["udp://198.51.100.7:53".to_owned()]),
        fake_ip_continuity: true,
    };

    // Simulate a broken/slow remote proxy exit during a network DNS switch:
    // DNS reload must still commit the new local upstreams instead of rolling
    // back to the previous network's unreachable DNS.
    reload_runtime_in_place_with(
        &state,
        &mut runtime,
        &previous,
        ReloadOrigin::DnsWatch,
        |_| Err("Failed to verify proxy egress: tls connection init".into()),
    )
    .unwrap();

    drop(mock.join.take().unwrap().join());
    let snapshot = state.runtime_snapshot().unwrap();
    assert_eq!(
        snapshot.tun_dns_upstreams,
        Some(vec!["udp://198.51.100.7:53".to_owned()])
    );
    let on_disk: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&original_path).unwrap()).unwrap();
    assert_eq!(
        on_disk["dns"]["direct-nameserver"],
        serde_json::json!(["udp://198.51.100.7:53"])
    );
}

