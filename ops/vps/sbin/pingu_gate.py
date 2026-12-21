#!/usr/bin/env python3
import datetime as dt
import hmac
import html
import http.server
import http.client
from http import cookies
import ipaddress
import json
import os
import re
import select
import socket
import ssl
import subprocess
import threading
import time
import urllib.parse
from http import HTTPStatus
from pathlib import Path

def mesh_control(data):
    # Lazy load: ordinary proxy access remains independent of optional mesh.
    import importlib.util
    spec = importlib.util.spec_from_file_location(
        "pingu_mesh", Path(__file__).with_name("pingu_mesh.py")
    )
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module.control(data)


try:
    import pingu_device_access as device_access
except ImportError:  # pragma: no cover - supports direct local imports in tests
    import importlib.util
    from pathlib import Path

    _DEVICE_SPEC = importlib.util.spec_from_file_location(
        "pingu_device_access", Path(__file__).with_name("pingu_device_access.py")
    )
    device_access = importlib.util.module_from_spec(_DEVICE_SPEC)
    _DEVICE_SPEC.loader.exec_module(device_access)

try:
    import pingu_mihomo as mihomo
    import pingu_connections as connection_view
except ImportError:  # Local source/tests load this file by path.
    import importlib.util
    from pathlib import Path

    def _load_sibling(name):
        spec = importlib.util.spec_from_file_location(name, Path(__file__).with_name(name + ".py"))
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    mihomo = _load_sibling("pingu_mihomo")
    connection_view = _load_sibling("pingu_connections")


PATH_PREFIX = os.environ.get("PINGU_GATE_PATH_PREFIX", "/__pingu_gate__")
TOKEN_FILE = os.environ.get("PINGU_GATE_TOKEN_FILE", "/etc/pingu-gate.token")
TOKENS_FILE = os.environ.get("PINGU_GATE_TOKENS_FILE", "/etc/pingu-gate.tokens")
CONTROL_TOKEN_FILE = os.environ.get("PINGU_GATE_CONTROL_TOKEN_FILE", "/etc/pingu-gate.control-token")
SUBSCRIPTION_FILE = os.environ.get(
    "PINGU_GATE_SUBSCRIPTION_FILE", "/etc/pingu-gate.subscription.txt"
)
ALLOW4_SET = os.environ.get("PINGU_GATE_ALLOW4_SET", "reality_allow4")
ALLOW6_SET = os.environ.get("PINGU_GATE_ALLOW6_SET", "reality_allow6")
NFT_TABLE = os.environ.get("PINGU_GATE_NFT_TABLE", "pingu_guard")
DEFAULT_TTL = os.environ.get("PINGU_GATE_DEFAULT_TTL", "7d")
LEASE_TTL = os.environ.get("PINGU_GATE_LEASE_TTL", "30m")
LISTEN_HOST = os.environ.get("PINGU_GATE_LISTEN_HOST", "0.0.0.0")
LISTEN_PORT = int(os.environ.get("PINGU_GATE_LISTEN_PORT", "443"))
CERT_FILE = os.environ.get(
    "PINGU_GATE_CERT_FILE", "/etc/pingu-gate/certs/server.crt"
)
KEY_FILE = os.environ.get(
    "PINGU_GATE_KEY_FILE", "/etc/pingu-gate/certs/server.key"
)
IPV6_PREFIX_BITS = int(os.environ.get("PINGU_GATE_IPV6_PREFIX_BITS", "128"))
WS_BACKEND_HOST = os.environ.get("PINGU_GATE_WS_BACKEND_HOST", "127.0.0.1")
WS_BACKEND_PORT = int(os.environ.get("PINGU_GATE_WS_BACKEND_PORT", "10000"))
WS_RELAY_TIMEOUT = int(os.environ.get("PINGU_GATE_WS_RELAY_TIMEOUT", "3600"))
TLS_HANDSHAKE_TIMEOUT = int(os.environ.get("PINGU_GATE_TLS_HANDSHAKE_TIMEOUT", "10"))
PORTAL_BACKEND_HOST = os.environ.get("PINGU_GATE_PORTAL_BACKEND_HOST", "127.0.0.1")
PORTAL_BACKEND_PORT = int(os.environ.get("PINGU_GATE_PORTAL_BACKEND_PORT", "10080"))
PORTAL_PROXY_TIMEOUT = int(os.environ.get("PINGU_GATE_PORTAL_PROXY_TIMEOUT", "8"))
PORTAL_MAX_RESPONSE_BYTES = int(
    os.environ.get("PINGU_GATE_PORTAL_MAX_RESPONSE_BYTES", str(16 * 1024 * 1024))
)
DEVICE_SESSION_COOKIE = os.environ.get(
    "PINGU_GATE_DEVICE_SESSION_COOKIE", "pingu_device_session"
)
DEVICE_SESSION_TTL = int(os.environ.get("PINGU_GATE_DEVICE_SESSION_TTL", "900"))
DEVICE_REGISTRY = device_access.DeviceRegistry(
    os.environ.get("PINGU_GATE_DEVICE_STATE_FILE", device_access.DEVICE_STATE_FILE)
)
DEVICE_SESSIONS = device_access.ManagementSessions(DEVICE_SESSION_TTL)
ALLOWED_EMAILS = {
    email.strip().lower()
    for email in os.environ.get("PINGU_GATE_ALLOWED_EMAILS", "").split(",")
    if email.strip()
}
# Only the Gate's loopback WS listener may be relabelled with real device
# identity; the Reality inbound keeps its own controller-reported source. The
# listener's own name is not configurable here: it is read from the deployed
# Mihomo config, so an Xray tag rename cannot silently disable attribution.
WS_LISTENER_IDS = set()


def ws_listener_ids(config_path=None):
    """Return {(inboundName, inboundPort)} for loopback WS listeners.

    The conversion keeps the source Xray tag, so the deployed tag is unknown
    until the live config is read. Only loopback, plaintext WS listeners are
    returned; Reality listeners are never included.
    """
    global WS_LISTENER_IDS
    if WS_LISTENER_IDS:
        return WS_LISTENER_IDS
    ids = set()
    try:
        config = json.loads(
            Path(config_path or mihomo.CONFIG_PATH).read_text(encoding="utf-8")
        )
        for listener in config.get("listeners", []):
            if not isinstance(listener, dict):
                continue
            name, port = listener.get("name"), listener.get("port")
            if listener.get("type") != "vless" or not isinstance(name, str) or not name:
                continue
            try:
                host = listener.get("listen") or ""
                if not ipaddress.ip_address(host.split("%", 1)[0]).is_loopback:
                    continue
            except ValueError:
                continue
            if listener.get("reality-config") or not listener.get("ws-path"):
                continue
            for value in (port, str(port)):
                if isinstance(value, int) and 0 < value <= 65535:
                    ids.add((name, value))
    except (OSError, ValueError, AttributeError):
        return set()
    WS_LISTENER_IDS = ids
    return ids

TTL_PATTERN = re.compile(r"^(?P<value>[1-9][0-9]*)(?P<unit>[smhd])$")
TTL_MULTIPLIER = {"s": 1, "m": 60, "h": 3600, "d": 86400}
PORTAL_RESPONSE_HEADERS = {
    "cache-control",
    "content-encoding",
    "content-language",
    "content-type",
    "etag",
    "expires",
    "last-modified",
}


def parse_duration_seconds(value):
    match = TTL_PATTERN.fullmatch((value or "").strip())
    if not match:
        raise ValueError("TTL must use s, m, h, or d, for example 30m")
    seconds = int(match.group("value")) * TTL_MULTIPLIER[match.group("unit")]
    if seconds < 60 or seconds > 31 * 86400:
        raise ValueError("TTL must be between 1m and 31d")
    return seconds


def parse_tokens(text):
    text = text.strip()
    if not text:
        return []
    if text.startswith("["):
        data = json.loads(text)
        return [str(item).strip() for item in data if str(item).strip()]
    return [line.strip() for line in text.replace(",", "\n").splitlines() if line.strip()]


def read_tokens():
    tokens = parse_tokens(os.environ.get("PINGU_GATE_TOKENS", ""))
    for path in (TOKENS_FILE, TOKEN_FILE):
        try:
            with open(path, "r", encoding="utf-8") as token_file:
                tokens.extend(parse_tokens(token_file.read()))
        except OSError:
            pass
    result = []
    seen = set()
    for token in tokens:
        if token not in seen:
            seen.add(token)
            result.append(token)
    return result


def token_allowed(token):
    token = (token or "").strip()
    if not token:
        return False
    return any(hmac.compare_digest(token, stored) for stored in read_tokens())


def bearer_token(handler):
    authorization = handler.headers.get("Authorization", "").strip()
    scheme, separator, value = authorization.partition(" ")
    if separator and scheme.lower() == "bearer":
        return value.strip()
    return ""


def nft_contains(set_name, element):
    proc = subprocess.run(
        ["nft", "list", "set", "inet", NFT_TABLE, set_name],
        text=True,
        capture_output=True,
        timeout=8,
    )
    return proc.returncode == 0 and element in proc.stdout


def nft_refresh(set_name, element, ttl):
    parse_duration_seconds(ttl)
    add_line = (
        f"add element inet {NFT_TABLE} {set_name} "
        f"{{ {element} timeout {ttl} }}\n"
    )
    if nft_contains(set_name, element):
        batch = (
            f"delete element inet {NFT_TABLE} {set_name} {{ {element} }}\n"
            + add_line
        )
        return subprocess.run(
            ["nft", "-f", "-"],
            input=batch,
            text=True,
            capture_output=True,
            timeout=8,
        )
    return subprocess.run(
        ["nft", "-f", "-"],
        input=add_line,
        text=True,
        capture_output=True,
        timeout=8,
    )


def client_ip_from_headers(handler):
    for header in ("CF-Connecting-IP", "X-Forwarded-For", "X-Real-IP"):
        value = handler.headers.get(header, "").split(",", 1)[0].strip()
        if not value:
            continue
        try:
            return ipaddress.ip_address(value)
        except ValueError:
            pass
    host = handler.client_address[0]
    if host.startswith("::ffff:"):
        host = host.rsplit(":", 1)[-1]
    return ipaddress.ip_address(host)


def access_email(handler):
    # Port 443 must remain restricted to Cloudflare source ranges before this
    # identity header can be trusted.
    return handler.headers.get("Cf-Access-Authenticated-User-Email", "").strip().lower()


def authorized_by_access(handler):
    email = access_email(handler)
    return bool(email and (not ALLOWED_EMAILS or email in ALLOWED_EMAILS))


def normalize_allow_element(ip):
    if isinstance(ip, ipaddress.IPv6Address) and IPV6_PREFIX_BITS < 128:
        return str(ipaddress.ip_network(f"{ip}/{IPV6_PREFIX_BITS}", strict=False))
    return str(ip)


def allow_set_for_ip(ip):
    return ALLOW6_SET if isinstance(ip, ipaddress.IPv6Address) else ALLOW4_SET


def is_allowlisted(handler):
    try:
        ip = client_ip_from_headers(handler)
    except ValueError:
        return False
    return nft_contains(allow_set_for_ip(ip), normalize_allow_element(ip))


def request_token(handler, params=None):
    header_token = bearer_token(handler)
    if header_token:
        return header_token
    params = params or {}
    return (params.get("token", [""])[0] or "").strip()


def request_authorized(handler, params=None):
    return authorized_by_access(handler) or token_allowed(request_token(handler, params))


def is_websocket_upgrade(headers):
    return (
        headers.get("Upgrade", "").strip().lower() == "websocket"
        and "upgrade"
        in {value.strip().lower() for value in headers.get("Connection", "").split(",")}
    )


WS_SOURCE_IDENTITIES = {}
WS_SOURCE_LOCK = threading.Lock()
MAX_WS_IDENTITIES = int(os.environ.get("PINGU_GATE_WS_IDENTITY_LIMIT", "4096"))


def register_ws_source(backend_endpoint, source_ip, device=None):
    """Bind the Gate's backend socket endpoint to the authenticated source.

    Returns a per-registration token so a stale ``finally`` cannot evict a
    newer registration that already reused the same local endpoint.
    """
    identity_token = os.urandom(16).hex()
    entry = {
        "token": identity_token,
        "source_ip": source_ip,
        "device_id": "",
        "owner": "",
        "device_name": "",
    }
    if device:
        entry["device_id"] = str(device.get("id") or "")
        entry["owner"] = str(device.get("owner") or "")
        entry["device_name"] = str(device.get("name") or "")
    with WS_SOURCE_LOCK:
        if (len(WS_SOURCE_IDENTITIES) >= MAX_WS_IDENTITIES
                and backend_endpoint not in WS_SOURCE_IDENTITIES):
            # Admission is skipped rather than evicting live identities: an
            # unenriched connection is better than losing every active mapping.
            return ""
        WS_SOURCE_IDENTITIES[backend_endpoint] = entry
    return identity_token


def discard_ws_source(backend_endpoint, identity_token):
    with WS_SOURCE_LOCK:
        entry = WS_SOURCE_IDENTITIES.get(backend_endpoint)
        if entry and identity_token and hmac.compare_digest(entry["token"], identity_token):
            del WS_SOURCE_IDENTITIES[backend_endpoint]


def is_loopback_ip(value):
    if not isinstance(value, str):
        return False
    try:
        return ipaddress.ip_address(value.split("%", 1)[0]).is_loopback
    except ValueError:
        return False


def ws_source_snapshot():
    with WS_SOURCE_LOCK:
        return {endpoint: dict(entry) for endpoint, entry in WS_SOURCE_IDENTITIES.items()}


def backend_endpoint(sock):
    try:
        address = sock.getsockname()
    except OSError:
        return None
    if not isinstance(address, tuple) or len(address) < 2:
        return None
    host, port = address[0], address[1]
    if not isinstance(port, int) or not 0 < port <= 65535:
        return None
    try:
        ipaddress.ip_address(host.split("%", 1)[0])
    except ValueError:
        return None
    return host, port


def normalized_port(value):
    """Return a bounded port as int, or None.

    The Mihomo controller serializes metadata ports as either ints or decimal
    strings depending on the build, so both are accepted and everything else
    (including booleans) is rejected instead of being silently coerced.
    """
    if isinstance(value, bool):
        return None
    if isinstance(value, str) and (value.isdigit() and len(value) <= 5):
        value = int(value)
    if not isinstance(value, int) or not 0 < value <= 65535:
        return None
    return value


def connection_endpoint(metadata):
    if not isinstance(metadata, dict):
        return None
    host = metadata.get("sourceIP")
    port = normalized_port(metadata.get("sourcePort"))
    if not isinstance(host, str) or port is None:
        return None
    try:
        ipaddress.ip_address(host.split("%", 1)[0])
    except ValueError:
        return None
    return host, port


def enrich_connections(result, identities):
    """Attribute loopback WS connections to their authenticated Gate source.

    Only the Gate's own loopback WS listener is relabelled, and only when the
    reported source endpoint matches a live registration. Reality and
    unmatched connections keep the controller's metadata: their source is
    already the real client, so nothing is invented for them.
    """
    if not isinstance(result, dict):
        return result
    connections = result.get("connections")
    if not isinstance(connections, list):
        return result
    listener_ids = ws_listener_ids() if identities else set()
    enriched = []
    for connection in connections:
        metadata = connection.get("metadata") if isinstance(connection, dict) else None
        endpoint = connection_endpoint(metadata)
        identity = identities.get(endpoint) if endpoint else None
        if (not identity
                or (metadata.get("inboundName"), normalized_port(metadata.get("inboundPort")))
                not in listener_ids
                or not is_loopback_ip(metadata.get("sourceIP"))):
            enriched.append(connection)
            continue
        updated_metadata = dict(metadata)
        # The backend socket port is a Gate-side artifact, never a real client
        # port, so it is preserved separately and the client port is dropped.
        updated_metadata.pop("sourcePort", None)
        updated_metadata["pinguBackendSourceIP"] = metadata.get("sourceIP")
        updated_metadata["pinguBackendSourcePort"] = metadata.get("sourcePort")
        updated_metadata["sourceIP"] = identity["source_ip"]
        if identity["owner"] and identity["device_name"]:
            updated_metadata["pinguDeviceOwner"] = identity["owner"]
            updated_metadata["pinguDeviceName"] = identity["device_name"]
        enriched.append({**connection, "metadata": updated_metadata})
    return {**result, "connections": enriched}


def relay_ws_stream(client_socket, backend):
    """Relay bytes both ways until either side closes or the lease expires."""
    client_socket.setblocking(False)
    backend.setblocking(False)
    deadline = time.time() + WS_RELAY_TIMEOUT
    while time.time() < deadline:
        readable, _, _ = select.select([client_socket, backend], [], [], 30)
        if not readable:
            continue
        for source in readable:
            try:
                data = source.recv(65536)
            except OSError:
                return
            if not data:
                return
            target = backend if source is client_socket else client_socket
            target.sendall(data)


def read_subscription():
    try:
        with open(SUBSCRIPTION_FILE, "r", encoding="utf-8") as subscription_file:
            return subscription_file.read().strip() + "\n"
    except OSError:
        return ""


COPY_CSP = ("default-src 'none'; style-src 'unsafe-inline'; script-src 'self'; "
            "form-action 'self'; base-uri 'none'; frame-ancestors 'none'")

COPY_SCRIPT = r"""(() => {
  for (const button of document.querySelectorAll('[data-copy]')) {
    const input = document.getElementById(button.dataset.copy);
    let timer;
    button.disabled = false;
    button.addEventListener('click', async () => {
      button.disabled = true;
      try {
        await navigator.clipboard.writeText(input.value);
        clearTimeout(timer);
        button.textContent = '已复制';
        timer = setTimeout(() => { button.textContent = '复制'; }, 1500);
      } catch {
        input.focus();
        input.select();
      } finally { button.disabled = false; }
    });
  }
})();
"""


PAGE_CSS = """
:root {
  color-scheme: light dark;
  --bg: oklch(0.975 0.006 260);
  --surface: white;
  --inset: oklch(0.95 0.012 260);
  --line: oklch(0.78 0.025 255 / 60%);
  --text: oklch(0.25 0.03 260);
  --text-2: oklch(0.45 0.035 245);
  --muted: oklch(0.51 0.035 250);
  --accent: oklch(0.5 0.19 260);
  --success: oklch(0.44 0.12 153);
  --danger: oklch(0.5 0.17 25);
  --warn: oklch(0.48 0.12 70);
  --mono: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-family: -apple-system, BlinkMacSystemFont, "PingFang SC", "Segoe UI", sans-serif;
  color: var(--text);
  background: var(--bg);
  font-synthesis: none;
  font-size: var(--text-base);
  --text-xs: 12px;
  --text-sm: 13px;
  --text-base: 14px;
  --text-md: 15px;
  --text-lg: 18px;
  --text-xl: 22px;
  --text-2xl: 28px;
  --radius-sm: 6px;
  --radius: 10px;
  --on-accent: white;
  --qr-bg: white;
}
@media (prefers-color-scheme: dark) {
  :root {
    --bg: oklch(0.17 0.028 260);
    --surface: oklch(0.224 0.032 260);
    --inset: oklch(0.19 0.03 260);
    --line: oklch(0.39 0.042 255 / 60%);
    --text: oklch(0.94 0.02 242);
    --text-2: oklch(0.80 0.035 245);
    --muted: oklch(0.66 0.035 250);
    --accent: oklch(0.55 0.19 260);
    --success: oklch(0.62 0.14 153);
    --danger: oklch(0.62 0.17 25);
    --warn: oklch(0.7 0.15 70);
  }
}

/* Page frame and brand. */
* {
  box-sizing: border-box;
}
body {
  margin: 0;
}
a {
  color: var(--accent);
  text-decoration: none;
}
a:hover {
  text-decoration: underline;
}
p, h1, h2 {
  margin: 0;
}
p {
  line-height: 1.65;
}
.shell {
  min-height: 100vh;
}
.topbar, main, footer {
  width: min(100%, 960px);
  margin: auto;
  padding: 24px;
}
.topbar {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  border-bottom: 1px solid var(--line);
}
.brand {
  display: inline-flex;
  align-items: center;
  gap: 12px;
  color: var(--text);
}
.brand-mark {
  width: 32px;
  height: 32px;
  display: grid;
  place-items: center;
  border-radius: var(--radius-sm);
  background: var(--accent);
  color: var(--on-accent);
  font-weight: 700;
  flex-shrink: 0;
}
.brand strong, .brand small {
  display: block;
}
.brand strong {
  font-size: 15px;
}
.brand small, .eyebrow, .back-link {
  font-size: 12px;
  color: var(--text-2);
}
.brand small {
  margin-top: 4px;
}
main {
  display: grid;
  gap: 24px;
  padding-top: 32px;
}
.stage {
  min-width: 0;
}
.panel {
  min-width: 0;
  padding: 24px;
  border: 1px solid var(--line);
  border-radius: var(--radius);
  background: var(--surface);
}
.panel-head {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 16px;
  flex-wrap: wrap;
  margin-bottom: 24px;
}
.panel h1 {
  font-size: var(--text-xl);
  line-height: 1.3;
  letter-spacing: -.5px;
}
.lede {
  margin-top: 12px;
  color: var(--text-2);
  font-size: 14px;
  line-height: 1.65;
}
footer {
  display: flex;
  justify-content: space-between;
  gap: 16px;
  color: var(--muted);
  font-size: 12px;
}

/* Forms and actions. */
button, input, textarea {
  font: inherit;
}
:focus-visible {
  outline: 2px solid var(--accent);
  outline-offset: 3px;
}
.gate-form {
  display: grid;
  gap: 16px;
  margin-top: 24px;
}
.field {
  display: grid;
  gap: 8px;
  min-width: 0;
}
.field label {
  color: var(--text-2);
  font-size: 14px;
  font-weight: 600;
}
input, textarea {
  width: 100%;
  min-width: 0;
  border: 1px solid var(--line);
  border-radius: var(--radius-sm);
  padding: 12px;
  background: var(--inset);
  color: var(--text);
}
input:hover, textarea:hover {
  border-color: var(--accent);
}
.field-note {
  color: var(--text-2);
  font-size: 12px;
  line-height: 1.5;
}
.btn, .connections-table button {
  display: inline-flex;
  align-items: center;
  justify-content: center;
  gap: 16px;
  border: 1px solid transparent;
  border-radius: var(--radius-sm);
  padding: 10px 16px;
  background: var(--accent);
  color: var(--on-accent);
  font-size: 14px;
  font-weight: 600;
  cursor: pointer;
  transition: filter 120ms;
}
.btn:hover, .connections-table button:hover {
  filter: brightness(1.1);
  text-decoration: none;
}
.btn:disabled, .connections-table button:disabled {
  opacity: .45;
  cursor: not-allowed;
}
.btn.secondary {
  color: var(--text-2);
  background: var(--inset);
  border-color: var(--line);
}
.btn.danger, .connections-table button {
  color: var(--danger);
  background: color-mix(in srgb, var(--danger) 14%, var(--surface));
  border-color: color-mix(in srgb, var(--danger) 28%, transparent);
}

/* Status and data. */
.pill {
  display: inline-flex;
  align-items: center;
  gap: 8px;
  padding: 4px 8px;
  border-radius: 999px;
  background: color-mix(in srgb, currentColor 14%, transparent);
  font-size: 12px;
}
.pill::before {
  content: "";
  width: 6px;
  height: 6px;
  border-radius: 50%;
  background: currentColor;
  flex-shrink: 0;
}
.pill.success {
  color: var(--success);
}
.pill.warn {
  color: var(--warn);
}
.pill.off {
  color: var(--muted);
}
.pill.danger {
  color: var(--danger);
}
.ip-readout {
  display: grid;
  gap: 8px;
  margin-top: 24px;
  padding: 16px;
  border: 1px solid var(--line);
  border-radius: var(--radius-sm);
  background: var(--inset);
}
.ip-readout span, .result-details span {
  color: var(--text-2);
  font-size: 12px;
}
code, textarea, .link-field input, .connections-table td {
  font-family: var(--mono);
  font-variant-numeric: tabular-nums;
  overflow-wrap: anywhere;
}
.ip-readout code {
  font-size: 15px;
}
.result {
  display: grid;
  gap: 16px;
}
.result-mark {
  color: var(--success);
  font-size: 24px;
}
.result-mark.error {
  color: var(--danger);
}
.result-details {
  display: grid;
  grid-template-columns: 1fr 1fr;
  gap: 8px;
}
.result-details div {
  min-width: 0;
  padding: 16px;
  border: 1px solid var(--line);
  border-radius: var(--radius-sm);
  background: var(--inset);
}
.result-details span, .result-details code {
  display: block;
}
.result-details code {
  margin-top: 8px;
  font-size: 13px;
}
.subscription {
  display: grid;
  gap: 8px;
  margin-top: 24px;
}
.subscription h3 {
  margin: 0;
  font-size: 14px;
}
textarea {
  min-height: 0;
  resize: vertical;
  font-size: 13px;
  line-height: 1.55;
}
.qr {
  width: 160px;
  padding: 16px;
  background: var(--qr-bg);
  border: 1px solid var(--line);
  border-radius: var(--radius-sm);
}
.qr svg {
  display: block;
  width: 100%;
  height: auto;
}

/* Connections use the same surface and action tokens as other Gate pages. */
.connections-panel {
  min-width: 0;
}
.connections-panel > p {
  color: var(--text-2);
}
.connections-controls {
  display: flex;
  gap: 8px;
  flex-wrap: wrap;
  align-items: center;
  margin: 24px 0;
}
.connections-controls input {
  flex: 1;
  min-width: 0;
}
.connections-scroll {
  max-height: 65vh;
  overflow-y: auto;
}
.connections-table {
  width: 100%;
  table-layout: fixed;
  border-collapse: collapse;
  font-size: 13px;
}
.connections-table th, .connections-table td {
  padding: 12px 8px;
  border-bottom: 1px solid var(--line);
  text-align: left;
  white-space: nowrap;
  overflow: hidden;
  text-overflow: ellipsis;
}
.connections-table th {
  position: sticky;
  top: 0;
  background: var(--surface);
  color: var(--text-2);
  font-weight: 600;
}
.connections-table small {
  display: block;
  color: var(--text-2);
  margin-top: 4px;
  overflow: hidden;
  text-overflow: ellipsis;
  font-size: var(--text-xs);
}
.connections-summary {
  font-size: 15px;
  margin: 16px 0;
  font-variant-numeric: tabular-nums;
}
.connections-table button {
  padding: 8px 12px;
}
.connections-status {
  font-size: 13px;
  overflow-wrap: anywhere;
}
.connections-status[data-error=true] {
  color: var(--danger);
}
.connections-empty {
  padding: 32px;
  text-align: center;
  color: var(--muted);
}
[hidden] {
  display: none !important;
}
@media (max-width: 700px) {
  .topbar, main, footer {
    padding: 24px 16px;
  }
  .topbar {
    flex-wrap: wrap;
  }

  .panel {
    padding: 16px;
  }
  .panel-head {
    align-items: flex-start;
  }
  .result-details {
    grid-template-columns: 1fr;
  }
  footer {
    flex-direction: column;
  }
  .connections-controls input {
    flex-basis: 100%;
  }
  .connections-table, .connections-table tbody {
    display: block;
  }
  .connections-table thead {
    position: absolute;
    width: 1px;
    height: 1px;
    clip-path: inset(50%);
    overflow: hidden;
  }
  .connections-table tr {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    border: 1px solid var(--line);
    border-radius: var(--radius-sm);
    margin-bottom: 16px;
    padding: 8px;
  }
  .connections-table td {
    display: block;
    min-width: 0;
    border: 0;
  }
  .connections-table td::before {
    content: attr(data-label);
    display: block;
    color: var(--text-2);
    font-family: -apple-system, BlinkMacSystemFont, "PingFang SC", "Segoe UI", sans-serif;
    margin-bottom: 4px;
  }






}

.subscription + .subscription { padding-top: 24px; border-top: 1px solid var(--line); }
.subscription-row { display: grid; grid-template-columns: 160px minmax(0, 1fr); gap: 24px; align-items: center; }
.link-field { min-width: 0; display: grid; gap: 8px; }
.link-field label { font-weight: 600; }
.copy-field { display: flex; gap: 8px; min-width: 0; }
.copy-field input { font-family: var(--mono); font-size: var(--text-sm); }
.copy-field button { flex-shrink: 0; min-width: 80px; }
.link-field .lede { margin-top: 0; }
.ip-readout, .result-details div { background: transparent; border: 0; border-radius: 0; padding: 16px 0; border-top: 1px solid var(--line); }
.connections-footer { display: flex; justify-content: flex-end; margin-top: 16px; }
.btn.danger, .connections-table button { background: transparent; border-color: transparent; }
.btn.danger:hover, .connections-table button:hover { background: color-mix(in srgb, var(--danger) 10%, transparent); }
.connections-table button { font-family: inherit; font-size: var(--text-xs); padding: 4px 8px; }
@media (max-width: 700px) {
  .subscription-row { grid-template-columns: minmax(0, 1fr); gap: 16px; }
}

@media (prefers-reduced-motion: reduce) {
  *, *::before, *::after {
    transition: none !important;
    scroll-behavior: auto !important;
  }
}
"""


def html_page(title, body):
    return f"""<!doctype html>
<html lang="zh-CN">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <meta name="color-scheme" content="light dark">
  <title>{html.escape(title)}</title>
  <style>{PAGE_CSS}</style>
</head>
<body>
  <div class="shell">
    <header class="topbar">
      <a class="brand" href="/" aria-label="返回 pingu 首页">
        <span class="brand-mark" aria-hidden="true">P</span>
        <strong>Pingu Gate</strong>
      </a>
      <a class="back-link" href="/">返回服务首页 ↗</a>
    </header>
    <main>
      <section class="stage"><div class="panel">{body}</div></section>
    </main>
  </div>
</body>
</html>"""


def redact_sensitive_paths(value):
    result = str(value)
    for prefix in (
        device_access.DEVICE_WS_PREFIX,
        device_access.DEVICE_SUBSCRIPTION_PREFIX,
    ):
        pattern = rf"({re.escape(prefix.rstrip('/'))}/)[A-Za-z0-9_-]+"
        result = re.sub(pattern, r"\1<redacted>", result)
    return result


def parse_form_body(handler):
    try:
        length = min(int(handler.headers.get("Content-Length", "0") or "0"), 8192)
    except ValueError:
        length = 0
    raw = handler.rfile.read(length).decode("utf-8", errors="ignore")
    return urllib.parse.parse_qs(raw)


def resolve_device_websocket(path, registry=DEVICE_REGISTRY):
    parsed_path = urllib.parse.urlparse(path).path
    is_device_path = parsed_path.startswith(device_access.DEVICE_WS_PREFIX.rstrip("/") + "/")
    if not is_device_path:
        return False, "", None, path
    token = device_access.device_token_from_path(parsed_path)
    return True, token, registry.authenticate(token), "/"


class GateHandler(http.server.BaseHTTPRequestHandler):
    server_version = "pingu-gate/1.1"

    def log_message(self, fmt, *args):
        message = redact_sensitive_paths(fmt % args)
        print(
            "%s %s - %s"
            % (
                time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                self.address_string(),
                message,
            ),
            flush=True,
        )

    def send_bytes(self, status, data, content_type, extra_headers=None, csp=None):
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("X-Frame-Options", "DENY")
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header(
            "Content-Security-Policy",
            csp or ("default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; "
                    "base-uri 'none'; frame-ancestors 'none'"),
        )
        for key, value in (extra_headers or {}).items():
            self.send_header(key, value)
        self.end_headers()
        self.wfile.write(data)

    def send_text(self, status, text, content_type="text/plain; charset=utf-8"):
        self.send_bytes(status, text.encode("utf-8"), content_type)

    def send_json(self, status, payload):
        self.send_bytes(
            status,
            (json.dumps(payload, separators=(",", ":")) + "\n").encode("utf-8"),
            "application/json; charset=utf-8",
        )

    def send_html(self, status, title, body, extra_headers=None, csp=None):
        self.send_bytes(
            status,
            html_page(title, body).encode("utf-8"),
            "text/html; charset=utf-8",
            extra_headers,
            csp=csp,
        )

    def redirect(self, location, extra_headers=None):
        headers = {"Location": location}
        headers.update(extra_headers or {})
        self.send_bytes(HTTPStatus.SEE_OTHER, b"", "text/plain; charset=utf-8", headers)

    def device_session_id(self):
        jar = cookies.SimpleCookie()
        try:
            jar.load(self.headers.get("Cookie", ""))
        except cookies.CookieError:
            return ""
        morsel = jar.get(DEVICE_SESSION_COOKIE)
        return morsel.value if morsel else ""

    def require_device_session(self, params=None):
        session_id = self.device_session_id()
        csrf = None if params is None else ((params.get("csrf", [""])[0] or "").strip())
        if not DEVICE_SESSIONS.valid(session_id, csrf):
            self.send_text(HTTPStatus.FORBIDDEN, "device management authentication required\n")
            return ""
        return session_id

    def do_GET(self):
        parsed = urllib.parse.urlparse(self.path)
        if not parsed.path.startswith(PATH_PREFIX):
            if is_websocket_upgrade(self.headers):
                self.handle_ws_proxy()
            else:
                self.handle_portal_proxy()
            return
        if parsed.path in (PATH_PREFIX, PATH_PREFIX + "/"):
            self.show_form()
            return
        if parsed.path == PATH_PREFIX + "/devices":
            self.show_devices()
            return
        if parsed.path == PATH_PREFIX + "/devices/connections":
            self.show_connections()
            return
        if parsed.path == PATH_PREFIX + "/devices/copy.js":
            if not self.require_device_session():
                return
            self.send_text(HTTPStatus.OK, COPY_SCRIPT, "application/javascript; charset=utf-8")
            return
        if parsed.path in (PATH_PREFIX + "/devices/connections/data", PATH_PREFIX + "/devices/connections.js"):
            if not self.require_device_session():
                return
            if parsed.path.endswith(".js"):
                self.send_text(HTTPStatus.OK, connection_view.SCRIPT, "application/javascript; charset=utf-8")
            else:
                self.handle_connection_operation("GET", "/connections")
            return
        if parsed.path.startswith(device_access.DEVICE_SUBSCRIPTION_PREFIX.rstrip("/") + "/"):
            self.handle_device_subscription(parsed)
            return
        if parsed.path == PATH_PREFIX + "/allow":
            self.handle_allow(urllib.parse.parse_qs(parsed.query))
            return
        if parsed.path == PATH_PREFIX + "/status":
            try:
                ip = client_ip_from_headers(self)
            except ValueError:
                self.send_text(HTTPStatus.BAD_REQUEST, "invalid client ip\n")
                return
            self.send_text(
                HTTPStatus.OK,
                f"ok\nclient_ip={ip}\naccess_email={access_email(self) or '-'}\n",
            )
            return
        if parsed.path in (PATH_PREFIX + "/sub", PATH_PREFIX + "/subscription"):
            self.handle_subscription(urllib.parse.parse_qs(parsed.query))
            return
        self.send_text(HTTPStatus.NOT_FOUND, "not found\n")

    def do_HEAD(self):
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path.startswith(PATH_PREFIX):
            self.send_text(HTTPStatus.METHOD_NOT_ALLOWED, "method not allowed\n")
            return
        self.handle_portal_proxy(head_only=True)

    def do_POST(self):
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path in (PATH_PREFIX + "/control/v1/devices", PATH_PREFIX + "/control/v1/mesh"):
            self.handle_control_device(mesh=parsed.path.endswith("/mesh"))
            return
        if parsed.path == PATH_PREFIX + "/devices/connections/close":
            params = parse_form_body(self)
            if not self.require_device_session(params):
                return
            connection_id = (params.get("id", [""])[0] or "").strip()
            if connection_id == "all":
                path = "/connections"
            elif re.fullmatch(r"[A-Za-z0-9-]{1,128}", connection_id):
                path = "/connections/" + connection_id
            else:
                self.send_json(HTTPStatus.BAD_REQUEST, {"error": "invalid connection id"})
                return
            self.handle_connection_operation("DELETE", path)
            return
        if parsed.path == PATH_PREFIX + "/lease":
            self.handle_lease()
            return
        if parsed.path == PATH_PREFIX + "/devices/login":
            self.handle_device_login(parse_form_body(self))
            return
        if parsed.path == PATH_PREFIX + "/devices/create":
            self.handle_device_create(parse_form_body(self))
            return
        if parsed.path == PATH_PREFIX + "/devices/revoke":
            self.handle_device_revoke(parse_form_body(self))
            return
        if parsed.path != PATH_PREFIX + "/allow":
            self.send_text(HTTPStatus.NOT_FOUND, "not found\n")
            return
        self.handle_allow(parse_form_body(self))

    def handle_control_device(self, mesh=False):
        # A separate, optional credential grants device provisioning only. It cannot
        # use the operator login, Reality source leases, or Mihomo controller API.
        try:
            expected = Path(CONTROL_TOKEN_FILE).read_text(encoding="utf-8").strip()
        except OSError:
            expected = ""
        supplied = self.headers.get("Authorization", "")
        if len(expected) < 32 or not hmac.compare_digest(supplied, "Bearer " + expected):
            self.send_json(HTTPStatus.FORBIDDEN, {"error": "control authentication required"})
            return
        try:
            length = int(self.headers.get("Content-Length", "0"))
            if not 1 <= length <= 4096 or self.headers.get("Transfer-Encoding"):
                raise ValueError("invalid body")
            data = json.loads(self.rfile.read(length))
            if not isinstance(data, dict):
                raise ValueError("invalid body")
            if mesh:
                try:
                    result = mesh_control(data)
                except (OSError, RuntimeError, subprocess.SubprocessError):
                    # Optional service may not be installed/configured. Never
                    # expose credentials, CLI output or private paths in errors.
                    self.send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "mesh control unavailable"})
                    return
                self.send_json(HTTPStatus.OK, result)
                return
            device_id = str(data.get("id", ""))
            if data.get("action") == "revoke":
                DEVICE_REGISTRY.revoke_managed(device_id)
                self.send_json(HTTPStatus.OK, {"id": device_id, "state": "revoked"})
                return
            if data.get("action") != "provision":
                raise ValueError("invalid action")
            token = str(data.get("token", ""))
            template = read_subscription()
            device_access.validate_device_template(template)
            record = DEVICE_REGISTRY.provision_managed(
                device_id, token, str(data.get("owner", "")), str(data.get("name", "")),
            )
            subscription = device_access.build_device_subscription(template, token, record["owner"], record["name"])
            self.send_json(HTTPStatus.OK, {"id": device_id, "state": "active", "subscription": subscription})
        except (ValueError, TypeError, UnicodeError):
            self.send_json(HTTPStatus.CONFLICT, {"error": "invalid or conflicting managed device"})

    def show_form(self):
        ip = client_ip_from_headers(self)
        body = f"""
<div class="panel-head"><span class="pill off">Network detected</span></div>
<h1>授权当前网络</h1>
<p class="lede">验证访问凭证后，当前地址会获得一段可自动过期的 Reality 访问租约。</p>
<div class="ip-readout"><span>检测到的公网 IP</span><code>{html.escape(str(ip))}</code></div>
<form class="gate-form" method="post" action="{html.escape(PATH_PREFIX)}/allow">
  <div class="field">
    <label for="gate-token">一次性访问凭证</label>
    <input id="gate-token" name="token" type="password" autocomplete="one-time-code" placeholder="输入 Gate token" required>
    <span class="field-note">凭证只用于本次请求，页面不会在浏览器中保存。</span>
  </div>
  <div class="field">
    <label for="gate-ttl">授权时长</label>
    <input id="gate-ttl" name="ttl" value="{html.escape(DEFAULT_TTL)}" placeholder="例如 12h 或 7d" required>
    <span class="field-note">Pingu 桌面端使用更短的自动续租；这里适合临时手动授权。</span>
  </div>
  <button class="btn" type="submit"><span>授权当前设备</span><span aria-hidden="true">→</span></button>
</form>
<a class="btn secondary" style="margin-top:12px" href="{html.escape(PATH_PREFIX)}/devices"><span>管理第三方订阅设备</span><span aria-hidden="true">↗</span></a>
"""
        self.send_html(HTTPStatus.OK, "Pingu Gate", body)

    def authorize_ip(self, ttl):
        try:
            ip = client_ip_from_headers(self)
            ttl_seconds = parse_duration_seconds(ttl)
        except ValueError as error:
            return None, None, None, str(error)
        element = normalize_allow_element(ip)
        set_name = allow_set_for_ip(ip)
        proc = nft_refresh(set_name, element, ttl)
        if proc.returncode != 0:
            return None, None, None, (proc.stderr or "nft refresh failed").strip()
        expires_at = (
            dt.datetime.now(dt.timezone.utc) + dt.timedelta(seconds=ttl_seconds)
        ).isoformat(timespec="seconds")
        return element, ttl_seconds, expires_at, None

    def handle_lease(self):
        if not request_authorized(self):
            self.send_json(HTTPStatus.UNAUTHORIZED, {"ok": False, "error": "unauthorized"})
            return
        element, ttl_seconds, expires_at, error = self.authorize_ip(LEASE_TTL)
        if error:
            self.send_json(
                HTTPStatus.INTERNAL_SERVER_ERROR,
                {"ok": False, "error": "lease_update_failed"},
            )
            return
        self.send_json(
            HTTPStatus.OK,
            {
                "ok": True,
                "ip": element,
                "ttl_seconds": ttl_seconds,
                "expires_at": expires_at,
            },
        )

    def handle_allow(self, params):
        if not request_authorized(self, params):
            self.send_html(
                HTTPStatus.UNAUTHORIZED,
                "Unauthorized",
                """
<div class="panel-head"><span class="pill danger">Request denied</span></div>
<div class="result"><span class="result-mark error" aria-hidden="true">×</span><h1>凭证无效</h1><p class="lede">当前网络没有被加入白名单。请返回并检查一次性访问凭证。</p><a class="btn" href="./"><span>重新授权</span><span aria-hidden="true">←</span></a></div>
""",
            )
            return
        ttl = (params.get("ttl", [DEFAULT_TTL])[0] or DEFAULT_TTL).strip()
        element, _, _, error = self.authorize_ip(ttl)
        if error:
            self.send_text(HTTPStatus.INTERNAL_SERVER_ERROR, f"authorization failed\n{error}\n")
            return
        subscription = read_subscription()
        subscription_block = ""
        if subscription:
            subscription_block = f"""
<div class="subscription"><h3>客户端订阅</h3><textarea readonly aria-label="客户端订阅">{html.escape(subscription)}</textarea></div>
"""
        body = f"""
<div class="panel-head"><span class="pill success">Lease active</span></div>
<div class="result">
  <span class="result-mark" aria-hidden="true">✓</span>
  <div><h1>当前网络已授权</h1><p class="lede">Reality 白名单已更新。Pingu 会在后续连接中自动续租。</p></div>
  <div class="result-details">
    <div><span>授权地址</span><code>{html.escape(element)}</code></div>
    <div><span>有效期</span><code>{html.escape(ttl)}</code></div>
  </div>
  {subscription_block}
</div>
"""
        self.send_html(HTTPStatus.OK, "Allowed", body)

    def show_devices(self, error=""):
        session_id = self.device_session_id()
        if error or not DEVICE_SESSIONS.valid(session_id):
            error_block = (
                f'<p class="lede" style="color:var(--danger)">{html.escape(error)}</p>'
                if error
                else ""
            )
            body = f"""
<div class="panel-head"><span class="pill warn">Key required</span></div>
<h1>管理第三方设备</h1>
<p class="lede">输入一次 Gate 访问密钥后，才能创建或撤销专属订阅。密钥不会写入 URL、Cookie 或设备记录。</p>
{error_block}
<form class="gate-form" method="post" action="{html.escape(PATH_PREFIX)}/devices/login">
  <div class="field">
    <label for="device-access-key">Gate 访问密钥</label>
    <input id="device-access-key" name="token" type="password" autocomplete="one-time-code" required>
    <span class="field-note">认证会话默认持续 {DEVICE_SESSION_TTL // 60} 分钟。</span>
  </div>
  <button class="btn" type="submit"><span>进入设备管理</span><span aria-hidden="true">→</span></button>
</form>
"""
            self.send_html(
                HTTPStatus.UNAUTHORIZED if error else HTTPStatus.OK,
                "Device Access",
                body,
            )
            return

        csrf = DEVICE_SESSIONS.csrf(session_id)
        rows = []
        for device in sorted(DEVICE_REGISTRY.list(), key=lambda item: item["created_at"], reverse=True):
            state = "已撤销" if device.get("revoked_at") else "有效"
            revoke = ""
            if not device.get("revoked_at"):
                revoke = f"""
<form method="post" action="{html.escape(PATH_PREFIX)}/devices/revoke">
  <input type="hidden" name="csrf" value="{html.escape(csrf)}">
  <input type="hidden" name="device_id" value="{html.escape(device['id'])}">
  <button class="btn danger" type="submit"><span>撤销</span><span aria-hidden="true">×</span></button>
</form>"""
            rows.append(
                f"""<div class="result-details" style="margin-top:12px">
	  <div><span>用户 / 设备</span><code>{html.escape(device['owner'])} / {html.escape(device['name'])}</code></div>
	  <div><span>创建时间</span><code>{html.escape(str(device.get('created_at') or '—'))}</code></div>
	  <div><span>状态 / 连接次数</span><code>{state} / {device['connection_count']}</code></div>
  <div><span>最后连接</span><code>{html.escape(str(device.get('last_seen_at') or '—'))}</code></div>
  <div><span>最后 IP</span><code>{html.escape(str(device.get('last_ip') or '—'))}</code></div>
</div>{revoke}"""
            )
        body = f"""
<div class="panel-head"><span class="pill success">Authenticated</span></div>
<h1>专属订阅设备</h1>
<a href="{html.escape(PATH_PREFIX)}/devices/connections">查看 VPS 实时连接 →</a>
<p class="lede">每台设备使用独立连接路径。创建后的订阅链接和二维码只显示一次；遗失时请撤销并重建。</p>
<form class="gate-form" method="post" action="{html.escape(PATH_PREFIX)}/devices/create">
  <input type="hidden" name="csrf" value="{html.escape(csrf)}">
  <div class="field"><label for="device-owner">用户</label><input id="device-owner" name="owner" maxlength="80" required></div>
  <div class="field"><label for="device-name">设备名称</label><input id="device-name" name="name" maxlength="80" required></div>
  <button class="btn" type="submit"><span>创建专属订阅</span><span aria-hidden="true">＋</span></button>
</form>
<div class="subscription"><h3>现有设备</h3>{''.join(rows) or '<p class="lede">尚未创建设备。</p>'}</div>
"""
        self.send_html(HTTPStatus.OK, "Device Access", body)

    def show_connections(self):
        session_id = self.device_session_id()
        if not DEVICE_SESSIONS.valid(session_id):
            self.redirect(PATH_PREFIX + "/devices")
            return
        self.send_html(HTTPStatus.OK, "Pingu 连接管理",
                       connection_view.render(PATH_PREFIX + "/devices", DEVICE_SESSIONS.csrf(session_id)),
                       csp=connection_view.CSP)

    def handle_connection_operation(self, method, path):
        try:
            result = mihomo.controller_request(method, path)
        except mihomo.MihomoError:
            self.send_json(HTTPStatus.SERVICE_UNAVAILABLE, {"error": "Mihomo controller is unavailable"})
            return
        if method == "GET" and path == "/connections":
            result = enrich_connections(result, ws_source_snapshot())
        self.send_json(HTTPStatus.OK, result)

    def handle_device_login(self, params):
        token = (params.get("token", [""])[0] or "").strip()
        if not token_allowed(token):
            self.show_devices("访问密钥无效。")
            return
        session_id, _ = DEVICE_SESSIONS.issue()
        cookie = (
            f"{DEVICE_SESSION_COOKIE}={session_id}; Path={PATH_PREFIX}/devices; "
            f"Max-Age={DEVICE_SESSION_TTL}; Secure; HttpOnly; SameSite=Strict"
        )
        self.redirect(PATH_PREFIX + "/devices", {"Set-Cookie": cookie})

    def handle_device_create(self, params):
        session_id = self.require_device_session(params)
        if not session_id:
            return
        owner = (params.get("owner", [""])[0] or "").strip()
        name = (params.get("name", [""])[0] or "").strip()
        if not owner or not name:
            self.send_text(HTTPStatus.BAD_REQUEST, "owner and device name are required\n")
            return
        template = read_subscription()
        try:
            device_access.validate_device_template(template)
        except ValueError as error:
            self.send_text(HTTPStatus.INTERNAL_SERVER_ERROR, f"{error}\n")
            return
        record, token = DEVICE_REGISTRY.create(owner, name)
        general_url = device_access.subscription_url(token)
        clash_url = device_access.subscription_url(token, fmt="clash")
        try:
            node_text = device_access.build_device_subscription(
                template, token, record["owner"], record["name"]
            ).strip()
            general_qr = device_access.render_qr_svg(general_url)
            clash_qr = device_access.render_qr_svg(clash_url)
        except (ValueError, RuntimeError) as error:
            DEVICE_REGISTRY.revoke(record["id"])
            self.send_text(HTTPStatus.INTERNAL_SERVER_ERROR, f"{error}\n")
            return
        body = f"""
<div class="panel-head"><span class="pill warn">Show once</span></div>
<h1>专属订阅已创建</h1>
<p class="lede">用户：{html.escape(record['owner'])} · 设备：{html.escape(record['name'])}。导入后无需再按网络续签 IP。以下内容仅显示本次，请立即保存。</p>
<div class="subscription">
  <h3>Pingu / 通用客户端订阅链接</h3>
  <div class="subscription-row">
    <div class="qr">{general_qr}</div>
    <div class="link-field">
      <label for="general-link">Pingu 通用订阅链接</label>
      <div class="copy-field"><input id="general-link" readonly aria-label="Pingu 通用订阅链接" value="{html.escape(general_url)}"><button type="button" class="btn secondary" data-copy="general-link" aria-live="polite" disabled>复制</button></div>
      <p class="lede">在 Pingu 或支持 HTTPS 订阅的通用客户端中导入，返回原始 VLESS 节点。</p>
    </div>
  </div>
</div>
<div class="subscription">
  <h3>Clash Verge / Mihomo 订阅链接</h3>
  <div class="subscription-row">
    <div class="qr">{clash_qr}</div>
    <div class="link-field">
      <label for="clash-link">Clash 订阅链接</label>
      <div class="copy-field"><input id="clash-link" readonly aria-label="Clash 订阅链接" value="{html.escape(clash_url)}"><button type="button" class="btn secondary" data-copy="clash-link" aria-live="polite" disabled>复制</button></div>
      <p class="lede">在 Clash Verge、Mihomo 或 Clash Meta 中作为订阅 URL 导入，返回 Clash YAML 配置。</p>
    </div>
  </div>
</div>
<div class="subscription">
  <h3>VLESS 节点链接（直接粘贴导入）</h3>
  <p class="lede">支持直接粘贴节点链接的客户端可使用此文本，无需打开订阅链接。</p>
  <textarea rows="3" readonly aria-label="VLESS 节点链接">{html.escape(node_text)}</textarea>
</div>
<form class="gate-form" method="get" action="{html.escape(PATH_PREFIX)}/devices">
  <button class="btn secondary" type="submit"><span>返回设备管理</span><span aria-hidden="true">←</span></button>
</form>
<script src="{html.escape(PATH_PREFIX)}/devices/copy.js" defer></script>
"""
        self.send_html(HTTPStatus.CREATED, "Device Created", body, csp=COPY_CSP)

    def handle_device_revoke(self, params):
        if not self.require_device_session(params):
            return
        device_id = (params.get("device_id", [""])[0] or "").strip()
        if not DEVICE_REGISTRY.revoke(device_id):
            self.send_text(HTTPStatus.NOT_FOUND, "device not found or already revoked\n")
            return
        self.redirect(PATH_PREFIX + "/devices")

    def handle_device_subscription(self, parsed):
        token = device_access.subscription_token_from_path(parsed.path)
        device = DEVICE_REGISTRY.authenticate(token)
        if not device:
            self.send_text(HTTPStatus.FORBIDDEN, "invalid or revoked device subscription\n")
            return
        params = urllib.parse.parse_qs(parsed.query)
        fmt = (params.get("format", [""])[0] or "").strip().lower()
        if fmt not in ("", "clash"):
            self.send_text(HTTPStatus.BAD_REQUEST, "unsupported subscription format\n")
            return
        try:
            if fmt == "clash":
                subscription = device_access.build_clash_subscription(
                    read_subscription(), token, device["owner"], device["name"]
                )
                content_type = "text/yaml; charset=utf-8"
            else:
                subscription = device_access.build_device_subscription(
                    read_subscription(), token, device["owner"], device["name"]
                )
                content_type = "text/plain; charset=utf-8"
        except ValueError as error:
            self.send_text(HTTPStatus.INTERNAL_SERVER_ERROR, f"{error}\n")
            return
        print(
            json.dumps(
                {
                    "event": "device_subscription_fetch",
                    "device_id": device["id"],
                    "owner": device["owner"],
                    "name": device["name"],
                    "source_ip": str(client_ip_from_headers(self)),
                },
                ensure_ascii=False,
            ),
            flush=True,
        )
        self.send_text(HTTPStatus.OK, subscription, content_type)

    def handle_subscription(self, params):
        if not (request_authorized(self, params) or is_allowlisted(self)):
            self.send_html(
                HTTPStatus.UNAUTHORIZED,
                "Unauthorized",
                """
<div class="panel-head"><span class="pill danger">Request denied</span></div>
<div class="result"><span class="result-mark error" aria-hidden="true">×</span><h1>尚未授权</h1><p class="lede">先为当前网络签发租约，再读取客户端订阅。</p><a class="btn" href="./"><span>前往授权</span><span aria-hidden="true">→</span></a></div>
""",
            )
            return
        subscription = read_subscription()
        if not subscription:
            self.send_text(HTTPStatus.NOT_FOUND, "subscription not configured\n")
            return
        self.send_text(HTTPStatus.OK, subscription)

    def handle_portal_proxy(self, head_only=False):
        backend = http.client.HTTPConnection(
            PORTAL_BACKEND_HOST,
            PORTAL_BACKEND_PORT,
            timeout=PORTAL_PROXY_TIMEOUT,
        )
        try:
            backend.request(
                "HEAD" if head_only else "GET",
                self.path,
                headers={
                    "Host": self.headers.get("Host", ""),
                    "Accept": self.headers.get("Accept", "*/*"),
                    "Accept-Encoding": self.headers.get("Accept-Encoding", "identity"),
                    "X-Forwarded-For": str(client_ip_from_headers(self)),
                    "X-Forwarded-Proto": "https",
                },
            )
            response = backend.getresponse()
            length_header = response.getheader("Content-Length")
            if length_header and int(length_header) > PORTAL_MAX_RESPONSE_BYTES:
                self.send_text(HTTPStatus.BAD_GATEWAY, "portal response too large\n")
                return
            payload = b"" if head_only else response.read(PORTAL_MAX_RESPONSE_BYTES + 1)
            if len(payload) > PORTAL_MAX_RESPONSE_BYTES:
                self.send_text(HTTPStatus.BAD_GATEWAY, "portal response too large\n")
                return

            self.send_response(response.status)
            for key, value in response.getheaders():
                if key.lower() in PORTAL_RESPONSE_HEADERS:
                    self.send_header(key, value)
            if not head_only:
                self.send_header("Content-Length", str(len(payload)))
            elif length_header:
                self.send_header("Content-Length", length_header)
            self.send_header("X-Content-Type-Options", "nosniff")
            self.send_header("Referrer-Policy", "no-referrer")
            self.end_headers()
            if not head_only:
                self.wfile.write(payload)
        except (OSError, http.client.HTTPException, ValueError):
            self.send_text(HTTPStatus.SERVICE_UNAVAILABLE, "portal unavailable\n")
        finally:
            backend.close()

    def handle_ws_proxy(self):
        if not is_websocket_upgrade(self.headers):
            self.send_text(HTTPStatus.NOT_FOUND, "not found\n")
            return
        is_device_path, device_token, device, backend_path = resolve_device_websocket(
            self.path, DEVICE_REGISTRY
        )
        source_ip = ""
        if is_device_path:
            try:
                source_ip = str(client_ip_from_headers(self))
            except ValueError:
                self.send_text(HTTPStatus.BAD_REQUEST, "invalid client ip\n")
                return
            if not device:
                self.send_text(HTTPStatus.FORBIDDEN, "invalid or revoked device\n")
                return
            backend_path = "/"
        else:
            if not is_allowlisted(self):
                self.send_text(HTTPStatus.FORBIDDEN, "forbidden\n")
                return
            # Allowlisted legacy WS origins carry no device, but their real
            # source is still attributed accurately.
            try:
                source_ip = str(client_ip_from_headers(self))
            except ValueError:
                source_ip = ""
        try:
            backend = socket.create_connection((WS_BACKEND_HOST, WS_BACKEND_PORT), timeout=8)
        except OSError as error:
            self.send_text(HTTPStatus.BAD_GATEWAY, f"backend unavailable: {error}\n")
            return
        if device:
            device = DEVICE_REGISTRY.record_connection(device_token, source_ip)
            if not device:
                backend.close()
                self.send_text(HTTPStatus.FORBIDDEN, "revoked device\n")
                return
            print(
                json.dumps(
                    {
                        "event": "device_ws_connect",
                        "device_id": device["id"],
                        "owner": device["owner"],
                        "name": device["name"],
                        "source_ip": source_ip,
                        "connection_count": device["connection_count"],
                    },
                    ensure_ascii=False,
                ),
                flush=True,
            )
        identity_endpoint = backend_endpoint(backend)
        identity_token = (
            register_ws_source(identity_endpoint, source_ip, device)
            if identity_endpoint and source_ip
            else ""
        )
        try:
            lines = [f"{self.command} {backend_path} {self.request_version}\r\n"]
            for key, value in self.headers.items():
                if key.lower() in {"cf-connecting-ip", "x-forwarded-for", "x-real-ip"}:
                    continue
                lines.append(f"{key}: {value}\r\n")
            lines.append(f"X-Forwarded-For: {client_ip_from_headers(self)}\r\n\r\n")
            backend.sendall("".join(lines).encode("iso-8859-1"))
            relay_ws_stream(self.connection, backend)
        finally:
            if identity_token:
                discard_ws_source(identity_endpoint, identity_token)
            try:
                backend.close()
            except OSError:
                pass


class ThreadingTLSServer(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, server_address, handler_class, ssl_context):
        self.ssl_context = ssl_context
        super().__init__(server_address, handler_class)

    def process_request_thread(self, request, client_address):
        tls_request = None
        try:
            request.settimeout(TLS_HANDSHAKE_TIMEOUT)
            tls_request = self.ssl_context.wrap_socket(request, server_side=True)
            tls_request.settimeout(None)
        except (OSError, ssl.SSLError):
            self.shutdown_request(request)
            return
        try:
            self.finish_request(tls_request, client_address)
        except Exception:
            self.handle_error(tls_request, client_address)
        finally:
            self.shutdown_request(tls_request)


def main():
    parse_duration_seconds(DEFAULT_TTL)
    parse_duration_seconds(LEASE_TTL)
    if not read_tokens() and not ALLOWED_EMAILS:
        raise SystemExit(
            "missing PINGU_GATE_TOKENS_FILE/PINGU_GATE_TOKEN_FILE/"
            "PINGU_GATE_TOKENS or PINGU_GATE_ALLOWED_EMAILS"
        )
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.load_cert_chain(certfile=CERT_FILE, keyfile=KEY_FILE)
    httpd = ThreadingTLSServer((LISTEN_HOST, LISTEN_PORT), GateHandler, context)
    print(
        f"pingu-gate listening on {LISTEN_HOST}:{LISTEN_PORT} lease_ttl={LEASE_TTL}",
        flush=True,
    )
    httpd.serve_forever()


if __name__ == "__main__":
    main()
