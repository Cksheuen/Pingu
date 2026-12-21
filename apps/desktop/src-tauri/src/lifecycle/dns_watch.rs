//! Pure scheduler for system-DNS changes observed while TUN is connected.
//!
//! No I/O or clock access: the caller passes the current [`Instant`] and the
//! observed upstream set on every poll. A changed set must stay identical for
//! [`DNS_DEBOUNCE`] before it becomes a decision.
//!
//! Two operating modes are selected by the running core's fake-IP continuity
//! capability:
//! - without it, a stable set is announced once (the user reconnects);
//! - with it, a stable set triggers an automatic in-place reload, throttled to
//!   at most one attempt per [`DNS_RELOAD_INTERVAL`], with exponential backoff
//!   for repeated failures of the same set.
//!
//! The rate/backoff clock survives an observation that returns to the baseline
//! (a post-reload baseline move must not reopen the 10-minute gate); only
//! [`DnsChangeWatch::reset`] on disconnect clears it.

use std::time::{Duration, Instant};

pub(crate) const DNS_DEBOUNCE: Duration = Duration::from_secs(30);
/// Minimum spacing between automatic reload *attempts* after the first.
pub(crate) const DNS_RELOAD_INTERVAL: Duration = Duration::from_secs(600);
/// Consecutive-failure backoff for one unchanged set: 10, 20, 40, then 60
/// minutes capped.
const DNS_FAILURE_BACKOFF: [Duration; 4] = [
    Duration::from_secs(600),
    Duration::from_secs(1200),
    Duration::from_secs(2400),
    Duration::from_secs(3600),
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DnsDecision {
    /// Continuity gate closed: tell the user to reconnect.
    Notify(Vec<String>),
    /// Continuity gate open: reload the given stable set now.
    Reload(Vec<String>),
}

#[derive(Debug, Default)]
pub(crate) struct DnsChangeWatch {
    /// Connect identity bound to this watch. A fresh UUID per connect and
    /// unchanged by in-place reloads; a mismatch forces a full reset even
    /// when no stopped tick was observed between disconnect and reconnect.
    controller_scope: Option<String>,
    pending: Option<PendingChange>,
    /// Stable changed set already announced in notify mode.
    announced: Option<Vec<String>>,
    /// One-shot advisory that the running core lacks continuity, per connect.
    outdated_notice: bool,
    /// Instant of the previous automatic reload attempt.
    last_attempt: Option<Instant>,
    /// Consecutive failed attempts for [`Self::active_set`].
    failure_step: u32,
    active_set: Option<Vec<String>>,
}

#[derive(Debug)]
struct PendingChange {
    servers: Vec<String>,
    first_seen: Instant,
}

impl DnsChangeWatch {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Returns the decision for this poll, or None while the observation is
    /// unchanged, flapping, not yet due, or already handled.
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        baseline: Option<&[String]>,
        observed: Result<Vec<String>, String>,
        continuity: bool,
    ) -> Option<DnsDecision> {
        let Some(baseline) = baseline else {
            // Not connected in TUN mode (or no baked snapshot): full reset.
            self.reset();
            return None;
        };
        let servers = match observed {
            Ok(servers) => servers,
            Err(_) => {
                // No resolver yet, e.g. mid-switch: the window restarts once a
                // usable observation returns. Rate/backoff state is untouched.
                self.pending = None;
                return None;
            }
        };
        if servers.as_slice() == baseline {
            // Returned to the baked set (including a successful reload whose
            // new baseline equals the applied set): re-arm notifications and
            // failure backoff, but preserve the attempt clock so the 10-minute
            // rate limit cannot be bypassed by a baseline move.
            self.clear_change_memory();
            return None;
        }
        match &self.pending {
            Some(pending) if pending.servers == servers => {
                if now.duration_since(pending.first_seen) < DNS_DEBOUNCE {
                    return None;
                }
            }
            _ => {
                self.pending = Some(PendingChange {
                    servers: servers.clone(),
                    first_seen: now,
                });
                return None;
            }
        }

        if !continuity {
            if self.announced.as_deref() == Some(servers.as_slice()) {
                return None;
            }
            self.announced = Some(servers.clone());
            return Some(DnsDecision::Notify(servers));
        }
        if !self.reload_due(now, &servers) {
            return None;
        }
        Some(DnsDecision::Reload(servers))
    }

    /// Record the outcome of an automatic reload attempt. Called exactly once
    /// for every [`DnsDecision::Reload`] returned by [`Self::observe`].
    pub(crate) fn note_attempt(&mut self, now: Instant, servers: &[String], success: bool) {
        self.last_attempt = Some(now);
        if success {
            self.failure_step = 0;
            self.active_set = None;
        } else if self.active_set.as_deref() == Some(servers) {
            self.failure_step =
                (self.failure_step + 1).min(DNS_FAILURE_BACKOFF.len() as u32);
        } else {
            // A different set starts the exponential sequence again.
            self.failure_step = 1;
            self.active_set = Some(servers.to_vec());
        }
    }

    /// Bind the watch to the active connect's controller scope. The scope is
    /// a fresh UUID per connect and is untouched by in-place reloads, so a
    /// mismatch detects a reconnect even when no stopped tick was observed
    /// (disconnect+connect inside one user phase or poll interval). The full
    /// reset clears the stale attempt clock, debounce window and latches.
    pub(crate) fn note_scope(&mut self, scope: Option<&str>) {
        if self.controller_scope.as_deref() == scope {
            return;
        }
        self.reset();
        self.controller_scope = scope.map(str::to_owned);
    }

    /// True exactly once per connection while the core lacks continuity.
    pub(crate) fn outdated_notice_due(&mut self) -> bool {
        if self.outdated_notice {
            false
        } else {
            self.outdated_notice = true;
            true
        }
    }

    fn reload_due(&self, now: Instant, servers: &[String]) -> bool {
        let Some(last) = self.last_attempt else {
            // First reload after connect may fire once the debounce passes.
            return true;
        };
        let elapsed = now.duration_since(last);
        let required = if self.active_set.as_deref() == Some(servers) && self.failure_step > 0 {
            let index = (self.failure_step - 1)
                .min(DNS_FAILURE_BACKOFF.len() as u32 - 1) as usize;
            DNS_FAILURE_BACKOFF[index]
        } else {
            DNS_RELOAD_INTERVAL
        };
        elapsed >= required
    }

    /// Clear set-specific memory without touching the attempt clock.
    fn clear_change_memory(&mut self) {
        self.pending = None;
        self.announced = None;
        self.failure_step = 0;
        self.active_set = None;
    }

    /// Full reset on disconnect / system-proxy mode so a reconnect starts a
    /// fresh debounce, rate window and backoff sequence.
    pub(crate) fn reset(&mut self) {
        self.controller_scope = None;
        self.pending = None;
        self.announced = None;
        self.outdated_notice = false;
        self.last_attempt = None;
        self.failure_step = 0;
        self.active_set = None;
    }
}

#[cfg(test)]
mod tests;
