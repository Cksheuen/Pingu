use super::*;

#[cfg(target_os = "macos")]
#[test]
fn nonblocking_accepted_control_waits_for_later_worker_frames() {
    use std::io::{BufRead, Write};
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    let (stream, mut worker) = UnixStream::pair().unwrap();
    stream.set_nonblocking(true).unwrap();
    let mut reader = macos::control_reader(&stream, Duration::from_secs(10)).unwrap();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(30));
        worker.write_all(b"started\n").unwrap();
        std::thread::sleep(Duration::from_millis(30));
        worker.write_all(b"later core log\n").unwrap();
    });
    let mut first = String::new();
    reader.read_line(&mut first).unwrap();
    assert_eq!(first, "started\n");
    stream.set_read_timeout(None).unwrap();
    let mut next = String::new();
    reader.read_line(&mut next).unwrap();
    assert_eq!(next, "later core log\n");
    sender.join().unwrap();
}

#[cfg(target_os = "macos")]
#[test]
fn started_handshake_defaults_continuity_false_and_reader_keeps_later_frames() {
    use std::io::{BufRead, Write};
    use std::os::unix::net::UnixStream;
    let (stream, mut worker) = UnixStream::pair().unwrap();
    // An old worker sends `started` without the continuity field, followed by
    // log frames on the same connection.
    worker
        .write_all(b"{\"event\":\"started\"}\n{\"line\":\"x\"}\n")
        .unwrap();
    let (mut reader, continuity) = macos::read_started(&stream).unwrap();
    assert!(!continuity);
    let mut next = String::new();
    reader.read_line(&mut next).unwrap();
    assert_eq!(next, "{\"line\":\"x\"}\n");
}

#[cfg(target_os = "macos")]
#[test]
fn started_handshake_reads_continuity_bit_from_new_worker() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let (stream, mut worker) = UnixStream::pair().unwrap();
    worker
        .write_all(b"{\"event\":\"started\",\"fake_ip_continuity\":true}\n")
        .unwrap();
    let (_, continuity) = macos::read_started(&stream).unwrap();
    assert!(continuity);
}

#[cfg(target_os = "macos")]
#[test]
fn started_handshake_error_frame_returns_the_worker_error() {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    let (stream, mut worker) = UnixStream::pair().unwrap();
    worker
        .write_all(b"{\"event\":\"error\",\"error\":\"boom\"}\n")
        .unwrap();
    let error = macos::read_started(&stream).unwrap_err();
    assert_eq!(error, "boom");
}

#[cfg(target_os = "macos")]
#[test]
fn started_handshake_eof_without_frame_reports_closed() {
    use std::os::unix::net::UnixStream;
    let (stream, worker) = UnixStream::pair().unwrap();
    drop(worker);
    let error = macos::read_started(&stream).unwrap_err();
    assert_eq!(error, "TUN worker closed before acknowledging startup");
}

#[cfg(target_os = "macos")]
#[test]
fn started_handshake_silent_peer_reports_timeout_with_injected_deadline() {
    use std::os::unix::net::UnixStream;
    use std::time::Duration;
    let (stream, _worker) = UnixStream::pair().unwrap();
    let error = macos::read_started_with_timeout(&stream, Duration::from_millis(150)).unwrap_err();
    assert_eq!(error, "TUN worker handshake timed out");
}

#[cfg(target_os = "macos")]
#[test]
fn privileged_config_refuses_cache_escape_and_public_control() {
    let base = json!({"tun":{"enable":true}, "allow-lan":false, "bind-address":"127.0.0.1", "external-controller":"127.0.0.1:9090", "secret":"test-private-secret", "proxy-providers":{"a":{"path":"providers/a.yaml"}}});
    assert!(macos::validate_config(&base).is_ok());
    for path in [
        "../../elsewhere",
        "/etc/elsewhere",
        "providers/../elsewhere",
    ] {
        let mut value = base.clone();
        value["proxy-providers"]["a"]["path"] = json!(path);
        assert!(macos::validate_config(&value).is_err());
    }
    let mut value = base.clone();
    value["external-controller"] = json!("0.0.0.0:9090");
    assert!(macos::validate_config(&value).is_err());
    let mut value = base;
    value["external-ui"] = json!("/tmp/ui");
    assert!(macos::validate_config(&value).is_err());
}

#[test]
fn legacy_settings_remain_system_proxy_and_tun_choice_round_trips() {
    let config = crate::storage::app_config::AppConfig::default_config();
    let mut value = serde_json::to_value(&config).unwrap();
    value.as_object_mut().unwrap().remove("network_mode");
    let mut restored: crate::storage::app_config::AppConfig =
        serde_json::from_value(value).unwrap();
    assert_eq!(restored.network_mode, NetworkMode::System);
    restored.network_mode = NetworkMode::Tun;
    let restored: crate::storage::app_config::AppConfig =
        serde_json::from_slice(&serde_json::to_vec(&restored).unwrap()).unwrap();
    assert_eq!(restored.network_mode, NetworkMode::Tun);
}

#[cfg(target_os = "macos")]
#[test]
fn started_handshake_reports_continuity_and_missing_field_defaults_false() {
    assert!(macos::handshake_fake_ip_continuity(&json!({
        "event": "started",
        "fake_ip_continuity": true
    })));
    assert!(!macos::handshake_fake_ip_continuity(&json!({
        "event": "started",
        "fake_ip_continuity": false
    })));
    // An older helper's handshake has no field: the store was not enabled.
    assert!(!macos::handshake_fake_ip_continuity(&json!({
        "event": "started"
    })));
    assert!(!macos::handshake_fake_ip_continuity(&json!({
        "event": "started",
        "fake_ip_continuity": "yes"
    })));
}

#[cfg(target_os = "macos")]
#[test]
fn worker_store_decision_pairs_store_and_stable_cache_with_route2() {
    // Real `mihomo -v` shape: the marker is embedded in the version line.
    // The single continuity bit drives both the store override and the
    // stable cache link.
    let patched = "Mihomo Meta v1.19.31-pingu-route2 darwin arm64 with go1.24";
    assert!(macos::fake_ip_store_decision(patched));
    assert!(!macos::fake_ip_store_decision("v1.19.31-pingu-route1"));
    assert!(!macos::fake_ip_store_decision("Mihomo Meta v1.19.31"));
    // A failed/timed-out probe yields an empty string: memory pool only.
    assert!(!macos::fake_ip_store_decision(""));
}

#[cfg(target_os = "macos")]
mod stable_cache {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!(
            "pingu-stable-cache-{label}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn rejects_symlink_non_directory_and_group_or_world_writable() {
        let root = temp_dir("reject");

        // A symlink at the stable path is refused even though it points at a dir.
        let target = root.join("target-dir");
        std::fs::create_dir(&target).unwrap();
        let link = root.join("stable-link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let error = crate::system::tun::macos::ensure_stable_cache_dir(&link).unwrap_err();
        assert!(error.contains("symlink"), "got: {error}");

        // A regular file is not a directory.
        let file = root.join("a-file");
        std::fs::write(&file, b"x").unwrap();
        let error = crate::system::tun::macos::ensure_stable_cache_dir(&file).unwrap_err();
        assert!(error.contains("not a directory"), "got: {error}");

        // Group/world write bits are refused before ownership is considered.
        let writable = root.join("writable");
        std::fs::create_dir(&writable).unwrap();
        std::fs::set_permissions(&writable, std::fs::Permissions::from_mode(0o777)).unwrap();
        let error = crate::system::tun::macos::ensure_stable_cache_dir(&writable).unwrap_err();
        assert!(error.contains("writable"), "got: {error}");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_directory_owned_by_a_non_root_user() {
        let root = temp_dir("owner");
        let dir = root.join("stable");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        let owner = std::fs::symlink_metadata(&dir).unwrap().uid();

        let result = crate::system::tun::macos::ensure_stable_cache_dir(&dir);
        if owner == 0 {
            // The test is running as root: ownership cannot be rejected here.
            assert!(result.is_ok());
        } else {
            let error = result.unwrap_err();
            assert!(error.contains("not owned by root"), "got: {error}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_dir_is_created_root_only_and_cache_db_is_symlinked_into_it() {
        let root = temp_dir("happy");
        let stable = root.join("com.pingu.network");
        let runtime = root.join("runtime-abc");
        std::fs::create_dir(&runtime).unwrap();

        crate::system::tun::macos::ensure_stable_cache_dir(&stable).unwrap();
        let meta = std::fs::symlink_metadata(&stable).unwrap();
        assert!(meta.is_dir());
        assert_eq!(meta.mode() & 0o777, 0o700);

        let link = crate::system::tun::macos::link_stable_cache(&runtime, &stable).unwrap();
        assert_eq!(link, runtime.join("cache.db"));
        let link_meta = std::fs::symlink_metadata(&link).unwrap();
        assert!(link_meta.file_type().is_symlink());
        assert_eq!(std::fs::read_link(&link).unwrap(), stable.join("cache.db"));

        // The symlink lives inside the per-connect runtime and points at the
        // shared stable file, never the reverse.
        assert!(link.starts_with(&runtime));
        assert!(std::fs::read_link(&link).unwrap().starts_with(&stable));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cache_is_free_until_another_fd_holds_an_exclusive_flock() {
        use std::os::fd::AsRawFd;
        unsafe extern "C" {
            fn flock(fd: i32, operation: i32) -> i32;
        }
        const LOCK_EX: i32 = 2;

        let root = temp_dir("flock");
        let cache = root.join("cache.db");

        // A missing file is created root-style (0600) and the probe lock is
        // released again when the helper's fd closes.
        assert!(crate::system::tun::macos::stable_cache_is_free(&cache));
        let mode = std::fs::symlink_metadata(&cache).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(crate::system::tun::macos::stable_cache_is_free(&cache));

        // Another open description holding an exclusive lock makes the
        // non-blocking probe report busy, mirroring a core still shutting down.
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&cache)
            .unwrap();
        assert_eq!(unsafe { flock(holder.as_raw_fd(), LOCK_EX) }, 0);
        assert!(!crate::system::tun::macos::stable_cache_is_free(&cache));

        drop(holder);
        assert!(crate::system::tun::macos::stable_cache_is_free(&cache));

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(target_os = "macos")]
#[test]
fn different_injected_dns_upstreams_leave_the_tun_section_byte_identical() {
    let tun = json!({
        "enable": true,
        "stack": "system",
        "auto-route": true,
        "auto-detect-interface": true,
        "strict-route": false,
        "mtu": 1500,
        "dns-hijack": ["any:53"],
        "inet6-address": "fdfe:dcba:9876::1/64"
    });
    let mut first = json!({
        "tun": tun,
        "dns": {"direct-nameserver": ["system"]}
    });
    let mut second = first.clone();

    crate::system::tun::dns::configure_with_servers(
        &mut first,
        &["udp://192.0.2.53:53".to_owned(), "udp://198.51.100.53:53".to_owned()],
    );
    crate::system::tun::dns::configure_with_servers(
        &mut second,
        &["udp://203.0.113.7:53".to_owned()],
    );

    let tun_first = serde_json::to_vec(&first["tun"]).unwrap();
    let tun_second = serde_json::to_vec(&second["tun"]).unwrap();
    assert_eq!(tun_first, tun_second);
    assert_eq!(first["tun"], second["tun"]);
    // The DNS sections really did diverge, so the equality assertion is meaningful.
    assert_ne!(
        first["dns"]["direct-nameserver"],
        second["dns"]["direct-nameserver"]
    );
}
