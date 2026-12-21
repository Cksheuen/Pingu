use super::*;

fn base() -> Vec<String> {
    vec!["udp://192.168.1.1:53".to_owned()]
}

fn server(last: u8) -> Vec<String> {
    // Documentation-range addresses (TEST-NET) so fixtures never use real DNS.
    vec![format!("udp://198.51.100.{last}:53")]
}

fn changed() -> Vec<String> {
    server(10)
}

fn poll(
    watch: &mut DnsChangeWatch,
    t0: Instant,
    secs: u64,
    baseline: &[String],
    servers: &[String],
    continuity: bool,
) -> Option<DnsDecision> {
    watch.observe(
        t0 + Duration::from_secs(secs),
        Some(baseline),
        Ok(servers.to_vec()),
        continuity,
    )
}

/// Observe at `secs`; if the watch decides to reload, record the attempt with
/// the given outcome. Returns the decision so tests can assert timing.
fn attempt(
    watch: &mut DnsChangeWatch,
    t0: Instant,
    secs: u64,
    baseline: &[String],
    servers: &[String],
    success: bool,
) -> Option<DnsDecision> {
    let decision = poll(watch, t0, secs, baseline, servers, true);
    if let Some(DnsDecision::Reload(now_servers)) = &decision {
        watch.note_attempt(t0 + Duration::from_secs(secs), now_servers, success);
    }
    decision
}

#[test]
fn flapping_set_every_ten_seconds_for_five_minutes_never_reloads() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let a = server(10);
    let b = server(20);
    let mut reloads = 0;
    for secs in (0..=300u64).step_by(10) {
        let servers = if (secs / 10) % 2 == 0 { &a } else { &b };
        if matches!(
            poll(&mut watch, t0, secs, &baseline, servers, true),
            Some(DnsDecision::Reload(_))
        ) {
            reloads += 1;
        }
    }
    assert_eq!(reloads, 0);
}

#[test]
fn stable_set_reloads_once_after_thirty_second_debounce() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let servers = changed();

    assert_eq!(poll(&mut watch, t0, 0, &baseline, &servers, true), None);
    assert_eq!(poll(&mut watch, t0, 29, &baseline, &servers, true), None);
    let decision = poll(&mut watch, t0, 30, &baseline, &servers, true);
    assert!(matches!(decision, Some(DnsDecision::Reload(_))));
    watch.note_attempt(t0 + Duration::from_secs(30), &servers, true);

    // Within the 10-minute rate window the same stable set never refires.
    for secs in [31, 60, 120, 300, 599] {
        assert_eq!(
            poll(&mut watch, t0, secs, &baseline, &servers, true),
            None,
            "must not reload at t={secs}s"
        );
    }
}

#[test]
fn rate_limit_spaces_reloads_ten_minutes_after_the_previous_attempt() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let a = server(10);
    let b = server(20);
    let c = server(30);
    let mut reloads: Vec<(u64, Vec<String>)> = Vec::new();

    // A is first observed at t=0 and settles at t=30 -> first reload.
    assert_eq!(poll(&mut watch, t0, 0, &baseline, &a, true), None);
    let first = attempt(&mut watch, t0, 30, &baseline, &a, true).unwrap();
    if let DnsDecision::Reload(s) = first {
        reloads.push((30, s));
    }

    // B first appears at t=120 and is stable at 150, but the rate gate blocks.
    assert_eq!(poll(&mut watch, t0, 120, &baseline, &b, true), None);
    assert_eq!(poll(&mut watch, t0, 150, &baseline, &b, true), None);
    // C replaces B at t=240; still inside the gate.
    assert_eq!(poll(&mut watch, t0, 240, &baseline, &c, true), None);
    assert_eq!(poll(&mut watch, t0, 270, &baseline, &c, true), None);
    assert_eq!(poll(&mut watch, t0, 629, &baseline, &c, true), None);

    // At exactly 10 minutes after the t=30 attempt the latest stable set C fires.
    let decision = attempt(&mut watch, t0, 630, &baseline, &c, true).unwrap();
    if let DnsDecision::Reload(s) = decision {
        reloads.push((630, s));
    }
    assert_eq!(reloads, vec![(30, a), (630, c)]);
}

#[test]
fn failure_backoff_walks_ten_twenty_forty_sixty_and_caps() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let servers = changed();
    let mut fired_at = Vec::new();

    // Establish the pending window at t=0.
    assert_eq!(poll(&mut watch, t0, 0, &baseline, &servers, true), None);
    // (attempt time) sequence driving each backoff step.
    let attempts = [30u64, 630, 1830, 4230, 7830, 11430];
    for (index, &at) in attempts.iter().enumerate() {
        // A tick one second before the due time must stay silent.
        if at > 30 {
            assert_eq!(
                poll(&mut watch, t0, at - 1, &baseline, &servers, true),
                None,
                "backoff must block at t={}s",
                at - 1
            );
        }
        let decision = attempt(&mut watch, t0, at, &baseline, &servers, false)
            .unwrap_or_else(|| panic!("reload due at t={at}s (attempt {index})"));
        assert!(matches!(decision, DnsDecision::Reload(_)));
        fired_at.push(at);
    }
    assert_eq!(fired_at, vec![30, 630, 1830, 4230, 7830, 11430]);
}

#[test]
fn successful_attempt_resets_failure_backoff_to_ten_minutes() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let servers = changed();

    assert_eq!(poll(&mut watch, t0, 0, &baseline, &servers, true), None);
    // Two failures put the same set on the 20-minute rung.
    assert!(attempt(&mut watch, t0, 30, &baseline, &servers, false).is_some());
    assert!(attempt(&mut watch, t0, 630, &baseline, &servers, false).is_some());
    // The third attempt succeeds; the failure sequence resets.
    assert!(attempt(&mut watch, t0, 1830, &baseline, &servers, true).is_some());
    // The global rate interval still spaces the next attempt by 10 minutes.
    assert_eq!(poll(&mut watch, t0, 2429, &baseline, &servers, true), None);
    assert!(attempt(&mut watch, t0, 2430, &baseline, &servers, false).is_some());
    // A fresh failure sequence starts at 10 minutes, not 20.
    assert_eq!(poll(&mut watch, t0, 3029, &baseline, &servers, true), None);
    assert!(matches!(
        poll(&mut watch, t0, 3030, &baseline, &servers, true),
        Some(DnsDecision::Reload(_))
    ));
}

#[test]
fn changing_the_set_resets_failure_backoff() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let a = server(10);
    let b = server(20);

    // A reaches the 40-minute rung after three failures.
    assert_eq!(poll(&mut watch, t0, 0, &baseline, &a, true), None);
    assert!(attempt(&mut watch, t0, 30, &baseline, &a, false).is_some());
    assert!(attempt(&mut watch, t0, 630, &baseline, &a, false).is_some());
    assert!(attempt(&mut watch, t0, 1830, &baseline, &a, false).is_some());
    assert_eq!(poll(&mut watch, t0, 4229, &baseline, &a, true), None);

    // B replaces A at t=2000; its first attempt is gated by the global
    // 10-minute spacing from the t=1830 attempt, then starts backoff at 10m.
    assert_eq!(poll(&mut watch, t0, 2000, &baseline, &b, true), None);
    assert_eq!(poll(&mut watch, t0, 2030, &baseline, &b, true), None);
    assert!(attempt(&mut watch, t0, 2430, &baseline, &b, false).is_some());
    assert_eq!(poll(&mut watch, t0, 3029, &baseline, &b, true), None);
    assert!(matches!(
        poll(&mut watch, t0, 3030, &baseline, &b, true),
        Some(DnsDecision::Reload(_))
    ));
}

#[test]
fn notify_mode_announces_each_stable_set_once() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let first = changed();
    let second = server(20);

    assert_eq!(poll(&mut watch, t0, 0, &baseline, &first, false), None);
    assert_eq!(poll(&mut watch, t0, 29, &baseline, &first, false), None);
    assert_eq!(
        poll(&mut watch, t0, 30, &baseline, &first, false),
        Some(DnsDecision::Notify(first.clone()))
    );
    assert_eq!(poll(&mut watch, t0, 300, &baseline, &first, false), None);

    // A different stable set is announced once after its own debounce.
    assert_eq!(poll(&mut watch, t0, 301, &baseline, &second, false), None);
    assert_eq!(
        poll(&mut watch, t0, 331, &baseline, &second, false),
        Some(DnsDecision::Notify(second.clone()))
    );
    assert_eq!(poll(&mut watch, t0, 900, &baseline, &second, false), None);
}

#[test]
fn returning_to_baseline_rearms_notification_but_keeps_rate_clock() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    let servers = changed();

    assert_eq!(poll(&mut watch, t0, 0, &baseline, &servers, true), None);
    assert!(attempt(&mut watch, t0, 30, &baseline, &servers, true).is_some());
    // Observation returns to the baked set: change memory clears, attempt clock
    // survives.
    assert_eq!(poll(&mut watch, t0, 100, &baseline, &baseline, true), None);
    assert_eq!(poll(&mut watch, t0, 101, &baseline, &servers, true), None);
    assert_eq!(poll(&mut watch, t0, 131, &baseline, &servers, true), None);
    assert_eq!(poll(&mut watch, t0, 629, &baseline, &servers, true), None);
    assert!(matches!(
        poll(&mut watch, t0, 630, &baseline, &servers, true),
        Some(DnsDecision::Reload(_))
    ));
}

#[test]
fn error_observations_restart_the_debounce_window() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();

    assert_eq!(
        watch.observe(t0, Some(&baseline), Err("no resolver".into()), true),
        None
    );
    assert_eq!(poll(&mut watch, t0, 1, &baseline, &changed(), true), None);
    assert_eq!(
        watch.observe(
            t0 + Duration::from_secs(3),
            Some(&baseline),
            Err("mid-switch".into()),
            true
        ),
        None
    );
    // The error discarded the t=1 pending window; the stable run restarts.
    assert_eq!(poll(&mut watch, t0, 4, &baseline, &changed(), true), None);
    assert_eq!(poll(&mut watch, t0, 33, &baseline, &changed(), true), None);
    assert!(matches!(
        poll(&mut watch, t0, 34, &baseline, &changed(), true),
        Some(DnsDecision::Reload(_))
    ));
}

#[test]
fn unchanged_dns_never_acts() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    for secs in [0, 2, 15, 30, 60, 600] {
        assert_eq!(poll(&mut watch, t0, secs, &baseline, &baseline, true), None);
        assert_eq!(poll(&mut watch, t0, secs, &baseline, &baseline, false), None);
    }
}

#[test]
fn full_reset_clears_rate_and_outdated_latch() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    assert!(watch.outdated_notice_due());
    assert!(!watch.outdated_notice_due());
    assert_eq!(poll(&mut watch, t0, 0, &baseline, &changed(), true), None);
    assert!(attempt(&mut watch, t0, 30, &baseline, &changed(), true).is_some());
    watch.reset();
    assert!(watch.outdated_notice_due());
    // A fresh connect's first stable set is not gated by the old attempt.
    assert_eq!(poll(&mut watch, t0, 100, &baseline, &changed(), true), None);
    assert!(matches!(
        poll(&mut watch, t0, 130, &baseline, &changed(), true),
        Some(DnsDecision::Reload(_))
    ));
}

#[test]
fn baseline_none_performs_full_reset() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();
    assert_eq!(poll(&mut watch, t0, 0, &baseline, &changed(), true), None);
    assert!(attempt(&mut watch, t0, 30, &baseline, &changed(), true).is_some());
    assert!(watch.observe(t0, None, Ok(changed()), true).is_none());
    assert!(watch.outdated_notice_due());
}

#[test]
fn scope_change_full_resets_even_without_a_stopped_tick() {
    let mut watch = DnsChangeWatch::new();
    let t0 = Instant::now();
    let baseline = base();

    // First connect: a reload already happened at t=30, so the 10-minute
    // gate would block another attempt well past t=30.
    watch.note_scope(Some("connect-1"));
    assert_eq!(poll(&mut watch, t0, 0, &baseline, &changed(), true), None);
    assert!(attempt(&mut watch, t0, 30, &baseline, &changed(), true).is_some());

    // Reconnect inside the poll interval: new scope, no stopped observation.
    watch.note_scope(Some("connect-2"));
    // The outdated latch is re-armed for the new connect.
    assert!(watch.outdated_notice_due());
    assert!(!watch.outdated_notice_due());

    // The debounce starts fresh: the same stable set reloads 30 s after the
    // new connect rather than waiting out the old attempt's 10-minute gate.
    assert_eq!(poll(&mut watch, t0, 40, &baseline, &changed(), true), None);
    assert_eq!(poll(&mut watch, t0, 69, &baseline, &changed(), true), None);
    assert!(matches!(
        poll(&mut watch, t0, 70, &baseline, &changed(), true),
        Some(DnsDecision::Reload(_))
    ));

    // An unchanged scope (in-place reload) must not reset anything.
    watch.note_scope(Some("connect-2"));
    assert!(!watch.outdated_notice_due());
}
