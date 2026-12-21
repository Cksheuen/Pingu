use super::*;

#[test]
fn resolver_snapshot_skips_pingu_and_scoped_domains() {
    let text = "resolver #1\n nameserver[0] : 127.0.0.1\n port     : 16553\nresolver #2\n domain   : private.test\n nameserver[0] : 10.0.0.2\nresolver #3\n nameserver[0] : 127.0.0.1\n port     : 53\nresolver #4\n nameserver[0] : 192.168.1.1\n";
    assert_eq!(upstreams(text).unwrap(), vec!["udp://127.0.0.1:53"]);
}

#[test]
fn resolver_snapshot_without_another_proxy_escapes_ipv6_zone_for_mihomo() {
    let text = "resolver #1\n nameserver[0] : fe80::1%en0\n nameserver[1] : 192.168.1.1\n if_index : 15 (en0)\n flags    : Request A records, Request AAAA records\n";
    let servers = upstreams(text).unwrap();
    let expected = json!(["udp://[fe80::1%25en0]:53", "udp://192.168.1.1:53"]);
    assert_eq!(json!(servers), expected);
    let mut value = json!({"dns":{
        "nameserver":["system"], "default-nameserver":["system"],
        "direct-nameserver":["system"], "proxy-server-nameserver":["system"]
    }});
    configure_with_servers(&mut value, &servers);
    for key in [
        "default-nameserver",
        "direct-nameserver",
        "proxy-server-nameserver",
    ] {
        assert_eq!(value["dns"][key], expected, "{key}");
    }
}

// ---------------------------------------------------------------------------
// Real `scutil --dns` shapes (addresses from documentation ranges only).
// ---------------------------------------------------------------------------

/// The link's primary resolver block shared by the fixtures.
fn primary_block(addr: &str) -> String {
    format!(
        "resolver #3\n  nameserver[0] : {addr}\n  nameserver[1] : 198.51.100.53\n\
         if_index : 14 (en0)\n  flags    : Request A records, Request AAAA records\n\
         reach    : 0x00020002 (Reachable,Directly Reachable Address)\n"
    )
}

fn scoped_section(addr: &str) -> String {
    format!(
        "\nDNS configuration (for scoped queries)\n\nresolver #1\n\
         nameserver[0] : {addr}\n  if_index : 14 (en0)\n\
         flags    : Scoped, Request A records, Request AAAA records\n"
    )
}

/// (a) CorpLink-style supplemental resolver with match domains, plus the
/// flag-only loopback supplemental proxy seen on real machines. Their
/// appearance/disappearance must not change the primary upstream set.
#[test]
fn supplemental_corporate_and_loopback_resolvers_are_ignored() {
    let primary = primary_block("192.0.2.53");
    let expected = vec!["udp://192.0.2.53:53", "udp://198.51.100.53:53"];

    let without = format!(
        "DNS configuration\n\n{primary}{}\n",
        scoped_section("203.0.113.99")
    );
    assert_eq!(upstreams(&without).unwrap(), expected);

    let supplemental = "\
resolver #1
  nameserver[0] : 127.0.0.1
  port     : 53
  flags    : Supplemental, Request A records, Request AAAA records
  order    : 103600

resolver #2
  domain   : corp.example
  nameserver[0] : 203.0.113.53
  flags    : Supplemental, Request A records
  order    : 1
";
    let with = format!("DNS configuration\n\n{supplemental}{primary}{}\n", scoped_section("203.0.113.99"));
    assert_eq!(upstreams(&with).unwrap(), expected);

    // Changing the supplemental resolver's address changes nothing.
    let changed_supplemental = supplemental.replace("203.0.113.53", "203.0.113.77");
    let changed = format!(
        "DNS configuration\n\n{changed_supplemental}{primary}{}\n",
        scoped_section("203.0.113.99")
    );
    assert_eq!(upstreams(&changed).unwrap(), expected);
}

/// (b) A scoped resolver changing inside the for-scoped-queries section must
/// leave the primary set untouched.
#[test]
fn scoped_resolver_changes_are_ignored() {
    let primary = primary_block("192.0.2.53");
    let expected = vec!["udp://192.0.2.53:53", "udp://198.51.100.53:53"];
    let first = format!("DNS configuration\n\n{primary}{}\n", scoped_section("203.0.113.10"));
    let second = format!("DNS configuration\n\n{primary}{}\n", scoped_section("203.0.113.20"));
    assert_eq!(upstreams(&first).unwrap(), expected);
    assert_eq!(upstreams(&second).unwrap(), expected);
}

/// (c) Pingu's own `127.0.0.1:16553` resolver (Supplemental flag, non-53
/// port) must never be adopted as the upstream.
#[test]
fn pingu_own_loopback_listener_is_ignored() {
    let text = format!(
        "DNS configuration\n\n\
         resolver #1\n  nameserver[0] : 127.0.0.1\n  port     : 16553\n\
         flags    : Supplemental, Request A records, Request AAAA records\n\
         {}\n{}\n",
        primary_block("192.0.2.53"),
        scoped_section("203.0.113.99")
    );
    assert_eq!(
        upstreams(&text).unwrap(),
        vec!["udp://192.0.2.53:53", "udp://198.51.100.53:53"]
    );
}

/// (d) A genuine primary resolver change produces a new upstream set.
#[test]
fn primary_resolver_change_produces_a_new_set() {
    let first = format!(
        "DNS configuration\n\n{}\n{}\n",
        primary_block("192.0.2.53"),
        scoped_section("203.0.113.99")
    );
    let second = format!(
        "DNS configuration\n\n{}\n{}\n",
        primary_block("198.51.100.7"),
        scoped_section("203.0.113.99")
    );
    let first_set = upstreams(&first).unwrap();
    let second_set = upstreams(&second).unwrap();
    assert_eq!(first_set[0], "udp://192.0.2.53:53");
    assert_eq!(second_set[0], "udp://198.51.100.7:53");
    assert_ne!(first_set, second_set);
}

#[test]
fn tun_dns_preserves_internal_policy_and_avoids_system_resolver_recursion() {
    let mut value = json!({"dns":{"nameserver":["system"],"direct-nameserver":["system"],"fake-ip-filter":["+.inner.test"],"nameserver-policy":{"+.inner.test":["10.0.0.53"],"+.v6.inner.test":["fd00::53"],"public.test":["https://dns.google/dns-query#Pingu Proxy"]}}});
    configure_with_servers(&mut value, &["udp://127.0.0.1:53".into()]);
    assert_eq!(
        value["dns"]["nameserver"],
        json!(["https://1.1.1.1/dns-query#Pingu Proxy"])
    );
    assert_eq!(
        value["dns"]["direct-nameserver"],
        json!(["udp://127.0.0.1:53"])
    );
    assert_eq!(value["dns"]["fake-ip-filter"], json!(["+.inner.test"]));
    assert_eq!(
        value["dns"]["nameserver-policy"]["+.inner.test"],
        json!(["10.0.0.53", "udp://127.0.0.1:53"])
    );
    assert_eq!(
        value["dns"]["nameserver-policy"]["+.v6.inner.test"],
        json!(["fd00::53", "udp://127.0.0.1:53"])
    );
    assert_eq!(
        value["dns"]["nameserver-policy"]["public.test"],
        json!(["https://dns.google/dns-query#Pingu Proxy"])
    );
    assert!(value["dns"].get("fallback").is_none());
}
