//! A launchd network helper authorized at installation. Each connection owns
//! one core and a session-scoped DNS override, both removed on app disconnect.
use serde_json::{json, Value};
use std::time::Duration;

#[cfg(target_os = "macos")]
mod dns;
#[cfg(target_os = "macos")]
mod helper;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkMode {
    #[default]
    System,
    Tun,
}

pub fn configure(mode: NetworkMode, value: &mut Value) -> Result<(), String> {
    if mode == NetworkMode::Tun {
        // Mihomo discards the IPv6 TUN address when its global switch is off.
        value["ipv6"] = json!(true);
        value["tun"] = json!({
            "enable": true, "stack": "mixed", "auto-route": true,
            "auto-detect-interface": true, "strict-route": true, "mtu": 1500,
            "dns-hijack": ["any:53", "tcp://any:53"],
            "inet6-address": ["fdfe:dcba:9876::1/126"]
        });
        #[cfg(target_os = "macos")]
        dns::configure(value)?;
    }
    Ok(())
}

pub fn enabled(path: &str) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .is_some_and(|v| v["tun"]["enable"] == true)
}

pub fn verify_interface(port: u16) -> Result<(), String> {
    verify_interface_with(port, Duration::from_secs(12), interface_device_exists)
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn if_nametoindex(name: *const std::ffi::c_char) -> u32;
}

#[cfg(target_os = "macos")]
pub(crate) fn interface_device_exists(device: &str) -> bool {
    let Ok(name) = std::ffi::CString::new(device) else {
        return false;
    };
    unsafe { if_nametoindex(name.as_ptr()) != 0 }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn interface_device_exists(_device: &str) -> bool {
    true
}

/// Same readiness check with an injectable presence probe so tests do not
/// depend on a host `utun` device. `timeout` bounds the `/configs` request;
/// startup retries pass the remaining deadline budget.
pub fn verify_interface_with(
    port: u16,
    timeout: Duration,
    iface_exists: impl Fn(&str) -> bool,
) -> Result<(), String> {
    let value = crate::mihomo::controller::request_with_timeout(
        port,
        "GET",
        "/configs",
        None,
        timeout,
    )?;
    let device = value["tun"]["device"].as_str().unwrap_or("");
    if value["tun"]["enable"] != true || !device.starts_with("utun") {
        return Err("Mihomo did not enable its TUN interface. Check the core logs.".into());
    }
    if !iface_exists(device) {
        return Err("The configured TUN interface is missing from macOS.".into());
    }
    Ok(())
}

/// Current system DNS upstreams for the stable-change watcher.
pub fn system_upstreams() -> Result<Vec<String>, String> {
    #[cfg(target_os = "macos")]
    {
        dns::system_upstreams()
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err("TUN DNS monitoring is supported on macOS only.".into())
    }
}

/// Upstreams baked into the config generated on this thread.
pub fn take_generated_upstreams() -> Option<Vec<String>> {
    #[cfg(target_os = "macos")]
    {
        dns::take_generated_upstreams()
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use std::fs;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::path::{Component, Path, PathBuf};
    use std::process::{Child, Command, Stdio};
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc, Mutex,
    };
    use std::time::{Duration, Instant};

    unsafe extern "C" {
        fn geteuid() -> u32;
        fn getpeereid(socket: i32, uid: *mut u32, gid: *mut u32) -> i32;
        fn kill(pid: i32, signal: i32) -> i32;
        fn flock(fd: i32, operation: i32) -> i32;
    }

    // Darwin values for flock(2) and open(2); the crate does not depend on libc.
    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const O_NOFOLLOW: i32 = 0x0100;

    pub struct PrivilegedProcess {
        control: UnixStream,
        running: Arc<AtomicBool>,
        completed: mpsc::Receiver<Result<(), String>>,
        socket_dir: PathBuf,
        /// Store mode the root worker actually applied, from its `mihomo -v`
        /// probe. False for an old helper whose handshake omits the field.
        fake_ip_continuity: bool,
    }

    impl PrivilegedProcess {
        pub fn start(config: &str, log: impl Fn(String) + Send + 'static) -> Result<Self, String> {
            let dir = PathBuf::from(format!(
                "/private/tmp/pingu-tun-{}",
                uuid::Uuid::new_v4().simple()
            ));
            fs::create_dir(&dir).map_err(|e| e.to_string())?;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .map_err(|e| e.to_string())?;
            let socket = dir.join("control");
            let result = Self::launch(config, &socket, log);
            if result.is_err() {
                let _ = fs::remove_dir_all(&dir);
            }
            result
        }

        fn launch(
            config: &str,
            socket: &Path,
            log: impl Fn(String) + Send + 'static,
        ) -> Result<Self, String> {
            // The unprivileged app creates this endpoint. The root worker only
            // connects to it, never chowns or writes a user-controlled path.
            let listener = UnixListener::bind(socket).map_err(|e| e.to_string())?;
            fs::set_permissions(socket, fs::Permissions::from_mode(0o600))
                .map_err(|e| e.to_string())?;
            listener.set_nonblocking(true).map_err(|e| e.to_string())?;
            super::helper::ensure_installed()?;
            super::helper::start(config, socket)?;
            let started = Instant::now();
            let stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(_) if started.elapsed() < Duration::from_secs(10) => {
                        std::thread::sleep(Duration::from_millis(50))
                    }
                    Err(_) => return Err("The authorized TUN worker did not start.".into()),
                }
            };
            let mut uid = 1;
            let mut gid = 0;
            if unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 || uid != 0 {
                return Err("TUN worker did not have administrator authorization.".into());
            }
            let _ = fs::remove_file(socket);
            let (reader, fake_ip_continuity) = read_started(&stream)?;
            // Clear the handshake read timeout on the shared socket so the
            // long-lived log reader waits indefinitely for worker frames.
            set_read_timeout_tolerating_closed_peer(&stream, None)?;
            let running = Arc::new(AtomicBool::new(true));
            let live = running.clone();
            let (tx, completed) = mpsc::channel();
            std::thread::spawn(move || {
                let mut outcome = Err("TUN worker closed without confirming core shutdown.".into());
                for line in reader.lines().map_while(Result::ok) {
                    let Ok(event) = serde_json::from_str::<Value>(&line) else {
                        continue;
                    };
                    if event["event"] == "exited" {
                        outcome = if event["clean"] == true {
                            Ok(())
                        } else {
                            Err(
                                "TUN core stopped, but its private runtime could not be removed."
                                    .into(),
                            )
                        };
                        break;
                    }
                    if let Some(line) = event["line"].as_str() {
                        log(line.to_owned());
                    }
                }
                live.store(false, Ordering::SeqCst);
                let _ = tx.send(outcome);
            });
            Ok(Self {
                control: stream,
                running,
                completed,
                socket_dir: socket.parent().unwrap().to_owned(),
                fake_ip_continuity,
            })
        }

        /// Whether the worker enabled the persistent fake-IP store on the
        /// bundled core it actually spawned.
        pub fn fake_ip_continuity(&self) -> bool {
            self.fake_ip_continuity
        }

        pub fn is_running(&self) -> bool {
            self.running.load(Ordering::SeqCst)
        }

        pub fn stop(&mut self) -> Result<(), String> {
            let _ = self.control.write_all(b"stop\n");
            let result = self
                .completed
                .recv_timeout(Duration::from_secs(12))
                .map_err(|_| {
                    "TUN core shutdown could not be confirmed; its runtime was retained."
                        .to_string()
                })?;
            if result.is_ok() {
                let _ = fs::remove_dir_all(&self.socket_dir);
            }
            result
        }
    }

    impl Drop for PrivilegedProcess {
        fn drop(&mut self) {
            let _ = self.control.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Set the socket read deadline. Darwin returns EINVAL
    /// (`ErrorKind::InvalidInput`) from `SO_RCVTIMEO` once the peer has
    /// already closed the socket; the next read then returns 0 and the caller
    /// reports EOF, while buffered frames still drain. Treat that as success
    /// instead of turning it into a raw OS error.
    fn set_read_timeout_tolerating_closed_peer(
        stream: &UnixStream,
        timeout: Option<Duration>,
    ) -> Result<(), String> {
        if let Err(error) = stream.set_read_timeout(timeout) {
            if error.kind() != std::io::ErrorKind::InvalidInput {
                return Err(error.to_string());
            }
        }
        Ok(())
    }

    /// Build the handshake/log reader for an accepted worker stream. The
    /// `read_timeout` bounds the first handshake frame (10 s in production);
    /// tests inject a shorter duration.
    pub(super) fn control_reader(
        stream: &UnixStream,
        read_timeout: Duration,
    ) -> Result<BufReader<UnixStream>, String> {
        // Darwin accept() inherits O_NONBLOCK from the polling listener. The
        // handshake/log reader must wait for frames rather than treating a
        // momentarily empty socket as worker exit.
        stream.set_nonblocking(false).map_err(|e| e.to_string())?;
        // EINVAL after peer close is the EOF handshake case: the next read
        // returns 0 and read_started reports the closed message. Continue
        // without the deadline instead of turning it into a raw error.
        set_read_timeout_tolerating_closed_peer(stream, Some(read_timeout))?;
        Ok(BufReader::new(
            stream.try_clone().map_err(|e| e.to_string())?,
        ))
    }

    /// Read and validate the worker's first frame after the peer-uid check
    /// (which stays in [`PrivilegedProcess::launch`]). Returns the buffered
    /// reader and the continuity bit from the `started` handshake. A worker
    /// built before the field omits it, so the bit defaults to false.
    pub(super) fn read_started(
        stream: &UnixStream,
    ) -> Result<(BufReader<UnixStream>, bool), String> {
        read_started_with_timeout(stream, Duration::from_secs(10))
    }

    /// [`read_started`] with an injectable handshake read timeout.
    pub(super) fn read_started_with_timeout(
        stream: &UnixStream,
        read_timeout: Duration,
    ) -> Result<(BufReader<UnixStream>, bool), String> {
        let mut reader = control_reader(stream, read_timeout)?;
        let mut first = String::new();
        match reader.read_line(&mut first) {
            Ok(0) => return Err("TUN worker closed before acknowledging startup".into()),
            Ok(_) => {}
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Err("TUN worker handshake timed out".into());
            }
            Err(error) => return Err(format!("TUN worker handshake failed: {error}")),
        }
        let event: Value = serde_json::from_str(&first)
            .map_err(|_| "TUN worker did not acknowledge startup")?;
        if event["event"] != "started" {
            return Err(event["error"]
                .as_str()
                .unwrap_or("The TUN worker could not launch the bundled core.")
                .to_owned());
        }
        let fake_ip_continuity = handshake_fake_ip_continuity(&event);
        Ok((reader, fake_ip_continuity))
    }

    struct RootRuntime(PathBuf);
    impl Drop for RootRuntime {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    pub(super) fn validate_config(value: &Value) -> Result<(), String> {
        // The installed client is callable by its owning user, so the helper
        // must enforce the narrow network-only contract itself. Never accept
        // additional listeners, UI paths, scripts or other root side effects.
        const ALLOWED: &[&str] = &[
            "mixed-port",
            "allow-lan",
            "bind-address",
            "mode",
            "log-level",
            "ipv6",
            "external-controller",
            "secret",
            "profile",
            "find-process-mode",
            "dns",
            "proxies",
            "proxy-groups",
            "proxy-providers",
            "rule-providers",
            "rules",
            "tun",
            "pingu-vps-egress",
        ];
        if value
            .as_object()
            .is_none_or(|fields| fields.keys().any(|key| !ALLOWED.contains(&key.as_str())))
        {
            return Err("Unsupported field in privileged network configuration".into());
        }
        const TUN_FIELDS: &[&str] = &[
            "enable",
            "stack",
            "auto-route",
            "auto-detect-interface",
            "strict-route",
            "mtu",
            "dns-hijack",
            "inet6-address",
        ];
        if value["tun"]
            .as_object()
            .is_none_or(|fields| fields.keys().any(|key| !TUN_FIELDS.contains(&key.as_str())))
        {
            return Err("Unsupported privileged TUN option".into());
        }
        if value["tun"]["enable"] != true
            || value["allow-lan"] != false
            || value["bind-address"] != "127.0.0.1"
            || !value["external-controller"]
                .as_str()
                .is_some_and(|v| v.starts_with("127.0.0.1:"))
            || value["secret"].as_str().is_none_or(|v| v.len() < 16)
        {
            return Err("TUN requires Pingu's private generated configuration".into());
        }
        for key in ["proxy-providers", "rule-providers"] {
            for provider in value[key].as_object().into_iter().flat_map(|v| v.values()) {
                if let Some(path) = provider["path"].as_str() {
                    if Path::new(path).is_absolute()
                        || Path::new(path)
                            .components()
                            .any(|p| !matches!(p, Component::Normal(_)))
                    {
                        return Err(
                            "Provider cache paths must stay in the runtime directory".into()
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn event(writer: &Arc<Mutex<UnixStream>>, value: Value) {
        if let Ok(mut stream) = writer.lock() {
            let _ = writeln!(stream, "{value}");
        }
    }

    /// Root-only stable home for the persistent fake-IP cache shared across
    /// reconnects. The directory itself never lives under the per-connect
    /// `/private/var/run/pingu-tun-<uuid>` runtime that is deleted on exit.
    const STABLE_CACHE_DIR: &str = "/private/var/db/com.pingu.network";

    /// Validate an existing stable cache directory or create it root-only.
    ///
    /// Pure path checks so the rejection branches are unit-testable on temp
    /// directories without root. The caller is the root worker; a newly
    /// created directory is therefore owned by uid 0.
    pub(super) fn ensure_stable_cache_dir(path: &Path) -> Result<(), String> {
        match fs::symlink_metadata(path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    return Err("Stable cache directory must not be a symlink".into());
                }
                if !meta.is_dir() {
                    return Err("Stable cache path is not a directory".into());
                }
                let mode = meta.mode();
                if mode & 0o022 != 0 {
                    return Err("Stable cache directory is group- or world-writable".into());
                }
                if meta.uid() != 0 {
                    return Err("Stable cache directory is not owned by root".into());
                }
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                fs::create_dir(path).map_err(|e| e.to_string())?;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        }
    }

    /// Point the per-connect runtime's `cache.db` at the stable cache file.
    /// The runtime directory is a fresh UUID directory, so the link cannot
    /// already exist. `remove_dir_all` on exit unlinks the symlink itself and
    /// never follows it into the stable cache.
    pub(super) fn link_stable_cache(
        root_runtime: &Path,
        stable_dir: &Path,
    ) -> Result<PathBuf, String> {
        let link = root_runtime.join("cache.db");
        let target = stable_dir.join("cache.db");
        std::os::unix::fs::symlink(&target, &link).map_err(|e| e.to_string())?;
        Ok(link)
    }

    /// Probe whether the stable `cache.db` is free for a new core. Creates the
    /// file root-only with `O_NOFOLLOW` (a symlink at the path is refused) and
    /// takes a non-blocking exclusive flock, releasing it on close. A
    /// previous root core still shutting down keeps bbolt's flock for up to
    /// its 1 s open timeout; on timeout bbolt runs with `DB == nil` and drops
    /// every fake-IP write, so handing it the symlink would break mappings.
    /// Any open/lock failure reports busy so the caller falls back to a
    /// per-connect cache instead.
    pub(super) fn stable_cache_is_free(cache_path: &Path) -> bool {
        let Ok(file) = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(cache_path)
        else {
            return false;
        };
        let free = unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } == 0;
        // Dropping the file closes the fd and releases the probe lock.
        drop(file);
        free
    }

    fn stable_cache_dir() -> &'static Path {
        Path::new(STABLE_CACHE_DIR)
    }

    /// Read the worker-reported continuity bit from the `started` handshake.
    /// A helper built before this field existed omits it; that means the store
    /// was not enabled and the app must treat the core as non-continuous.
    pub(super) fn handshake_fake_ip_continuity(event: &Value) -> bool {
        event
            .get("fake_ip_continuity")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    }

    /// Pure worker decision from the bundled core's `-v` output: the
    /// persistent `store-fake-ip` setting and its stable cache are enabled
    /// together only for the route2+ continuity build. Every other core keeps
    /// the generated `store-fake-ip: false` payload and uses a per-connect
    /// memory pool.
    pub(super) fn fake_ip_store_decision(version_output: &str) -> bool {
        crate::mihomo::controller::fake_ip_continuity_from_version(version_output)
    }

    /// Run the sibling core's `-v` with a cleared environment and a bounded
    /// wait. The binary is the exact path later spawned with `-f`. Any spawn
    /// failure, timeout or non-zero exit yields an empty string so the caller
    /// falls back to the memory store rather than guessing capability.
    fn bundled_core_version(binary: &Path) -> String {
        let Ok(mut child) = Command::new(binary)
            .arg("-v")
            .env_clear()
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .env("HOME", "/tmp")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            return String::new();
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => {
                    let mut output = String::new();
                    if let Some(mut stdout) = child.stdout.take() {
                        let _ = stdout.read_to_string(&mut output);
                    }
                    return output;
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                // Timed out or wait error: terminate and report no version.
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return String::new();
                }
            }
        }
    }

    struct Core(Child);
    impl Core {
        fn terminate(&mut self) -> Result<(), String> {
            if self.0.try_wait().map_err(|e| e.to_string())?.is_some() {
                return Ok(());
            }
            unsafe {
                kill(self.0.id() as i32, 15);
            }
            let deadline = Instant::now() + Duration::from_secs(7);
            while Instant::now() < deadline {
                if self.0.try_wait().map_err(|e| e.to_string())?.is_some() {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            self.0.kill().map_err(|e| e.to_string())?;
            self.0.wait().map_err(|e| e.to_string())?;
            Ok(())
        }
    }
    impl Drop for Core {
        fn drop(&mut self) {
            let _ = self.terminate();
        }
    }

    pub(super) fn worker(config: &Path, socket: &Path, owner: u32) -> Result<(), String> {
        if unsafe { geteuid() } != 0 {
            return Err("TUN worker requires administrator authorization".into());
        }
        let runtime = config.parent().ok_or("Missing runtime directory")?;
        let socket_dir = socket.parent().ok_or("Missing control directory")?;
        let meta = fs::symlink_metadata(runtime).map_err(|e| e.to_string())?;
        let control_meta = fs::symlink_metadata(socket_dir).map_err(|e| e.to_string())?;
        if meta.file_type().is_symlink()
            || control_meta.file_type().is_symlink()
            || meta.uid() == 0
            || meta.uid() != owner
            || meta.uid() != control_meta.uid()
            || meta.mode() & 0o077 != 0
            || control_meta.mode() & 0o077 != 0
            || !runtime
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("runtime-"))
            || config.file_name().is_none_or(|n| n != "config.json")
        {
            return Err("Untrusted TUN runtime ownership".into());
        }
        // Check the opened inode before reading, not a path subsequently
        // reopened as root. The core later receives a root-owned snapshot.
        let source = fs::File::open(config).map_err(|e| e.to_string())?;
        let file = source.metadata().map_err(|e| e.to_string())?;
        if !file.is_file()
            || file.uid() != meta.uid()
            || file.mode() & 0o077 != 0
            || file.len() > 4 * 1024 * 1024
        {
            return Err("Untrusted TUN configuration file".into());
        }
        let mut payload = Vec::new();
        source
            .take(4 * 1024 * 1024 + 1)
            .read_to_end(&mut payload)
            .map_err(|e| e.to_string())?;
        let mut value: Value = serde_json::from_slice(&payload).map_err(|e| e.to_string())?;
        validate_config(&value)?;
        let dns_port = super::dns::prepare(&mut value)?;
        // Probe the exact bundled core we are about to spawn. Only the
        // route2+ continuity build may take the persistent store: on the
        // pinned core a persistent pool is flushed by every PUT /configs.
        let binary = std::env::current_exe()
            .map_err(|e| e.to_string())?
            .parent()
            .ok_or("Missing bundle")?
            .join("mihomo");
        let store_fake_ip = fake_ip_store_decision(&bundled_core_version(&binary));
        if store_fake_ip {
            // Only the root helper owns the stable cache below, so enable the
            // persistent fake-IP store exclusively in this root payload.
            if !value["profile"].is_object() {
                value["profile"] = json!({});
            }
            value["profile"]["store-fake-ip"] = json!(true);
        }
        let payload = serde_json::to_vec(&value).map_err(|e| e.to_string())?;
        let stream = UnixStream::connect(socket).map_err(|e| e.to_string())?;
        let mut uid = 0;
        let mut gid = 0;
        if unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 || uid != meta.uid() {
            return Err("TUN control socket belongs to another user".into());
        }
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        let writer = Arc::new(Mutex::new(stream.try_clone().map_err(|e| e.to_string())?));
        let root_path = PathBuf::from(format!(
            "/private/var/run/pingu-tun-{}",
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir(&root_path).map_err(|e| e.to_string())?;
        let root = RootRuntime(root_path);
        fs::set_permissions(&root.0, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        // Stable, root-owned fake-IP cache shared across reconnects; the
        // per-connect runtime only carries a symlink into it. This exists
        // only for a continuity-capable core, which is the same condition
        // that enabled store-fake-ip above. When a previous core still holds
        // the cache flock, skip the link so this core creates its own
        // cache.db in the fresh runtime dir instead of opening a locked stable
        // file (bbolt would run with a nil DB and drop writes).
        let mut stable_cache_busy = false;
        if store_fake_ip {
            ensure_stable_cache_dir(stable_cache_dir())?;
            let stable_cache = stable_cache_dir().join("cache.db");
            stable_cache_busy = !stable_cache_is_free(&stable_cache);
            if !stable_cache_busy {
                link_stable_cache(&root.0, stable_cache_dir())?;
            }
        }
        let root_config = root.0.join("config.json");
        crate::mihomo::private_write(&root_config, &payload)?;
        let mut child = Core(
            Command::new(&binary)
                .args(["-f"])
                .arg(&root_config)
                .arg("-d")
                .arg(&root.0)
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", &root.0)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| e.to_string())?,
        );
        let dns_session = match super::dns::Session::start(dns_port) {
            Ok(session) => session,
            Err(error) => {
                event(&writer, json!({"event":"failed", "error":error}));
                return Err(error);
            }
        };
        event(
            &writer,
            json!({"event":"started","fake_ip_continuity":store_fake_ip}),
        );
        if stable_cache_busy {
            // Sent after the handshake frame so the app's startup read still
            // sees `started` first; the reader forwards `line` to core logs.
            event(
                &writer,
                json!({"line":"Stable fake-IP cache is busy; using a per-connect cache"}),
            );
        }
        let outputs: Vec<Box<dyn std::io::Read + Send>> = vec![
            Box::new(child.0.stdout.take().unwrap()),
            Box::new(child.0.stderr.take().unwrap()),
        ];
        let mut readers = Vec::new();
        for output in outputs {
            let writer = writer.clone();
            readers.push(std::thread::spawn(move || {
                for line in BufReader::new(output).lines().map_while(Result::ok) {
                    event(&writer, json!({"line":line}));
                }
            }));
        }
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut line = String::new();
            // EOF (app crash/exit) has the same meaning as an explicit stop.
            let _ = BufReader::new(stream).read_line(&mut line);
            let _ = tx.send(());
        });
        loop {
            if rx.recv_timeout(Duration::from_millis(100)).is_ok()
                || super::helper::shutting_down()
                || child.0.try_wait().map_err(|e| e.to_string())?.is_some()
            {
                break;
            }
        }
        // Release only our DNS session before closing its resolver.
        drop(dns_session);
        let stopped = child.terminate();
        for reader in readers {
            let _ = reader.join();
        }
        let restored = fs::remove_dir_all(&root.0).map_err(|e| e.to_string());
        event(
            &writer,
            json!({"event":"exited", "clean":stopped.is_ok() && restored.is_ok()}),
        );
        stopped.and(restored)
    }
}

#[cfg(target_os = "macos")]
pub use macos::PrivilegedProcess;

/// Handle this before initializing Tauri, plugins, configuration or the UI.
pub fn worker_entry() -> Option<i32> {
    let args: Vec<_> = std::env::args_os().collect();
    let mode = args.get(1).and_then(|v| v.to_str());
    if !matches!(
        mode,
        Some("--pingu-network-helper" | "--pingu-network-client" | "--update-network-helper")
    ) {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let result = match mode {
            // Explicit maintenance action; normal launches keep reusing the
            // installed helper and never prompt merely because the UI changed.
            Some("--update-network-helper") if args.len() == 2 => helper::install(),
            Some("--pingu-network-helper") if args.len() == 2 => helper::run(),
            Some("--pingu-network-client") => helper::client(&args[2..]),
            _ => Err("Invalid network component arguments".into()),
        };
        return Some(match result {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("{error}");
                1
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    Some(1)
}

#[cfg(test)]
mod tests;
