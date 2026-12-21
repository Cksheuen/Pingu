export interface Node {
  id: string;
  name: string;
  address: string;
  port: number;
  uuid: string;
  flow: string;
  sni: string;
  fingerprint: string;
  public_key: string;
  short_id: string;
  transport: string;
  security: string;
  ws_path: string;
  ws_host: string;
  alpn: string[];
}

export type RuleType = "geosite" | "geoip" | "domain_suffix" | "domain" | "domain_set" | "ip_cidr" | "ip_is_private";
export type Outbound = "direct" | "proxy" | "block";
export type Strategy = "direct" | "proxy";

export interface Rule {
  id: string;
  rule_type: RuleType;
  match_value: string;
  outbound: Outbound;
}

export interface ProxyStatus {
  network_mode: "system" | "tun";
  connected: boolean;
  phase: "disconnected" | "connecting" | "verifying" | "connected" | "switching" | "disconnecting";
  routing_revision: number;
  active_node_name: string | null;
  active_node_id: string | null;
  active_group_id: string | null;
  active_group_name: string | null;
  uptime_seconds: number;
}

export interface LogEntry {
  timestamp: string;
  level: string;
  message: string;
}

export interface RuleGroup {
  id: string;
  name: string;
  rules: Rule[];
  default_strategy: Strategy;
  nameserver_policy: { domain_suffix: string; server?: string; servers?: string[] }[];
  fake_ip_filter: string[];
}

export interface ProxyInfo {
  listen_host: string;
  listen_port: number;
  http_proxy: string;
  socks_proxy: string;
  terminal_commands: string[];
  unset_commands: string[];
}

export interface AiServiceRoute {
  service: string;
  host: string;
  outbound: Outbound | "runtime";
  matched_by: string;
}

export interface NetworkContentCheck {
  id: "egress_ip" | "cloudflare_trace" | "google_content";
  observed_ip: string | null;
}

export interface AiServicePreflight {
  egress_ip: string;
  network_checks: NetworkContentCheck[];
  routes: AiServiceRoute[];
  ready: boolean;
}

export interface GateSettings {
  enabled: boolean;
  configured: boolean;
  endpoint: string;
  last_ip: string | null;
  lease_expires_at: string | null;
  last_error: string | null;
}

export interface GateLease {
  ok: boolean;
  ip: string;
  ttl_seconds: number;
  expires_at: string;
}

export type HostOverrideResolver =
  | "inherit"
  | "system-dns"
  | "local-dns"
  | "remote-dns";

export type HostOverrideOutbound = "inherit" | Outbound;

export type HostOverrideSource =
  | "manual"
  | "runtime_learned"
  | "runtime_fallback";

export interface HostOverride {
  id: string;
  host: string;
  resolver: HostOverrideResolver;
  outbound: HostOverrideOutbound;
  enabled: boolean;
  source: HostOverrideSource;
  reason: string;
  last_verified_at: string | null;
  last_verified_result: string | null;
}

export interface TrafficSnapshot {
  upload_speed: number;
  download_speed: number;
  upload_total: number;
  download_total: number;
}

export interface HostOverrideDraft {
  host: string;
  resolver: HostOverrideResolver;
  outbound: HostOverrideOutbound;
  enabled: boolean;
  reason: string;
}
