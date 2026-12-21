//! Only the installing user's immutable, installed client may ask this helper
//! to start a core. GUI signatures are deliberately outside this trust boundary. Executables and launchd metadata are copied into root-owned
//! locations at installation; requests never contain an executable or command.
use core_foundation::{
    base::{CFType, CFTypeRef, TCFType},
    dictionary::CFDictionary,
    number::CFNumber,
};
use serde_json::{json, Value};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    os::{
        fd::AsRawFd,
        unix::{
            fs::{MetadataExt, PermissionsExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    process::{Command, Output, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    thread::JoinHandle,
    time::{Duration, Instant},
};

const LABEL: &str = "com.pingu.network";
const ROOT: &str = "/Library/PrivilegedHelperTools/com.pingu.network";
const SOCKET: &str = "/private/var/run/pingu-network/control.sock";
const BRIDGE: &str =
    "/Library/PrivilegedHelperTools/com.pingu.network/Pingu.app/Contents/MacOS/pingu";
const PROTOCOL: &str = "/Library/PrivilegedHelperTools/com.pingu.network/client-protocol";
const PLIST: &str = "/Library/LaunchDaemons/com.pingu.network.plist";
/// The bridge's own socket I/O is bounded at 4 s per way; 15 s covers its
/// start/handshake plus scheduling without letting a wedged bridge freeze the
/// connect (and the privileged mutex) indefinitely.
const BRIDGE_TIMEOUT: Duration = Duration::from_secs(15);
static STOP: AtomicBool = AtomicBool::new(false);
static BUSY: AtomicBool = AtomicBool::new(false);
unsafe extern "C" {
    fn geteuid() -> u32;
    fn getpeereid(fd: i32, uid: *mut u32, gid: *mut u32) -> i32;
    fn getsockopt(fd: i32, level: i32, name: i32, value: *mut i32, len: *mut u32) -> i32;
    fn chown(path: *const i8, uid: u32, gid: u32) -> i32;
    fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
}
#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    static kSecGuestAttributePid: CFTypeRef;
    fn SecCodeCopySelf(flags: u32, code: *mut CFTypeRef) -> i32;
    fn SecCodeCopyDesignatedRequirement(
        code: CFTypeRef,
        flags: u32,
        requirement: *mut CFTypeRef,
    ) -> i32;
    fn SecCodeCopyGuestWithAttributes(
        host: CFTypeRef,
        attributes: CFTypeRef,
        flags: u32,
        code: *mut CFTypeRef,
    ) -> i32;
    fn SecCodeCheckValidity(code: CFTypeRef, flags: u32, requirement: CFTypeRef) -> i32;
}
fn cf_result(code: i32, value: CFTypeRef) -> Result<CFType, String> {
    if code != 0 || value.is_null() {
        return Err(format!(
            "Network helper code identity check failed ({code})"
        ));
    }
    Ok(unsafe { CFType::wrap_under_create_rule(value) })
}
fn own_requirement() -> Result<CFType, String> {
    let mut value = std::ptr::null();
    let code = unsafe { SecCodeCopySelf(0, &mut value) };
    let own = cf_result(code, value)?;
    let code = unsafe { SecCodeCopyDesignatedRequirement(own.as_CFTypeRef(), 0, &mut value) };
    cf_result(code, value)
}
fn authorize(stream: &UnixStream, owner: u32, requirement: &CFType) -> Result<(), String> {
    let (mut uid, mut gid, mut pid, mut len) = (0, 0, 0, 4);
    // SOL_LOCAL / LOCAL_PEERPID: PID is supplied by the kernel, not the client.
    if unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0
        || uid != owner
        || unsafe { getsockopt(stream.as_raw_fd(), 0, 2, &mut pid, &mut len) } != 0
        || pid <= 0
    {
        return Err("Network helper rejected the caller".into());
    }
    let key = unsafe { CFType::wrap_under_get_rule(kSecGuestAttributePid) };
    let attributes = CFDictionary::from_CFType_pairs(&[(key, CFNumber::from(pid).as_CFType())]);
    let mut value = std::ptr::null();
    let code = unsafe {
        SecCodeCopyGuestWithAttributes(std::ptr::null(), attributes.as_CFTypeRef(), 0, &mut value)
    };
    let peer = cf_result(code, value)?;
    if unsafe { SecCodeCheckValidity(peer.as_CFTypeRef(), 0, requirement.as_CFTypeRef()) } != 0 {
        return Err("Pingu network helper needs installation for this app version".into());
    }
    Ok(())
}
fn request(value: Value) -> Result<(), String> {
    let mut stream = UnixStream::connect(SOCKET).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(Duration::from_secs(4)))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(Duration::from_secs(4)))
        .map_err(|e| e.to_string())?;
    let (mut uid, mut gid) = (1, 0);
    if unsafe { getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) } != 0 || uid != 0 {
        return Err("Untrusted network helper endpoint".into());
    }
    writeln!(stream, "{value}").map_err(|e| e.to_string())?;
    let response = read_frame(&stream)?;
    if response["ok"] == true {
        Ok(())
    } else {
        Err(response["error"]
            .as_str()
            .unwrap_or("Network helper did not acknowledge the request")
            .to_string())
    }
}
fn read_frame(stream: &UnixStream) -> Result<Value, String> {
    let mut line = String::new();
    BufReader::new(stream.take(8193))
        .read_line(&mut line)
        .map_err(|e| e.to_string())?;
    if line.len() > 8192 || !line.ends_with('\n') {
        return Err("Invalid helper frame".into());
    }
    serde_json::from_str(&line).map_err(|_| "Invalid helper request".into())
}
fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}
fn installed_bridge() -> Result<bool, String> {
    let metadata = match fs::symlink_metadata(PROTOCOL) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(format!(
                "Cannot inspect the installed network helper: {error}"
            ))
        }
    };
    if !metadata.is_file()
        || metadata.uid() != 0
        || metadata.mode() & 0o022 != 0
        || metadata.len() > 16
    {
        return Err("Untrusted network helper installation metadata".into());
    }
    if fs::read_to_string(PROTOCOL)
        .map_err(|e| e.to_string())?
        .trim()
        != "1"
    {
        return Err("The installed network helper protocol is incompatible".into());
    }
    for path in [ROOT, BRIDGE] {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("Network helper installation is incomplete: {e}"))?;
        if meta.file_type().is_symlink() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
            return Err("Untrusted installed network client".into());
        }
    }
    Ok(true)
}
fn bridge_request(args: &[&std::ffi::OsStr]) -> Result<(), String> {
    // Map the raw client failure to the user-facing guidance; the install
    // readiness ping calls [`bridge_request_raw`] directly so its timeout
    // reports the underlying failure instead of this instruction.
    bridge_request_raw(args).map_err(|error| {
        // The socket node is created by the running helper. Its absence, or
        // the client's os error 2/61, means launchd never loaded the job or
        // its socket is stale; reinstalling is the only recovery.
        let socket_missing = matches!(
            fs::symlink_metadata(SOCKET),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        );
        unavailable_message(&error, socket_missing)
    })
}

/// Run the installed client once and return its raw failure text: the client's
/// trimmed stderr for a non-zero exit, or the spawn/timeout/response error.
/// Shared by [`bridge_request`] (which maps the text through
/// [`unavailable_message`]) and the install ping (which keeps it raw).
fn bridge_request_raw(args: &[&std::ffi::OsStr]) -> Result<(), String> {
    let action = args
        .first()
        .map(|arg| arg.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unknown".to_string());
    // This executable stays root-owned and stable across GUI updates. It runs
    // as the normal user and exposes only ping/start; it is NOT setuid.
    let mut command = Command::new(BRIDGE);
    command
        .arg("--pingu-network-client")
        .args(args)
        .env_clear()
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .stdin(Stdio::null());
    let output = match run_bounded(&mut command, BRIDGE_TIMEOUT) {
        Ok(output) => output,
        Err(BoundedCommandError::Spawn(error)) => {
            return Err(format!("Cannot run the installed network client: {error}"))
        }
        Err(BoundedCommandError::TimedOut) => {
            return Err(format!(
                "Network helper did not respond within {} s ({action})",
                BRIDGE_TIMEOUT.as_secs()
            ))
        }
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(stderr);
    }
    let response: Value =
        serde_json::from_slice(&output.stdout).map_err(|_| "Invalid network client response")?;
    if response["ok"] != true || response["protocol"] != 1 {
        return Err("Incompatible network client response".into());
    }
    Ok(())
}

/// Resolve a failed installed-client call to either an actionable
/// "not running" instruction or the raw client error. `socket_missing` is the
/// caller's `symlink_metadata(SOCKET)` NotFound observation.
fn unavailable_message(stderr: &str, socket_missing: bool) -> String {
    if socket_missing
        || stderr.contains("(os error 2)")
        || stderr.contains("(os error 61)")
    {
        let exe = std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|_| "/Applications/Pingu.app/Contents/MacOS/pingu".to_string());
        format!(
            "Pingu network helper is installed but not running. In Terminal run `{exe} --update-network-helper` (asks for your administrator password), then connect again."
        )
    } else {
        format!("Network helper is installed but unavailable: {stderr}")
    }
}

/// Why a bounded child run did not produce output.
#[derive(Debug)]
enum BoundedCommandError {
    Spawn(std::io::Error),
    /// The deadline elapsed; the child was killed and reaped.
    TimedOut,
}

/// Run `command` with piped stdout/stderr, draining both pipes on dedicated
/// reader threads (so a chatty child can never block on a full pipe buffer),
/// and wait at most `timeout`. On timeout the child is killed and reaped before
/// [`BoundedCommandError::TimedOut`] is returned. The `Command`/timeout split
/// lets tests drive the same wait with `/bin/sleep` and `/bin/echo`.
fn run_bounded(
    command: &mut Command,
    timeout: Duration,
) -> Result<Output, BoundedCommandError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn().map_err(BoundedCommandError::Spawn)?;
    let stdout_reader = child
        .stdout
        .take()
        .map(|pipe| std::thread::spawn(move || drain_to_vec(pipe)));
    let stderr_reader = child
        .stderr
        .take()
        .map(|pipe| std::thread::spawn(move || drain_to_vec(pipe)));

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                child.wait().map_err(BoundedCommandError::Spawn)?;
                // Reap the reader threads after the pipes close so no output
                // or thread is left behind on the timeout path.
                let _ = join_output_reader(stdout_reader);
                let _ = join_output_reader(stderr_reader);
                return Err(BoundedCommandError::TimedOut);
            }
            Err(error) => return Err(BoundedCommandError::Spawn(error)),
        }
    };
    Ok(Output {
        status,
        stdout: join_output_reader(stdout_reader),
        stderr: join_output_reader(stderr_reader),
    })
}

fn drain_to_vec<R: Read>(mut pipe: R) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = pipe.read_to_end(&mut buffer);
    buffer
}

fn join_output_reader(handle: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    handle.and_then(|handle| handle.join().ok()).unwrap_or_default()
}
pub(super) fn client(args: &[std::ffi::OsString]) -> Result<(), String> {
    let request_value = match args {
        [action] if action == "ping" => json!({"action":"ping"}),
        [action, config, socket] if action == "start" => {
            if !Path::new(config).is_absolute() || !Path::new(socket).is_absolute() {
                return Err("Network client requires absolute private runtime paths".into());
            }
            json!({"action":"start", "config":config.to_str().ok_or("Invalid config path")?, "socket":socket.to_str().ok_or("Invalid control path")?})
        }
        _ => return Err("Unsupported network client operation".into()),
    };
    request(request_value)?;
    println!("{}", json!({"ok":true,"protocol":1}));
    Ok(())
}
pub(super) fn ensure_installed() -> Result<(), String> {
    ensure_ready(
        installed_bridge()?,
        || bridge_request(&[std::ffi::OsStr::new("ping")]),
        install,
    )
}
fn ensure_ready(
    installed: bool,
    ping: impl FnOnce() -> Result<(), String>,
    install: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if installed {
        // An unavailable service is an operational error, not a reason to
        // reinstall or ask the user for authorization on every connection.
        return ping();
    }
    // `install` itself verifies the freshly loaded service answers, so there
    // is no second ping wait here.
    install()
}

/// Retry `ping` immediately and then every `interval` until it succeeds or
/// `deadline` passes. The deadline/interval are injected so tests exhaust the
/// budget (or succeed after a couple of failures) without sleeping long.
fn ping_until_ready(
    mut ping: impl FnMut() -> Result<(), String>,
    deadline: Instant,
    interval: Duration,
) -> Result<(), String> {
    let mut last_error = match ping() {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };
    while Instant::now() < deadline {
        std::thread::sleep(interval);
        match ping() {
            Ok(()) => return Ok(()),
            Err(error) => last_error = error,
        }
    }
    Err(format!(
        "Pingu network helper was installed and loaded but did not answer within 10 s. Last error: {last_error}. Run `sudo launchctl kickstart -k system/{LABEL}`, then connect again."
    ))
}

/// Poll interval for the launchd readiness loops.
const LAUNCHD_POLL_INTERVAL: &str = "0.5";
/// 30 s of polls at [`LAUNCHD_POLL_INTERVAL`]; plist ExitTimeOut is 15 s.
const LAUNCHD_STOP_POLLS: u32 = 60;
/// Shorter bounded wait after a failed bootstrap before the single retry.
const LAUNCHD_START_POLLS: u32 = 20;
/// After installation, wait up to 10 s for the helper socket to answer.
const INSTALL_PING_TIMEOUT: Duration = Duration::from_secs(10);
/// Ping cadence inside [`INSTALL_PING_TIMEOUT`] (within the 100–200 ms band).
const INSTALL_PING_INTERVAL: Duration = Duration::from_millis(150);

/// Paths of the external tools the launchd snippets invoke. Production uses
/// the fixed system binaries; tests substitute a fake `launchctl` and `true`
/// as the sleeper so the loops run fast without touching real launchd.
struct LaunchdTools<'a> {
    launchctl: &'a str,
    sleep: &'a str,
}

impl LaunchdTools<'_> {
    fn production() -> Self {
        Self {
            launchctl: "/bin/launchctl",
            sleep: "/bin/sleep",
        }
    }
}

/// Render the stop phase: boot the old job out (best effort) and wait until
/// launchd no longer reports the label, so the replacement bootstrap cannot
/// race a slow-exiting previous helper. A still-present label after 30 s is a
/// hard failure. Every test/command in a loop condition is exempt from
/// `set -e`.
fn render_stop_snippet(tools: &LaunchdTools<'_>) -> String {
    format!(
        r#"{launchctl} bootout system/{label} >/dev/null 2>&1 || true
i=0
while {launchctl} print system/{label} >/dev/null 2>&1; do
  if test "$i" -ge {polls}; then
    echo "previous Pingu network helper did not stop within 30 s" >&2
    exit 1
  fi
  {sleep} {interval}
  i=$((i + 1))
done"#,
        launchctl = tools.launchctl,
        sleep = tools.sleep,
        label = LABEL,
        polls = LAUNCHD_STOP_POLLS,
        interval = LAUNCHD_POLL_INTERVAL,
    )
}

/// Render the start phase: bootstrap the new plist. A bootstrap that exits
/// non-zero, or one that exits 0 but whose label does not print after a short
/// settle (the job vanished), enters the same single retry path: wait for the
/// label to clear, settle, and bootstrap once more. A second failure prints a
/// clear message including launchctl's own error text and exits non-zero. The
/// final `print` check is the hard "launchd did not load" failure.
fn render_start_snippet(tools: &LaunchdTools<'_>) -> String {
    format!(
        r#"bootstrap_error=""
bootstrap_loaded=0
if bootstrap_error=$({launchctl} bootstrap system {plist} 2>&1); then
  {sleep} 1
  if {launchctl} print system/{label} >/dev/null 2>&1; then
    bootstrap_loaded=1
  fi
fi
if test "$bootstrap_loaded" -eq 0; then
  i=0
  while {launchctl} print system/{label} >/dev/null 2>&1; do
    if test "$i" -ge {polls}; then break; fi
    {sleep} {interval}
    i=$((i + 1))
  done
  {sleep} 1
  if second_error=$({launchctl} bootstrap system {plist} 2>&1); then
    :
  else
    echo "Pingu network helper could not be started by launchd after two bootstrap attempts. launchctl errors: $bootstrap_error | $second_error" >&2
    exit 1
  fi
fi
if ! {launchctl} print system/{label} >/dev/null 2>&1; then
  echo "launchd did not load {label}" >&2
  exit 1
fi"#,
        launchctl = tools.launchctl,
        sleep = tools.sleep,
        label = LABEL,
        plist = PLIST,
        polls = LAUNCHD_START_POLLS,
        interval = LAUNCHD_POLL_INTERVAL,
    )
}

pub(super) fn install() -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let core = exe.parent().ok_or("Missing Pingu bundle")?.join("mihomo");
    if !core.is_file() {
        return Err("Bundled Mihomo is missing".into());
    }
    let bundle = exe
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .ok_or("Missing Pingu application bundle")?;
    if !bundle.join("Contents/Info.plist").is_file() {
        return Err("Install Pingu.app before enabling TUN".into());
    }
    let stage = format!("{ROOT}/.Pingu-{}.app", uuid::Uuid::new_v4());
    let uid = unsafe { geteuid() };
    if uid == 0 {
        return Err("Launch Pingu as your normal user".into());
    }
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd"><plist version="1.0"><dict><key>Label</key><string>{LABEL}</string><key>ProgramArguments</key><array><string>{ROOT}/Pingu.app/Contents/MacOS/pingu</string><string>--pingu-network-helper</string></array><key>RunAtLoad</key><true/><key>KeepAlive</key><true/><key>ThrottleInterval</key><integer>5</integer><key>ExitTimeOut</key><integer>15</integer><key>ProcessType</key><string>Background</string><key>EnvironmentVariables</key><dict><key>PATH</key><string>/usr/bin:/bin:/usr/sbin:/sbin</string></dict></dict></plist>"#
    );
    // Everything executable after installation is root-owned. No sudoers,
    // setuid executable, cached password, or user-writable launch target.
    let tools = LaunchdTools::production();
    let stop_snippet = render_stop_snippet(&tools);
    let start_snippet = render_start_snippet(&tools);
    let script = format!(
        r#"set -eu
/usr/bin/install -d -o root -g wheel -m 755 {ROOT}
/usr/bin/ditto {} {stage}
/usr/sbin/chown -R root:wheel {stage}
/bin/chmod -R go-w {stage}
/usr/bin/codesign --verify --deep --strict {stage}
{stop_snippet}
/bin/rm -rf {ROOT}/Pingu.previous.app
if test -d {ROOT}/Pingu.app; then /bin/mv {ROOT}/Pingu.app {ROOT}/Pingu.previous.app; fi
/bin/mv {stage} {ROOT}/Pingu.app
/usr/bin/printf '%s' {} > {ROOT}/owner
/usr/sbin/chown root:wheel {ROOT}/owner
/bin/chmod 600 {ROOT}/owner
/usr/bin/printf '%s' '1' > {PROTOCOL}
/usr/sbin/chown root:wheel {PROTOCOL}
/bin/chmod 644 {PROTOCOL}
/usr/bin/printf '%s' {} > {PLIST}
/usr/sbin/chown root:wheel {PLIST}
/bin/chmod 644 {PLIST}
{start_snippet}
/bin/rm -f {ROOT}/pingu {ROOT}/mihomo"#,
        quote(&bundle.to_string_lossy()),
        quote(&uid.to_string()),
        quote(&plist),
        stop_snippet = stop_snippet,
        start_snippet = start_snippet
    );
    let apple = format!("with timeout of 300 seconds\ndo shell script {} with administrator privileges\nend timeout", serde_json::to_string(&script).map_err(|e| e.to_string())?);
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", &apple])
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err(format!(
            "Network helper installation was cancelled or failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    if !installed_bridge()? {
        return Err("Network client installation was not completed".into());
    }
    // The launchd snippet only proves the job is loaded, not that the helper
    // bound its socket. Ping through the installed client until it answers so
    // a wedged/tearing-down helper is reported as a failed install.
    ping_until_ready(
        // Raw client failure: the timeout message must show the underlying
        // stderr, not the mapped "not running" guidance.
        || bridge_request_raw(&[std::ffi::OsStr::new("ping")]),
        Instant::now() + INSTALL_PING_TIMEOUT,
        INSTALL_PING_INTERVAL,
    )
}
pub(super) fn start(config: &str, socket: &Path) -> Result<(), String> {
    if !installed_bridge()? {
        return Err("Network helper has not been installed".into());
    }
    bridge_request(&[
        std::ffi::OsStr::new("start"),
        std::ffi::OsStr::new(config),
        socket.as_os_str(),
    ])
}

extern "C" fn stop_signal(_: i32) {
    STOP.store(true, Ordering::SeqCst);
}
pub(super) fn shutting_down() -> bool {
    STOP.load(Ordering::SeqCst)
}
struct Busy;
impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.store(false, Ordering::SeqCst);
    }
}
pub(super) fn run() -> Result<(), String> {
    if unsafe { geteuid() } != 0 {
        return Err("Network helper must be started by launchd as root".into());
    }
    let owner: u32 = fs::read_to_string(format!("{ROOT}/owner"))
        .map_err(|e| e.to_string())?
        .parse()
        .map_err(|_| "Invalid helper owner")?;
    if owner == 0 {
        return Err("Invalid helper owner".into());
    }
    let requirement = own_requirement()?;
    let dir = Path::new(SOCKET).parent().unwrap();
    if !dir.exists() {
        fs::create_dir(dir).map_err(|e| e.to_string())?;
    }
    let meta = fs::symlink_metadata(dir).map_err(|e| e.to_string())?;
    if !meta.is_dir() || meta.uid() != 0 || meta.mode() & 0o022 != 0 {
        return Err("Untrusted helper socket directory".into());
    }
    if Path::new(SOCKET).exists() {
        fs::remove_file(SOCKET).map_err(|e| e.to_string())?;
    }
    let listener = UnixListener::bind(SOCKET).map_err(|e| e.to_string())?;
    fs::set_permissions(SOCKET, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    let path = std::ffi::CString::new(SOCKET).unwrap();
    if unsafe { chown(path.as_ptr(), owner, u32::MAX) } != 0 {
        return Err("Cannot assign helper socket owner".into());
    }
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    unsafe {
        signal(15, stop_signal);
        signal(2, stop_signal);
    }
    let mut active: Option<std::thread::JoinHandle<()>> = None;
    while !shutting_down() {
        let (mut stream, _) = match listener.accept() {
            Ok(value) => value,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
        };
        stream.set_nonblocking(false).map_err(|e| e.to_string())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|e| e.to_string())?;
        let result: Result<(), String> = (|| {
            authorize(&stream, owner, &requirement)?;
            let request = read_frame(&stream)?;
            match request["action"].as_str() {
                Some("ping") => Ok(()),
                Some("start") => {
                    let config = request["config"]
                        .as_str()
                        .ok_or("Missing config")?
                        .to_owned();
                    let socket = request["socket"]
                        .as_str()
                        .ok_or("Missing control socket")?
                        .to_owned();
                    if BUSY.swap(true, Ordering::SeqCst) {
                        return Err("A Pingu TUN connection is already running".into());
                    }
                    if let Some(thread) = active.take() {
                        let _: std::thread::Result<()> = thread.join();
                    }
                    active = Some(std::thread::spawn(move || {
                        let _guard = Busy;
                        if let Err(error) =
                            super::macos::worker(Path::new(&config), Path::new(&socket), owner)
                        {
                            eprintln!("TUN worker: {error}");
                        }
                    }));
                    Ok(())
                }
                _ => Err("Unsupported network helper operation".into()),
            }
        })();
        let response = match result {
            Ok(()) => json!({"ok":true}),
            Err(error) => json!({"ok":false,"error":error}),
        };
        let _ = writeln!(stream, "{response}");
    }
    if let Some(thread) = active {
        let _ = thread.join();
    }
    let _ = fs::remove_file(SOCKET);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    #[test]
    fn existing_helper_errors_never_request_installation_authorization() {
        let error = ensure_ready(
            true,
            || Err("service is unavailable".into()),
            || panic!("must not request administrator authorization"),
        )
        .unwrap_err();
        assert_eq!(error, "service is unavailable");
        ensure_ready(
            true,
            || Ok(()),
            || panic!("a GUI update must reuse the installed client"),
        )
        .unwrap();
    }
    #[test]
    fn client_cannot_dispatch_commands_or_relative_runtime_paths() {
        assert!(client(&["exec".into(), "/bin/sh".into()]).is_err());
        assert!(client(&["start".into(), "config.json".into(), "/tmp/socket".into()]).is_err());
    }
    #[test]
    fn bounded_wait_kills_and_reaps_a_sleeping_child_at_the_deadline() {
        let started = Instant::now();
        let result = run_bounded(
            &mut Command::new("/bin/sleep").arg("30"),
            Duration::from_millis(200),
        );
        assert!(
            matches!(result, Err(BoundedCommandError::TimedOut)),
            "expected timeout, got {result:?}"
        );
        // Kill + reap must return near the deadline, never wait for sleep.
        assert!(started.elapsed() < Duration::from_secs(5));
    }
    #[test]
    fn bounded_wait_collects_a_completed_echo_frame() {
        let output = run_bounded(
            &mut Command::new("/bin/echo").arg(r#"{"ok":true,"protocol":1}"#),
            Duration::from_secs(5),
        )
        .expect("echo should complete within the deadline");
        assert!(output.status.success());
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["protocol"], 1);
    }
    #[test]
    fn helper_rejects_another_user_and_bounds_frames() {
        let (a, mut b) = UnixStream::pair().unwrap();
        let requirement = own_requirement().unwrap();
        assert!(authorize(&a, u32::MAX, &requirement).is_err());
        let writer = std::thread::spawn(move || b.write_all(&vec![b'x'; 8193]).unwrap());
        assert!(read_frame(&a).is_err());
        writer.join().unwrap();
    }
    #[test]
    fn helper_rejects_a_different_signed_binary() {
        use std::process::Stdio;
        let dir = std::path::PathBuf::from("/private/tmp")
            .join(format!("pingu-reject-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let mut child = Command::new("/usr/bin/nc")
            .arg("-U")
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let (stream, _) = listener.accept().unwrap();
        assert!(authorize(&stream, unsafe { geteuid() }, &own_requirement().unwrap()).is_err());
        child.kill().unwrap();
        child.wait().unwrap();
        fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn helper_accepts_the_same_signed_running_binary() {
        // socketpair's LOCAL_PEERPID is not set on Darwin; a real listener is required.
        let dir = std::path::PathBuf::from("/private/tmp")
            .join(format!("pingu-auth-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("socket");
        let listener = UnixListener::bind(&path).unwrap();
        let _client = UnixStream::connect(&path).unwrap();
        let (stream, _) = listener.accept().unwrap();
        authorize(&stream, unsafe { geteuid() }, &own_requirement().unwrap()).unwrap();
        fs::remove_dir_all(dir).unwrap();
    }

    /// A fake launchctl in a fresh `/private/tmp/pingu-launchd-<uuid>` dir.
    /// It records every argv line to `calls.log` and derives behavior from
    /// state files, so each scenario can script how `print`/`bootstrap`
    /// behave. The fake sleeper is `/usr/bin/true` (see [`LaunchdTools`]).
    struct LaunchdMock {
        dir: PathBuf,
        launchctl_path: String,
    }

    impl LaunchdMock {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;
            let dir = PathBuf::from("/private/tmp")
                .join(format!("pingu-launchd-{}", uuid::Uuid::new_v4()));
            fs::create_dir_all(&dir).unwrap();
            let script = r#"#!/bin/sh
set -eu
D=${0%/*}
printf '%s\n' "$*" >> "$D/calls.log"
case "$1" in
  bootout)
    code=$(cat "$D/bootout_exit" 2>/dev/null || echo 0)
    exit "$code" ;;
  print)
    if [ -f "$D/loaded" ]; then exit 0; fi
    if [ -f "$D/print_always_ok" ]; then exit 0; fi
    n=$(cat "$D/print_successes" 2>/dev/null || echo 0)
    if [ "$n" -gt 0 ]; then
      n=$((n - 1)); printf '%s\n' "$n" > "$D/print_successes"; exit 0
    fi
    exit 1 ;;
  bootstrap)
    a=$(cat "$D/bootstrap_attempts" 2>/dev/null || echo 0)
    a=$((a + 1)); printf '%s\n' "$a" > "$D/bootstrap_attempts"
    f=$(cat "$D/bootstrap_fail_times" 2>/dev/null || echo 0)
    if [ "$a" -le "$f" ]; then
      # Error 5 is the realistic lingering-old-job race: launchd rejects the
      # replacement while the old label is still printable.
      touch "$D/loaded"
      echo "Bootstrap failed: 5: Input/output error" >&2
      exit 5
    fi
    v=$(cat "$D/bootstrap_vanish_times" 2>/dev/null || echo 0)
    if [ "$v" -gt 0 ]; then
      v=$((v - 1)); printf '%s\n' "$v" > "$D/bootstrap_vanish_times"
      # The bootstrap exits 0 but the job vanishes before the snippet's
      # post-settle print check; do not leave the label marked loaded.
      rm -f "$D/loaded"
      exit 0
    fi
    if [ ! -f "$D/bootstrap_no_load" ]; then touch "$D/loaded"; fi
    exit 0 ;;
esac
"#;
            let path = dir.join("launchctl");
            fs::write(&path, script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            Self {
                launchctl_path: path.display().to_string(),
                dir,
            }
        }

        fn tools(&self) -> LaunchdTools<'_> {
            LaunchdTools {
                launchctl: &self.launchctl_path,
                sleep: "/usr/bin/true",
            }
        }

        fn write_state(&self, name: &str, value: &str) {
            fs::write(self.dir.join(name), value).unwrap();
        }

        fn touch_state(&self, name: &str) {
            fs::File::create(self.dir.join(name)).unwrap();
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(self.dir.join("calls.log"))
                .unwrap_or_default()
                .lines()
                .map(str::to_owned)
                .collect()
        }

        fn run(&self, stop: &str, start: &str) -> Output {
            let script = format!("set -eu\n{stop}\n{start}\n");
            Command::new("/bin/sh")
                .arg("-c")
                .arg(script)
                .output()
                .unwrap()
        }
    }

    impl Drop for LaunchdMock {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn launchd_stop_waits_for_lingering_service_then_bootstraps_once() {
        let mock = LaunchdMock::new();
        mock.write_state("bootout_exit", "1");
        mock.write_state("print_successes", "3");
        let tools = mock.tools();
        let output = mock.run(
            &render_stop_snippet(&tools),
            &render_start_snippet(&tools),
        );
        assert!(
            output.status.success(),
            "snippets failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = mock.calls();
        let bootstrap = calls
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                line.starts_with("bootstrap ").then_some(index)
            })
            .collect::<Vec<_>>();
        let prints = calls
            .iter()
            .enumerate()
            .filter_map(|(index, line)| line.starts_with("print ").then_some(index))
            .collect::<Vec<_>>();
        assert_eq!(bootstrap.len(), 1, "expected one bootstrap: {calls:?}");
        assert_eq!(calls[0], "bootout system/com.pingu.network");
        // The first three prints succeed (lingering job); the fourth sees it
        // gone. Bootstrap must happen only after the last successful poll and
        // after the failing poll that confirmed absence.
        assert!(prints.len() >= 5, "expected linger + verify prints: {calls:?}");
        assert!(bootstrap[0] > prints[2], "bootstrap raced last successful print: {calls:?}");
        assert!(bootstrap[0] > prints[3], "bootstrap raced the gone-detecting print: {calls:?}");
    }

    #[test]
    fn launchd_start_retries_bootstrap_once_when_first_fails() {
        let mock = LaunchdMock::new();
        mock.write_state("bootstrap_fail_times", "1");
        let tools = mock.tools();
        let output = mock.run(
            &render_stop_snippet(&tools),
            &render_start_snippet(&tools),
        );
        assert!(
            output.status.success(),
            "snippets failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let bootstrap_count = mock
            .calls()
            .iter()
            .filter(|line| line.starts_with("bootstrap "))
            .count();
        assert_eq!(bootstrap_count, 2, "first failure must trigger exactly one retry");
    }

    #[test]
    fn launchd_start_fails_with_launchctl_text_when_both_bootstraps_fail() {
        let mock = LaunchdMock::new();
        mock.write_state("bootstrap_fail_times", "2");
        let tools = mock.tools();
        let output = mock.run(
            &render_stop_snippet(&tools),
            &render_start_snippet(&tools),
        );
        assert!(!output.status.success(), "double failure must exit non-zero");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("could not be started by launchd"), "{stderr}");
        assert!(
            stderr.contains("Bootstrap failed: 5: Input/output error"),
            "must carry launchctl's own error text: {stderr}"
        );
        let bootstrap_count = mock
            .calls()
            .iter()
            .filter(|line| line.starts_with("bootstrap "))
            .count();
        assert_eq!(bootstrap_count, 2);
    }

    #[test]
    fn launchd_start_retries_once_when_bootstrap_succeeds_but_label_vanishes() {
        let mock = LaunchdMock::new();
        // The first bootstrap exits 0 but the job vanishes before the
        // post-settle print; the second bootstrap leaves it loaded.
        mock.write_state("bootstrap_vanish_times", "1");
        let tools = mock.tools();
        let output = mock.run(
            &render_stop_snippet(&tools),
            &render_start_snippet(&tools),
        );
        assert!(
            output.status.success(),
            "snippets failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let calls = mock.calls();
        let bootstrap = calls
            .iter()
            .enumerate()
            .filter_map(|(index, line)| {
                line.starts_with("bootstrap ").then_some(index)
            })
            .collect::<Vec<_>>();
        assert_eq!(bootstrap.len(), 2, "vanish must trigger exactly one retry: {calls:?}");
        // The retry must be driven by a print after the first bootstrap.
        let prints_after_first = calls
            .iter()
            .enumerate()
            .filter(|(index, line)| *index > bootstrap[0] && line.starts_with("print "))
            .count();
        assert!(prints_after_first >= 1, "expected a post-bootstrap print: {calls:?}");
        assert!(bootstrap[1] > bootstrap[0]);
    }

    #[test]
    fn launchd_start_fails_when_bootstrap_succeeds_but_label_does_not_print() {
        let mock = LaunchdMock::new();
        // Every bootstrap exits 0 but never marks the service loaded. The
        // vanished-label path still retries once, then the final print is the
        // hard failure.
        mock.touch_state("bootstrap_no_load");
        let tools = mock.tools();
        let output = mock.run(
            &render_stop_snippet(&tools),
            &render_start_snippet(&tools),
        );
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("launchd did not load"), "{stderr}");
        assert!(stderr.contains(LABEL), "{stderr}");
        let bootstrap_count = mock
            .calls()
            .iter()
            .filter(|line| line.starts_with("bootstrap "))
            .count();
        assert_eq!(bootstrap_count, 2, "a vanished label gets exactly one retry");
    }

    #[test]
    fn launchd_stop_fails_when_service_never_disappears() {
        let mock = LaunchdMock::new();
        mock.touch_state("print_always_ok");
        let tools = mock.tools();
        let started = Instant::now();
        let output = mock.run(
            &render_stop_snippet(&tools),
            &render_start_snippet(&tools),
        );
        assert!(!output.status.success(), "a stuck service must fail the install");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("did not stop within 30 s"), "{stderr}");
        let bootstrap_count = mock
            .calls()
            .iter()
            .filter(|line| line.starts_with("bootstrap "))
            .count();
        assert_eq!(bootstrap_count, 0, "start must not run after stop timeout");
        // Bounded by the fixed poll count; the fake sleep is `true`.
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn ping_until_ready_retries_until_success() {
        let mut attempts = 0;
        let result = ping_until_ready(
            || {
                attempts += 1;
                if attempts < 3 {
                    Err("helper socket not yet bound".into())
                } else {
                    Ok(())
                }
            },
            Instant::now() + Duration::from_secs(10),
            Duration::from_millis(1),
        );
        result.unwrap();
        assert_eq!(attempts, 3);
    }

    #[test]
    fn ping_until_ready_timeout_keeps_last_error_and_kickstart_hint() {
        let result = ping_until_ready(
            || Err("last-ping-failure-42".into()),
            // Deadline already passed: one immediate attempt, no long sleep.
            Instant::now() - Duration::from_secs(1),
            Duration::ZERO,
        );
        let error = result.unwrap_err();
        assert!(error.contains("last-ping-failure-42"), "{error}");
        assert!(
            error.contains("kickstart -k system/com.pingu.network"),
            "{error}"
        );
        // The loaded-but-silent case must not send the owner back through
        // bootstrap (the job is loaded) or the on-PATH-less `pingu` updater.
        assert!(!error.contains("bootstrap"), "{error}");
        assert!(!error.contains("--update-network-helper"), "{error}");
    }

    #[test]
    fn unavailable_message_missing_socket_is_actionable() {
        let message = unavailable_message("No such file or directory (os error 2)", true);
        let exe = std::env::current_exe().unwrap().display().to_string();
        assert!(message.starts_with("Pingu network helper is installed but not running."));
        assert!(message.contains(&format!("In Terminal run `{exe} --update-network-helper`")));
        assert!(message.contains("(asks for your administrator password)"));
        assert!(message.contains("then connect again."));
        assert!(!message.contains("installed but unavailable"));
    }

    #[test]
    fn unavailable_message_os_error_2_and_61_are_actionable() {
        for stderr in [
            "No such file or directory (os error 2)",
            "Connection refused (os error 61)",
        ] {
            let message = unavailable_message(stderr, false);
            assert!(message.contains("installed but not running"), "{message}");
            assert!(message.contains("--update-network-helper"), "{message}");
        }
    }

    #[test]
    fn unavailable_message_other_stderr_keeps_raw_text() {
        let message = unavailable_message("weird protocol rejection", false);
        assert_eq!(
            message,
            "Network helper is installed but unavailable: weird protocol rejection"
        );
    }
}
