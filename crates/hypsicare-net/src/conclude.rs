//! Conclusion logic of the guided test: from measurements to localised [`Finding`]s.
//!
//! The rules are deliberately simple and documented so the result is explainable:
//!
//! | observation | conclusion |
//! |---|---|
//! | gateway loses probes or has outages | **local link / gateway** |
//! | gateway fine, a resolver times out / fails | **DNS** (all resolvers failing vs. one of several) |
//! | gateway and DNS fine, destination probes lost | **upstream path or destination** (not separable with one target) |
//! | destination reachable but TLS or HTTP stage fails | **destination service** (certificate, TLS, HTTP) |
//! | everything answers | no fault observed *in this window* (never "network OK") |
//!
//! Confidence is `Verified` only when the sample is large enough ([`MIN_PROBES_FOR_VERIFIED`]) and a second,
//! independent observation agrees; otherwise `Suspected`/`Uncertain`. Known confounders (routers that
//! rate-limit ICMP to themselves, a DNS stub that answers from cache) are called out in the summary.

use crate::dns::DnsOutcome;
use crate::guided::{GuidedReport, ProbeRun};
use crate::stages::{Stage, StageStatus};
use crate::util::counted;
use hypsicare_core::{Confidence, Evidence, Finding, MetricId, Novelty, Reading, Severity, TimeRange};

/// Loss at or above this percentage is a problem.
pub const LOSS_BAD_PCT: f64 = 5.0;
/// Loss above this percentage is worth a mention.
pub const LOSS_WARN_PCT: f64 = 1.0;
/// Fewer probes than this can never support a `Verified` conclusion.
pub const MIN_PROBES_FOR_VERIFIED: u64 = 20;
/// Gateway round trips above this (average) suggest a congested or weak local link.
pub const GATEWAY_RTT_WARN_MS: f64 = 30.0;
/// Jitter above this on any target is reported.
pub const JITTER_WARN_MS: f64 = 30.0;
/// A resolver failing at least this share of queries counts as failing.
pub const DNS_FAIL_BAD_PCT: f64 = 20.0;

fn loss(r: &ProbeRun) -> Option<f64> {
    r.summary.loss_pct.value().copied()
}

fn is_bad(r: &ProbeRun) -> bool {
    loss(r).is_some_and(|l| l >= LOSS_BAD_PCT) || !r.outages.is_empty()
}

fn fmt_opt(v: Option<&f64>, unit: &str) -> String {
    v.map_or_else(|| "n/a".to_string(), |x| format!("{x:.1}{unit}"))
}

fn describe(label: &str, r: &ProbeRun) -> String {
    format!(
        "{label} {} via {}: {} sent, {} answered, loss {}, rtt avg {} p95 {} max {}, jitter {}, {}{}",
        r.address,
        r.method.label(),
        r.summary.sent,
        r.summary.received,
        fmt_opt(r.summary.loss_pct.value(), " %"),
        fmt_opt(r.summary.avg_ms.value(), " ms"),
        fmt_opt(r.summary.p95_ms.value(), " ms"),
        fmt_opt(r.summary.max_ms.value(), " ms"),
        fmt_opt(r.summary.jitter_ms.value(), " ms"),
        counted(r.outages.len() as u64, "outage", "outages"),
        if r.refused > 0 {
            format!(", {} answered by TCP reset (host up, port closed)", r.refused)
        } else {
            String::new()
        },
    )
}

/// `P(X < k)` for `X ~ Binomial(n, p)`, summed in log space so large `n` neither underflows nor overflows.
fn binomial_below(n: u64, p: f64, k: u64) -> f64 {
    if n == 0 || k == 0 {
        return 0.0;
    }
    if !(p > 0.0 && p < 1.0) {
        return if p <= 0.0 { 1.0 } else { 0.0 };
    }
    let (lp, lq) = (p.ln(), (1.0 - p).ln());
    let mut ln_pmf = n as f64 * lq; // pmf(0)
    let mut total = 0.0;
    for i in 0..k.min(n + 1) {
        total += ln_pmf.exp();
        ln_pmf += ((n - i) as f64 / (i + 1) as f64).ln() + lp - lq;
    }
    total.min(1.0)
}

/// What a run of this size can and cannot tell about packet loss: the loss resolved by one lost probe, and how
/// often a link that really lost [`LOSS_BAD_PCT`] would still stay below the problem threshold by chance.
fn resolution_note(r: &ProbeRun) -> String {
    let n = r.summary.sent;
    if n == 0 {
        return String::new();
    }
    let k = ((LOSS_BAD_PCT / 100.0) * n as f64).ceil().max(1.0) as u64;
    let miss = binomial_below(n, LOSS_BAD_PCT / 100.0, k) * 100.0;
    format!(
        " With {} one lost probe is {:.1} % of the run, so smaller loss rates cannot be resolved; a link that really lost {LOSS_BAD_PCT} % of its packets would still look below that threshold in about {miss:.0} % of runs of this size.",
        counted(n, "probe", "probes"),
        100.0 / n as f64
    )
}

/// Local failures of a probe series: probes that failed with a routing or send error instead of timing out.
fn local_errors_note(r: &ProbeRun) -> String {
    if r.unreachable == 0 && r.local_errors.is_empty() {
        return String::new();
    }
    format!(
        " {} failed locally with: {}. A probe that failed on this host (routing, firewall, buffer space) says nothing about packet loss on the network.",
        if r.unreachable > 0 { counted(r.unreachable, "probe", "probes") } else { "Some probes".to_string() },
        r.local_errors.join("; ")
    )
}

/// `true` when local or routing errors account for every lost probe of the run.
fn local_errors_explain_loss(r: &ProbeRun) -> bool {
    let lost = r.summary.sent.saturating_sub(r.summary.received);
    r.unreachable > 0 && r.unreachable >= lost
}

fn range(rep: &GuidedReport) -> TimeRange {
    TimeRange::new(rep.started.wall_ms, rep.ended.wall_ms.max(rep.started.wall_ms + 1))
}

fn evidence(rep: &GuidedReport, description: String, metric: &str) -> Evidence {
    Evidence {
        description,
        events: Vec::new(),
        metrics: vec![(MetricId::new(metric), range(rep))],
        test: Some(rep.run.clone()),
    }
}

/// One piece of evidence from several measurements, each with its metric. It links to the first of them.
fn joined_evidence(rep: &GuidedReport, parts: &[(&str, String)]) -> Evidence {
    let text = parts.iter().map(|(_, text)| text.as_str()).collect::<Vec<_>>().join("; ");
    evidence(rep, text, parts.first().map_or("net.guided.gateway.rtt", |(metric, _)| *metric))
}

/// What the gateway did in a run that lost probes, as a sentence.
fn gateway_silence(g: &ProbeRun) -> &'static str {
    if g.summary.received == 0 {
        "The gateway did not answer any probe."
    } else if g.outages.iter().any(|o| o.ongoing) {
        "The gateway stopped answering."
    } else if !g.outages.is_empty() {
        "The gateway stopped answering for a time."
    } else {
        "The gateway did not answer all probes."
    }
}

fn finding(
    id: &str,
    title: &str,
    confidence: Confidence,
    severity: Severity,
    summary: String,
    evidence: Vec<Evidence>,
) -> Finding {
    Finding {
        id: id.to_string(),
        title: title.to_string(),
        confidence,
        severity,
        summary,
        evidence,
        missing: Vec::new(),
        next_tests: Vec::new(),
        novelty: Novelty::New,
    }
}

/// Derives findings from a completed (or cancelled) run. Always returns at least one finding.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn conclude(rep: &GuidedReport) -> Vec<Finding> {
    let mut out: Vec<Finding> = Vec::new();
    let mut missing: Vec<String> = Vec::new();

    let gw = rep.gateway.value();
    let dst = rep.destination.value();
    let stages = rep.stages.value();
    if let Some(m) = rep.gateway.missing_reason() {
        missing.push(format!("gateway not probed: {}", m.detail));
    }
    if let Some(m) = &rep.dns_unavailable {
        missing.push(format!("DNS not probed: {}", m.detail));
    }
    if let Some(m) = rep.destination.missing_reason().filter(|m| m.kind != hypsicare_core::Unavailable::NotPresent) {
        missing.push(format!("destination not probed: {}", m.detail));
    }
    for r in gw.into_iter().chain(dst) {
        if r.method == crate::probe::ProbeMethodUsed::IcmpDgram {
            continue;
        }
        if r.method_note.contains("not permitted") || r.method_note.contains("unavailable") {
            missing.push(format!("{}: {}", r.address, r.method_note));
        }
    }
    if rep.cancelled {
        missing.push("the test was cancelled before the planned duration; results cover a shorter window".to_string());
    }
    if dst.is_some() {
        missing.push("only one external destination was tested, so a fault upstream of the gateway cannot be told apart from a fault at the destination".to_string());
    }

    // The gateway counts as "not probed" when there is no series or it sent nothing; every gateway-dependent
    // conclusion below then degrades to `Suspected` and says so, instead of silently being skipped.
    let gw_unknown = gw.is_none_or(|r| r.summary.sent == 0);
    let gw_bad = !gw_unknown && gw.is_some_and(is_bad);
    let gw_ok = !gw_unknown && !gw_bad;
    let dst_probe_bad = dst.is_some_and(is_bad);
    let dst_stage_fail = stages.and_then(|s| s.failed_stage);
    let resolver_fail_pct = |r: &crate::guided::ResolverReport| -> Option<f64> {
        (r.queries > 0).then(|| (r.queries - r.answered) as f64 / r.queries as f64 * 100.0)
    };
    let failing_resolvers: Vec<_> = rep
        .resolvers
        .iter()
        .filter(|r| resolver_fail_pct(r).is_some_and(|p| p >= DNS_FAIL_BAD_PCT) || !r.outages.is_empty())
        .collect();
    let all_resolvers_failing = !rep.resolvers.is_empty() && failing_resolvers.len() == rep.resolvers.len();
    let dns_stage_failed = dst_stage_fail == Some(Stage::Dns);
    // Resolvers beyond the gateway that answered cleanly are independent proof that traffic crosses it.
    let healthy_offlink_resolver = rep.resolvers.iter().any(|r| {
        r.via_gateway
            && r.queries >= 3
            && r.outages.is_empty()
            && resolver_fail_pct(r).is_some_and(|p| p < DNS_FAIL_BAD_PCT)
    });
    // The name did not resolve although the resolvers themselves answered: the *name* is wrong, not the DNS.
    let name_missing = dns_stage_failed
        && failing_resolvers.is_empty()
        && stages.is_some_and(|s| {
            s.dns_attempts.last().is_some_and(|a| matches!(a.outcome, DnsOutcome::NxDomain | DnsOutcome::NoData))
        });
    // With no queryable resolver there is nothing to compare the stage failure against: that is "DNS not probed",
    // handled separately below, never a verified resolver fault.
    let dns_total_failure = all_resolvers_failing
        || (dns_stage_failed && !name_missing && failing_resolvers.is_empty() && !rep.resolvers.is_empty());
    let gw_note =
        if gw_unknown { " The gateway could not be probed, so a local-link fault cannot be ruled out." } else { "" };
    let http_status = stages.and_then(|s| s.http_status);
    let server_error = http_status.filter(|c| (500..600).contains(c));

    // ---- primary conclusion ---------------------------------------------------------------------------------
    let mut primary: Option<Finding> = None;
    if gw_bad {
        let g = gw.expect("gw_bad implies gateway data");
        let others_bad =
            dst_probe_bad || (dst_stage_fail.is_some() && !dns_stage_failed) || !failing_resolvers.is_empty();
        let dst_flows = dst.is_some_and(|d| !is_bad(d) && d.summary.received > 0);
        // A TLS or HTTP failure still proves packets crossed the gateway; a failed TCP connect does not.
        let others_fine = ((dst_flows && failing_resolvers.is_empty()) || healthy_offlink_resolver)
            && !dst_probe_bad
            && dst_stage_fail != Some(Stage::Tcp);
        let big = g.summary.sent >= MIN_PROBES_FOR_VERIFIED;
        if others_fine {
            let mut f = finding(
                "net.guided.gateway_probe_loss_only",
                "Gateway probes were lost, but traffic through the gateway worked",
                Confidence::Uncertain,
                Severity::Notice,
                format!(
                    "Probes addressed to the gateway itself were lost, yet {} answered normally through it. Many routers rate-limit or ignore probes to their own address (a TCP probe to a filtered port looks exactly like loss), so this is probably not a real link problem.",
                    if dst_flows { "the destination and DNS" } else { "an off-link DNS resolver" }
                ),
                vec![evidence(rep, describe("Gateway", g), "net.guided.gateway.rtt")],
            );
            f.next_tests.push("Repeat with the TCP probe method (set probe_method to Tcp) to see whether the gateway answers differently".to_string());
            primary = Some(f);
        } else {
            let conf = if big && others_bad { Confidence::Verified } else { Confidence::Suspected };
            let mut f = finding(
                "net.guided.local_link",
                "Problem on the local link or gateway",
                conf,
                if loss(g).is_some_and(|l| l >= 50.0) || g.outages.iter().any(|o| o.ongoing) {
                    Severity::Error
                } else {
                    Severity::Warning
                },
                format!(
                    "{} {}Check the cable or Wi-Fi signal, the router, and the NIC/driver before looking further out.",
                    gateway_silence(g),
                    if others_bad {
                        "Traffic beyond the gateway failed during the same period, which is consistent with a local fault. "
                    } else {
                        ""
                    }
                ),
                vec![evidence(rep, describe("Gateway", g), "net.guided.gateway.rtt")],
            );
            f.next_tests.push(
                "Compare against a wired connection (or a different Wi-Fi band) to separate cable/radio from router"
                    .to_string(),
            );
            f.next_tests.push(
                "Turn on the network monitor to correlate dropouts with link-down, driver-reset and service events"
                    .to_string(),
            );
            primary = Some(f);
        }
    } else if (gw_ok || gw_unknown) && dns_total_failure {
        let ev: Vec<Evidence> = failing_resolvers
            .iter()
            .map(|r| {
                evidence(
                    rep,
                    format!(
                        "resolver {}: {}, {} answered, {}, {}, avg {}",
                        r.server,
                        counted(r.queries, "query", "queries"),
                        r.answered,
                        counted(r.timeouts, "timeout", "timeouts"),
                        counted(r.failures, "failure", "failures"),
                        fmt_opt(r.summary.avg_ms.value(), " ms")
                    ),
                    "net.guided.dns.resolve_time",
                )
            })
            .collect();
        let stub_only = rep.resolvers.iter().all(|r| r.is_local_stub);
        let enough = rep.resolvers.iter().map(|r| r.queries).sum::<u64>() >= 5 && all_resolvers_failing;
        let stage_detail = stages.map_or_else(String::new, |s| s.stage(Stage::Dns).detail.clone());
        let mut f = finding(
            "net.guided.dns",
            if gw_ok {
                "DNS resolution is failing while the local link is fine"
            } else {
                "DNS resolution is failing (local link not probed)"
            },
            if enough && gw_ok { Confidence::Verified } else { Confidence::Suspected },
            Severity::Error,
            format!(
                "{}{}. {}Names will not load{}.{gw_note}",
                if all_resolvers_failing {
                    "Every configured resolver failed to answer reliably".to_string()
                } else {
                    "Resolving the destination name failed although the resolvers answered probes".to_string()
                },
                if gw_ok { " while the gateway answered normally" } else { "" },
                if stub_only {
                    "Only the local stub resolver was reachable to probe, so the fault may be the stub's upstream. "
                } else {
                    ""
                },
                if gw_ok { " even though the connection itself is up" } else { "" },
            ),
            if ev.is_empty() {
                vec![evidence(
                    rep,
                    format!("destination name resolution failed: {stage_detail}"),
                    "net.guided.dns.resolve_time",
                )]
            } else {
                ev
            },
        );
        f.next_tests.push("Try a different resolver (for example the router's address or another provider) via the dns_servers setting".to_string());
        if gw_unknown {
            f.next_tests.push(
                "Run the test again with a gateway override so the local link can be told apart from DNS".to_string(),
            );
        }
        primary = Some(f);
    } else if !failing_resolvers.is_empty() && !rep.resolvers.is_empty() && (gw_ok || gw_unknown) {
        let list = failing_resolvers.iter().map(|r| r.server.to_string()).collect::<Vec<_>>().join(", ");
        primary = Some(finding(
            "net.guided.dns_partial",
            "Some configured DNS servers are failing",
            if gw_ok { Confidence::Verified } else { Confidence::Suspected },
            Severity::Warning,
            format!(
                "{} of {} configured resolvers failed at least {DNS_FAIL_BAD_PCT} % of queries or had outages: {list}. Resolution still works through the others but may be slow when the OS tries a failing server first.{gw_note}",
                failing_resolvers.len(),
                rep.resolvers.len()
            ),
            failing_resolvers
                .iter()
                .map(|r| {
                    evidence(
                        rep,
                        format!(
                            "resolver {}: {}, {}, {}",
                            r.server,
                            counted(r.queries, "query", "queries"),
                            counted(r.timeouts, "timeout", "timeouts"),
                            counted(r.failures, "failure", "failures")
                        ),
                        "net.guided.dns.resolve_time",
                    )
                })
                .collect(),
        ));
    } else if name_missing {
        let host = stages.map_or("", |s| s.host.as_str());
        let outcome = stages
            .and_then(|s| s.dns_attempts.last())
            .map_or_else(String::new, |a| format!("{:?} from {}", a.outcome, a.server));
        primary = Some(finding(
            "net.guided.destination_name_not_found",
            "The destination name does not exist",
            Confidence::Verified,
            Severity::Warning,
            format!(
                "The configured resolvers answered normally, but they report that `{host}` has no address. Check the spelling of the destination; this is not a network or resolver fault."
            ),
            vec![evidence(rep, format!("DNS stage for `{host}`: {outcome}"), "net.guided.destination.stage")],
        ));
    } else if dns_stage_failed && rep.resolvers.is_empty() && !gw_bad {
        let detail = stages.map_or_else(String::new, |s| s.stage(Stage::Dns).detail.clone());
        let why = rep.dns_unavailable.as_ref().map_or(String::new(), |m| format!(" ({})", m.detail));
        let mut f = finding(
            "net.guided.dns_not_probed",
            "The destination name could not be resolved and no DNS server could be queried",
            Confidence::Uncertain,
            Severity::Warning,
            format!(
                "Resolving the destination name failed but no resolver was available to probe{why}, so a DNS fault cannot be told apart from a configuration problem."
            ),
            vec![evidence(rep, format!("DNS stage: {detail}"), "net.guided.destination.stage")],
        );
        f.next_tests.push(
            "Supply a resolver explicitly via the dns_servers setting, or check the resolver configuration".to_string(),
        );
        primary = Some(f);
    } else if dst_probe_bad && (gw_ok || gw_unknown) {
        let d = dst.expect("dst_probe_bad implies destination data");
        let refused_only = d.refused > 0 && d.refused == d.summary.received;
        let mut f = finding(
            "net.guided.upstream_or_destination",
            "Destination unreachable or lossy beyond your gateway",
            if gw_ok && d.summary.sent >= MIN_PROBES_FOR_VERIFIED && !local_errors_explain_loss(d) {
                Confidence::Suspected
            } else {
                Confidence::Uncertain
            },
            if loss(d).is_some_and(|l| l >= 50.0) || d.outages.iter().any(|o| o.ongoing) {
                Severity::Error
            } else {
                Severity::Warning
            },
            if local_errors_explain_loss(d) {
                format!(
                    "The destination could not be reached from this host.{} This points at this machine's routing, VPN or firewall rather than at the ISP or a transit network.",
                    local_errors_note(d)
                )
            } else if gw_ok {
                format!(
                    "The gateway and DNS were healthy but the destination lost probes. The fault is past your router: your ISP, a transit network, or the destination itself. One destination cannot separate those.{}{}",
                    local_errors_note(d),
                    resolution_note(d)
                )
            } else {
                format!(
                    "The destination lost probes and DNS {}. The fault may be your local link, your ISP, a transit network or the destination itself.{gw_note}{}",
                    if rep.resolvers.is_empty() { "was not probed" } else { "did not point to a resolver fault" },
                    local_errors_note(d),
                )
            },
            vec![evidence(rep, describe("Destination", d), "net.guided.destination.rtt")],
        );
        if refused_only {
            f.summary
                .push_str(" Every answer was a TCP reset, so the host is up but nothing listens on the probed port.");
        }
        f.next_tests.push("Test a second, unrelated destination: if it is also lossy the problem is your uplink/ISP; if not, it is that destination".to_string());
        primary = Some(f);
    } else if let (Some(st), true) = (stages, dst_stage_fail.is_some_and(|s| s != Stage::Dns) && (gw_ok || gw_unknown))
    {
        let failed = st.failed_stage.expect("checked");
        let res = st.stage(failed);
        let cert = st.tls.as_ref().and_then(|t| t.verification_error.clone());
        // A failure after the TCP handshake proves the path itself works even when the gateway was not probed.
        let path_proven = gw_ok || matches!(failed, Stage::Tls | Stage::FirstByte);
        let mut f = finding(
            "net.guided.destination_service",
            &format!("Destination service failed at the {} stage", failed.label()),
            if path_proven { Confidence::Verified } else { Confidence::Suspected },
            Severity::Warning,
            format!(
                "DNS resolved and the network path works, but the {} stage failed. {}",
                failed.label(),
                if cert.is_some() {
                    "The certificate could not be verified against the platform trust store; this is a data point about the server or an interposed device, not necessarily an attack."
                } else {
                    "The problem is at the destination service or something in front of it."
                }
            ),
            vec![evidence(rep, format!("{} stage: {}", failed.label(), res.detail), "net.guided.destination.stage")],
        );
        f.next_tests.push("Open the destination in another client on another network to see whether the failure is specific to this connection".to_string());
        primary = Some(f);
    } else if let Some(code) = server_error {
        let host = stages.map_or("", |s| s.host.as_str());
        let mut f = finding(
            "net.guided.destination_http_error",
            &format!("Destination answered with HTTP {code}"),
            Confidence::Verified,
            Severity::Warning,
            format!(
                "The connection to `{host}` worked (DNS, TCP{} all succeeded) but the server answered HTTP {code}, a server-side error. The fault is at the destination service, not in your network.",
                if stages.is_some_and(|s| s.tls_requested) { ", TLS" } else { "" }
            ),
            vec![evidence(rep, format!("HTTP status {code} from `{host}`"), "net.guided.destination.stage")],
        );
        f.next_tests.push(
            "Retry later or try the same service from another network; a persistent 5xx is the service's problem"
                .to_string(),
        );
        primary = Some(f);
    }

    // Never fall through to "no fault observed" while a probed target is visibly failing.
    if primary.is_none() && (dst_probe_bad || !failing_resolvers.is_empty() || dst_stage_fail.is_some()) {
        let mut parts: Vec<(&str, String)> = Vec::new();
        if let Some(d) = dst.filter(|d| is_bad(d)) {
            parts.push(("net.guided.destination.rtt", describe("Destination", d)));
        }
        for r in &failing_resolvers {
            let queries = counted(r.queries, "query", "queries");
            parts.push((
                "net.guided.dns.resolve_time",
                format!("resolver {}: {queries}, {} answered", r.server, r.answered),
            ));
        }
        if let (Some(s), Some(f)) = (stages, dst_stage_fail) {
            parts.push(("net.guided.destination.stage", format!("{} stage: {}", f.label(), s.stage(f).detail)));
        }
        primary = Some(finding(
            "net.guided.fault_unclassified",
            "A probed target is failing but the cause could not be localised",
            Confidence::Uncertain,
            Severity::Warning,
            format!("These measurements do not show where the fault is.{gw_note}"),
            vec![joined_evidence(rep, &parts)],
        ));
    }

    // ---- latency-only observations -------------------------------------------------------------------------
    let targets = [("Gateway", "net.guided.gateway.rtt", gw), ("Destination", "net.guided.destination.rtt", dst)];
    // Minor loss is its own observation: a latency or jitter finding must not hide it.
    let minor_loss = || {
        let (label, metric, r) = targets
            .into_iter()
            .find_map(|(label, metric, r)| r.filter(|r| loss_warn(Some(r)).is_some()).map(|r| (label, metric, r)))?;
        Some(finding(
            "net.guided.minor_loss",
            "Minor packet loss observed",
            Confidence::Suspected,
            Severity::Notice,
            format!(
                "A small share of probes was lost, below the problem threshold of {LOSS_BAD_PCT} % but not zero.{}",
                resolution_note(r)
            ),
            vec![evidence(rep, describe(label, r), metric)],
        ))
    };
    let mut extra_minor_loss: Option<Finding> = None;
    if primary.is_none() {
        if let Some(g) = gw
            && g.summary.avg_ms.value().is_some_and(|a| *a > GATEWAY_RTT_WARN_MS)
        {
            extra_minor_loss = minor_loss();
            primary = Some(finding(
                "net.guided.local_latency",
                "Round trips to the local gateway are slow",
                Confidence::Suspected,
                Severity::Notice,
                "Your own router answers slowly. A healthy wired link answers in a few milliseconds; Wi-Fi interference, a weak signal, or a saturated link can raise this.".to_string(),
                vec![evidence(rep, describe("Gateway", g), "net.guided.gateway.rtt")],
            ));
        } else if let Some(d) = dst.filter(|d| d.summary.jitter_ms.value().is_some_and(|j| *j > JITTER_WARN_MS)) {
            extra_minor_loss = minor_loss();
            primary = Some(finding(
                "net.guided.destination_jitter",
                "Destination latency is unsteady",
                Confidence::Suspected,
                Severity::Notice,
                "Round-trip times to the destination vary a lot. Real-time use (calls, games) will suffer even without packet loss.".to_string(),
                vec![evidence(rep, describe("Destination", d), "net.guided.destination.rtt")],
            ));
        } else {
            primary = minor_loss();
        }
    }

    // Probes that failed on this host (routing, firewall, buffers): reported on their own, never as network loss.
    let local_runs: Vec<(&str, &str, &ProbeRun)> = targets
        .into_iter()
        .filter_map(|(l, m, r)| r.filter(|r| r.unreachable > 0 || !r.local_errors.is_empty()).map(|r| (l, m, r)))
        .collect();
    let local_finding = (!local_runs.is_empty()).then(|| {
        let figures = local_runs
            .iter()
            .map(|(l, metric, r)| {
                let text = format!(
                    "{l} {}: {} counted, {} answered; failures on this host: {}",
                    r.address,
                    counted(r.summary.sent, "probe", "probes"),
                    r.summary.received,
                    r.local_errors.join("; ")
                );
                evidence(rep, text, metric)
            })
            .collect();
        finding(
            "net.guided.probe_local_errors",
            "Some probes failed on this host",
            Confidence::Uncertain,
            Severity::Notice,
            "Probes that could not be sent are left out of the loss figures, so the measurement of those targets is incomplete; check this machine's routing, VPN and firewall.".to_string(),
            figures,
        )
    });
    let lost_runs: Vec<String> = [("Gateway", gw), ("Destination", dst)]
        .into_iter()
        .filter_map(|(l, r)| {
            r.filter(|r| r.summary.sent > r.summary.received).map(|r| {
                format!(
                    "{l} {}: {} of {} lost",
                    r.address,
                    r.summary.sent - r.summary.received,
                    counted(r.summary.sent, "probe", "probes")
                )
            })
        })
        .collect();
    let resolution = dst.or(gw).map(resolution_note).unwrap_or_default();
    let nothing_measured = gw.is_none() && rep.resolvers.is_empty() && dst.is_none() && stages.is_none();
    let mut primary = primary.unwrap_or_else(|| {
        if let Some(f) = local_finding.clone() {
            f
        } else if nothing_measured {
            finding("net.guided.inconclusive", "Nothing could be measured", Confidence::Uncertain, Severity::Notice, "No gateway, DNS server or destination was available to probe.".to_string(), Vec::new())
        } else {
            let mut parts: Vec<(&str, String)> = Vec::new();
            if let Some(g) = gw {
                parts.push(("net.guided.gateway.rtt", describe("Gateway", g)));
            }
            for r in &rep.resolvers {
                parts.push(("net.guided.dns.resolve_time", format!("resolver {}: {}, avg {}", r.server, counted(r.queries, "query", "queries"), fmt_opt(r.summary.avg_ms.value(), " ms"))));
            }
            if let Some(d) = dst {
                parts.push(("net.guided.destination.rtt", describe("Destination", d)));
            }
            if let Some(s) = stages {
                parts.push(("net.guided.destination.stage", format!("stages: {}", s.stages.iter().filter(|x| x.status == StageStatus::Ok).map(|x| format!("{} {}", x.stage.label(), fmt_opt(x.elapsed_ms.value(), " ms"))).collect::<Vec<_>>().join(", "))));
            }
            finding(
                "net.guided.no_fault_observed",
                "No fault observed in this test window",
                Confidence::Suspected,
                Severity::Info,
                format!("{} This covers only the test duration and the targets chosen; intermittent faults can still occur.{resolution}", if lost_runs.is_empty() { "Everything probed answered within normal bounds.".to_string() } else { format!("Nearly everything probed answered, but not all probes did ({}); that is below the levels this test reports as a problem.", lost_runs.join("; ")) }),
                vec![joined_evidence(rep, &parts)],
            )
        }
    });
    primary.missing = missing.clone();
    let primary_id = primary.id.clone();
    out.push(primary);
    if let Some(f) = extra_minor_loss {
        out.push(f);
    }
    if let Some(f) = local_finding
        && f.id != primary_id
    {
        out.push(f);
    }

    // ---- additional, independent observations ---------------------------------------------------------------
    if !rep.route_changes.is_empty() {
        let list =
            rep.route_changes.iter().map(|c| format!("+{} ms: {}", c.at_ms, c.detail)).collect::<Vec<_>>().join("; ");
        let mut f = finding(
            "net.guided.route_change",
            "Routing or gateway changed during the test",
            Confidence::Verified,
            Severity::Warning,
            "The routing table or gateway MAC changed while testing. Measurements before and after the change describe different paths.".to_string(),
            vec![evidence(rep, list, "net.guided.route_changes")],
        );
        f.missing = vec!["IPv6 gateway MAC changes are not observable without netlink".to_string()];
        out.push(f);
    }
    if let Some(code) = http_status.filter(|c| (400..500).contains(c) && *c != 405) {
        let host = stages.map_or("", |s| s.host.as_str());
        out.push(finding(
            "net.guided.destination_http_client_error",
            &format!("Destination answered with HTTP {code}"),
            Confidence::Verified,
            Severity::Notice,
            format!(
                "`{host}` was reachable and answered HTTP {code}: the server rejected this request (wrong path, access rules or rate limiting). The network path itself worked."
            ),
            vec![evidence(rep, format!("HTTP status {code} from `{host}`"), "net.guided.destination.stage")],
        ));
    }
    let hijackers: Vec<_> = rep.resolvers.iter().filter(|r| r.nxdomain_hijack.value() == Some(&true)).collect();
    if !hijackers.is_empty() {
        out.push(finding(
            "net.guided.nxdomain_hijack",
            "A resolver answers for names that cannot exist",
            Confidence::Verified,
            Severity::Notice,
            format!("{} returned addresses for a reserved `.invalid` name (RFC 6761 guarantees it never resolves). The resolver or ISP rewrites NXDOMAIN answers, which can break captive-portal detection and mask typos.", hijackers.iter().map(|r| r.server.to_string()).collect::<Vec<_>>().join(", ")),
            hijackers.iter().map(|r| evidence(rep, format!("{} answered a `.invalid` query with an address", r.server), "net.guided.dns.resolve_time")).collect(),
        ));
    }
    if let Some(t) = stages.and_then(|s| s.tls.as_ref()).filter(|t| !t.verified && dst_stage_fail != Some(Stage::Tls)) {
        out.push(finding(
            "net.guided.tls_unverified",
            "TLS certificate was not verified",
            Confidence::Verified,
            Severity::Warning,
            format!("Certificate verification failed: {}", t.verification_error.clone().unwrap_or_default()),
            Vec::new(),
        ));
    }
    out
}

/// Loss that is worth a mention but below the problem threshold (anything at or above it is handled earlier).
fn loss_warn(r: Option<&ProbeRun>) -> Option<f64> {
    r.and_then(loss).filter(|l| *l > LOSS_WARN_PCT && *l < LOSS_BAD_PCT)
}

/// The findings that count as detected faults: `Verified` or `Suspected` with severity `Warning` or worse.
/// A run with at least one is not "no errors detected"; the guided test maps their number to
/// `Verdict::ProblemsDetected` (network faults are never deterministic known-answer mismatches).
#[must_use]
pub fn fault_findings(findings: &[Finding]) -> Vec<&Finding> {
    findings
        .iter()
        .filter(|f| matches!(f.confidence, Confidence::Verified | Confidence::Suspected))
        .filter(|f| f.severity.is_at_least(Severity::Warning))
        .collect()
}

/// Reading helper used by tests.
#[allow(dead_code)]
pub(crate) fn avg(r: &Reading<f64>) -> Option<f64> {
    r.value().copied()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::guided::{ProbeRun, ResolverReport};
    use crate::probe::ProbeMethodUsed;
    use crate::stages::StageStatus;
    use crate::stats::{ProbeSample, find_outages, summarize};
    use hypsicare_core::{TestRunId, Timestamp};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn run_of(rtts: &[Option<f64>]) -> ProbeRun {
        let samples: Vec<ProbeSample> =
            rtts.iter().enumerate().map(|(i, r)| ProbeSample { at_ms: i as u64 * 100, rtt_ms: *r }).collect();
        ProbeRun {
            address: IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1)),
            method: ProbeMethodUsed::IcmpDgram,
            method_note: "unprivileged ICMP echo".into(),
            summary: summarize(&samples),
            outages: find_outages(&samples, 3),
            samples,
            samples_thinned: false,
            refused: 0,
            unreachable: 0,
            local_errors: vec![],
        }
    }

    fn resolver(queries: u64, answered: u64) -> ResolverReport {
        let samples: Vec<ProbeSample> =
            (0..queries).map(|i| ProbeSample { at_ms: i * 1000, rtt_ms: (i < answered).then_some(12.0) }).collect();
        ResolverReport {
            server: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)), 53),
            is_local_stub: false,
            via_gateway: false,
            queries,
            answered,
            timeouts: queries - answered,
            failures: 0,
            summary: summarize(&samples),
            outages: find_outages(&samples, 3),
            query_name: "example.test".into(),
            nxdomain_hijack: Reading::Value(false),
        }
    }

    fn report(gw: Option<ProbeRun>, dst: Option<ProbeRun>, res: Vec<ResolverReport>) -> GuidedReport {
        let ts = Timestamp::new(1_700_000_000_000, 0);
        GuidedReport {
            run: TestRunId("run-x".into()),
            started: ts,
            ended: Timestamp::new(1_700_000_020_000, 0),
            planned_secs: 20.0,
            cancelled: false,
            gateway: gw.map_or_else(|| Reading::missing(hypsicare_core::Unavailable::NotPresent), Reading::Value),
            gateway_iface: None,
            resolvers: res,
            dns_unavailable: None,
            dns_notes: vec![],
            stages: Reading::missing(hypsicare_core::Unavailable::NotPresent),
            destination: dst.map_or_else(|| Reading::missing(hypsicare_core::Unavailable::NotPresent), Reading::Value),
            route_changes: vec![],
            findings: vec![],
        }
    }

    fn healthy() -> Vec<Option<f64>> {
        vec![Some(4.0); 40]
    }

    #[test]
    fn healthy_everything_is_info_and_never_verified() {
        let f = conclude(&report(Some(run_of(&healthy())), Some(run_of(&healthy())), vec![resolver(20, 20)]));
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].id, "net.guided.no_fault_observed");
        assert_eq!(f[0].severity, Severity::Info);
        assert_ne!(f[0].confidence, Confidence::Verified);
    }

    #[test]
    fn small_samples_never_verify_a_local_fault() {
        let few = vec![Some(3.0), None, None, None, None];
        let f = conclude(&report(Some(run_of(&few)), Some(run_of(&few)), vec![]));
        assert_eq!(f[0].id, "net.guided.local_link");
        assert_eq!(f[0].confidence, Confidence::Suspected, "5 probes cannot support 'verified'");
        assert!(f[0].evidence[0].description.ends_with("1 outage"), "{}", f[0].evidence[0].description);
        assert!(!f[0].summary.contains("5 sent"), "the figures are in the evidence: {}", f[0].summary);
    }

    #[test]
    fn a_gateway_that_answered_most_probes_did_not_stop_answering() {
        let summary = |lost: std::ops::Range<usize>, step: usize| {
            let mut v = vec![Some(4.0); 80];
            for i in lost.step_by(step) {
                v[i] = None;
            }
            let f = conclude(&report(Some(run_of(&v)), None, vec![])).remove(0);
            assert_eq!(f.id, "net.guided.local_link");
            f.summary
        };
        // 4 of 80 lost, never two in a row
        let s = summary(10..50, 10);
        assert!(s.starts_with("The gateway did not answer all probes. Check"), "{s}");
        // an outage in the middle, one that lasts to the end, and a gateway that never answered
        let s = summary(20..40, 1);
        assert!(s.starts_with("The gateway stopped answering for a time. "), "{s}");
        let s = summary(60..80, 1);
        assert!(s.starts_with("The gateway stopped answering. "), "{s}");
        let s = summary(0..80, 1);
        assert!(s.starts_with("The gateway did not answer any probe. "), "{s}");
    }

    #[test]
    fn evidence_names_and_links_the_target_it_is_about() {
        let of = |f: &Finding| -> Vec<(String, String)> {
            f.evidence.iter().map(|e| (e.description.clone(), e.metrics[0].0.as_str().to_string())).collect()
        };
        let mut lossy = vec![Some(4.0); 80];
        lossy[10] = None;
        lossy[50] = None;
        // minor loss: the gateway's, then the destination's
        let f = conclude(&report(Some(run_of(&lossy)), Some(run_of(&healthy())), vec![]));
        assert_eq!(f[0].id, "net.guided.minor_loss");
        let (text, metric) = &of(&f[0])[0];
        assert!(text.starts_with("Gateway 192.0.2.1") && metric == "net.guided.gateway.rtt", "{text}: {metric}");
        let f = conclude(&report(Some(run_of(&healthy())), Some(run_of(&lossy)), vec![]));
        assert_eq!(f[0].id, "net.guided.minor_loss");
        let (text, metric) = &of(&f[0])[0];
        assert!(text.starts_with("Destination 192.0.2.1"), "{text}");
        assert_eq!(metric, "net.guided.destination.rtt");
        // failures on this host, for both targets
        let mut failed = run_of(&healthy());
        failed.local_errors = vec!["Operation not permitted (os error 1)".into()];
        let f = conclude(&report(Some(failed.clone()), Some(failed), vec![]));
        let f = f.iter().find(|f| f.id == "net.guided.probe_local_errors").expect("the finding");
        let metrics: Vec<String> = of(f).into_iter().map(|(_, m)| m).collect();
        assert_eq!(metrics, ["net.guided.gateway.rtt", "net.guided.destination.rtt"]);
        // no fault, and no gateway that could have been probed
        let f = conclude(&report(None, Some(run_of(&healthy())), vec![]));
        assert_eq!(f[0].id, "net.guided.no_fault_observed");
        assert_eq!(of(&f[0])[0].1, "net.guided.destination.rtt");
    }

    #[test]
    fn slow_gateway_jittery_destination_and_minor_loss() {
        let slow = vec![Some(80.0); 40];
        assert_eq!(conclude(&report(Some(run_of(&slow)), None, vec![]))[0].id, "net.guided.local_latency");
        let jitter: Vec<Option<f64>> = (0..40).map(|i| Some(if i % 2 == 0 { 20.0 } else { 220.0 })).collect();
        assert_eq!(
            conclude(&report(Some(run_of(&healthy())), Some(run_of(&jitter)), vec![]))[0].id,
            "net.guided.destination_jitter"
        );
        let mut minor = healthy();
        minor[7] = None;
        minor[8] = None; // 5% exactly is "bad" by threshold; 2.5% is minor
        let mut v = vec![Some(4.0); 80];
        v[10] = None;
        v[50] = None;
        assert_eq!(conclude(&report(Some(run_of(&v)), None, vec![]))[0].id, "net.guided.minor_loss");
    }

    #[test]
    fn binomial_resolution_matches_the_known_value() {
        // Binomial(80, 0.05): P(X <= 3) = 0.4284 (a true 5% link shows fewer than 4 lost probes 43% of the time).
        assert!((binomial_below(80, 0.05, 4) - 0.4284).abs() < 0.002, "{}", binomial_below(80, 0.05, 4));
        assert_eq!(binomial_below(0, 0.05, 1), 0.0);
        assert!(binomial_below(100_000, 0.05, 5000) <= 1.0);
    }

    #[test]
    fn minor_loss_states_what_the_sample_size_can_resolve() {
        let mut v = vec![Some(4.0); 80];
        v[10] = None;
        v[50] = None;
        let f = conclude(&report(Some(run_of(&v)), None, vec![]));
        assert_eq!(f[0].id, "net.guided.minor_loss");
        assert!(f[0].summary.contains("in about 43 % of runs"), "{}", f[0].summary);
        assert!(f[0].summary.contains("1.2 % of the run"), "{}", f[0].summary);
    }

    #[test]
    fn lost_probes_are_never_worded_as_everything_answered() {
        // 1 of 200 probes lost is 0.5%: below every threshold, but not "everything answered".
        let mut v = vec![Some(4.0); 200];
        v[100] = None;
        let f = conclude(&report(Some(run_of(&healthy())), Some(run_of(&v)), vec![]));
        assert_eq!(f[0].id, "net.guided.no_fault_observed");
        assert!(!f[0].summary.contains("Everything probed answered"), "{}", f[0].summary);
        assert!(f[0].summary.contains("1 of 200 probes lost"), "{}", f[0].summary);
        // Exactly 1% (not above the warn level) is still not "everything".
        let mut v = vec![Some(4.0); 100];
        v[3] = None;
        let f = conclude(&report(Some(run_of(&v)), None, vec![]));
        assert!(!f[0].summary.contains("Everything probed answered"), "{}", f[0].summary);
        // A clean run keeps the plain wording.
        let f = conclude(&report(Some(run_of(&healthy())), None, vec![]));
        assert!(f[0].summary.contains("Everything probed answered"), "{}", f[0].summary);
    }

    #[test]
    fn minor_loss_is_not_hidden_by_a_latency_finding() {
        let mut slow = vec![Some(80.0); 80];
        slow[5] = None;
        slow[40] = None;
        let f = conclude(&report(Some(run_of(&slow)), None, vec![]));
        assert_eq!(f[0].id, "net.guided.local_latency");
        assert!(f.iter().any(|x| x.id == "net.guided.minor_loss"), "{:?}", f.iter().map(|x| &x.id).collect::<Vec<_>>());
    }

    #[test]
    fn local_send_failures_do_not_blame_the_network() {
        // Every probe failed with a routing error on this host: not "ISP or transit network".
        let mut d = run_of(&vec![None; 40]);
        d.unreachable = 40;
        d.local_errors = vec!["Network is unreachable (os error 101) (x40)".into()];
        let f = conclude(&report(Some(run_of(&healthy())), Some(d), vec![]));
        let p = &f[0];
        assert_eq!(p.id, "net.guided.upstream_or_destination");
        assert_eq!(p.confidence, Confidence::Uncertain);
        assert!(p.summary.contains("routing, VPN or firewall"), "{}", p.summary);
        assert!(!p.summary.contains("your ISP, a transit network"), "{}", p.summary);
        // Probes that never left the host leave an empty series: the result says so instead of "all answered".
        let mut d = run_of(&[]);
        d.local_errors = vec!["Operation not permitted (os error 1) (x80)".into()];
        let f = conclude(&report(Some(run_of(&healthy())), Some(d), vec![]));
        assert_eq!(f[0].id, "net.guided.probe_local_errors", "{:?}", f.iter().map(|x| &x.id).collect::<Vec<_>>());
        assert!(f[0].summary.contains("left out of the loss figures"), "{}", f[0].summary);
    }

    #[test]
    fn one_failing_resolver_of_two_is_partial_not_total() {
        let f = conclude(&report(Some(run_of(&healthy())), None, vec![resolver(20, 20), resolver(20, 4)]));
        assert_eq!(f[0].id, "net.guided.dns_partial");
        assert_eq!(f[0].confidence, Confidence::Verified);
    }

    #[test]
    fn nxdomain_hijack_is_reported_as_an_additional_finding() {
        let mut r = resolver(20, 20);
        r.nxdomain_hijack = Reading::Value(true);
        let f = conclude(&report(Some(run_of(&healthy())), None, vec![r]));
        assert!(f.iter().any(|x| x.id == "net.guided.nxdomain_hijack" && x.confidence == Confidence::Verified));
        assert_eq!(f[0].id, "net.guided.no_fault_observed");
    }

    #[test]
    fn cancelled_and_missing_data_are_listed_as_missing() {
        let mut rep = report(None, None, vec![]);
        rep.cancelled = true;
        rep.dns_unavailable = Some(hypsicare_core::Missing::not_present("no DNS servers configured"));
        let f = conclude(&rep);
        assert_eq!(f[0].id, "net.guided.inconclusive");
        assert_eq!(f[0].confidence, Confidence::Uncertain);
        assert!(f[0].missing.iter().any(|m| m.contains("cancelled")));
        assert!(f[0].missing.iter().any(|m| m.contains("gateway not probed")));
        assert!(f[0].missing.iter().any(|m| m.contains("DNS not probed")));
    }

    // ---- regressions for the review of the conclusion logic -------------------------------------------------

    fn dead_gateway_free_report(dst: Option<ProbeRun>, res: Vec<ResolverReport>) -> Vec<Finding> {
        conclude(&report(None, dst, res))
    }

    #[test]
    fn total_dns_failure_without_a_probed_gateway_is_not_no_fault() {
        let f = dead_gateway_free_report(None, vec![resolver(20, 0)]);
        assert_eq!(f[0].id, "net.guided.dns", "{f:#?}");
        assert_eq!(f[0].confidence, Confidence::Suspected, "gateway unknown: never verified");
        assert_eq!(f[0].severity, Severity::Error);
        assert!(f[0].summary.contains("gateway could not be probed"));
        assert!(fault_findings(&f).len() == 1);
    }

    #[test]
    fn total_loss_to_the_destination_without_a_gateway_is_upstream_not_minor_loss() {
        let f = dead_gateway_free_report(Some(run_of(&[None; 40])), vec![]);
        assert_eq!(f[0].id, "net.guided.upstream_or_destination", "{f:#?}");
        assert_eq!(f[0].confidence, Confidence::Uncertain);
        assert_eq!(f[0].severity, Severity::Error);
        assert!(f[0].summary.contains("gateway could not be probed"));
        assert!(!f.iter().any(|x| x.id == "net.guided.minor_loss" || x.id == "net.guided.no_fault_observed"));
    }

    #[test]
    fn partial_dns_failure_without_a_gateway_is_suspected() {
        let f = dead_gateway_free_report(None, vec![resolver(20, 20), resolver(20, 4)]);
        assert_eq!(f[0].id, "net.guided.dns_partial");
        assert_eq!(f[0].confidence, Confidence::Suspected);
    }

    #[test]
    fn a_gateway_that_ignores_probes_is_not_blamed_while_an_offlink_resolver_answers() {
        let mut ok_resolver = resolver(20, 20);
        ok_resolver.via_gateway = true;
        let f = conclude(&report(Some(run_of(&[None; 40])), None, vec![ok_resolver]));
        assert_eq!(f[0].id, "net.guided.gateway_probe_loss_only", "{f:#?}");
        assert_eq!(f[0].severity, Severity::Notice);
        assert!(fault_findings(&f).is_empty(), "a notice-level, uncertain finding is not a detected fault");
        // An on-link resolver (not via the gateway) proves nothing about the gateway: still a local-link fault.
        let f = conclude(&report(Some(run_of(&[None; 40])), None, vec![resolver(20, 20)]));
        assert_eq!(f[0].id, "net.guided.local_link");
    }

    fn stage_report(
        failed: Option<Stage>,
        dns_outcome: Option<DnsOutcome>,
        status: Option<u16>,
    ) -> crate::stages::StageReport {
        use crate::stages::{StageReport, StageResult};
        let mk = |stage, st: StageStatus, detail: &str| StageResult {
            stage,
            status: st,
            elapsed_ms: Reading::Value(5.0),
            detail: detail.to_string(),
        };
        let mut stages = vec![
            mk(Stage::Dns, StageStatus::Ok, "ok"),
            mk(Stage::Tcp, StageStatus::Ok, "ok"),
            mk(Stage::Tls, StageStatus::Skipped, "plain http"),
            mk(Stage::FirstByte, StageStatus::Ok, "ok"),
        ];
        if let Some(f) = failed {
            for s in &mut stages {
                if s.stage == f {
                    s.status = StageStatus::Failed;
                    s.detail = format!("resolution failed: {dns_outcome:?}");
                }
            }
        }
        StageReport {
            host: "web.example.test".into(),
            port: 80,
            tls_requested: false,
            stages,
            addresses: vec![],
            connected_addr: None,
            tls: None,
            http_status: status,
            failed_stage: failed,
            notes: vec![],
            dns_attempts: dns_outcome
                .map(|o| crate::dns::DnsQueryResult {
                    server: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 53)), 53),
                    name: "web.example.test".into(),
                    qtype: crate::dns::RecordType::A,
                    elapsed_ms: 3.0,
                    outcome: o,
                    answers: vec![],
                    truncated: false,
                })
                .into_iter()
                .collect(),
        }
    }

    #[test]
    fn a_misspelled_destination_is_not_a_resolver_outage() {
        let mut rep = report(Some(run_of(&healthy())), None, vec![resolver(20, 20)]);
        rep.stages = Reading::Value(stage_report(Some(Stage::Dns), Some(DnsOutcome::NxDomain), None));
        let f = conclude(&rep);
        assert_eq!(f[0].id, "net.guided.destination_name_not_found", "{f:#?}");
        assert!(!f[0].summary.contains("Every configured resolver"));
        assert_eq!(f[0].confidence, Confidence::Verified);
        // A timeout for the destination name while resolvers look fine is still a DNS fault, not "no fault".
        let mut rep = report(Some(run_of(&healthy())), None, vec![resolver(20, 20)]);
        rep.stages = Reading::Value(stage_report(Some(Stage::Dns), Some(DnsOutcome::Timeout), None));
        let f = conclude(&rep);
        assert_eq!(f[0].id, "net.guided.dns", "{f:#?}");
        // With no queryable resolver at all it is "DNS not probed": uncertain, and not counted as a fault.
        let mut rep = report(Some(run_of(&healthy())), None, vec![]);
        rep.stages = Reading::Value(stage_report(Some(Stage::Dns), Some(DnsOutcome::Timeout), None));
        let f = conclude(&rep);
        assert_eq!(f[0].id, "net.guided.dns_not_probed", "{f:#?}");
        assert!(fault_findings(&f).is_empty());
    }

    #[test]
    fn http_server_errors_are_a_destination_service_finding() {
        let mut rep = report(Some(run_of(&healthy())), Some(run_of(&healthy())), vec![resolver(20, 20)]);
        rep.stages = Reading::Value(stage_report(None, None, Some(503)));
        let f = conclude(&rep);
        assert_eq!(f[0].id, "net.guided.destination_http_error", "{f:#?}");
        assert_eq!(f[0].severity, Severity::Warning);
        assert!(f[0].summary.contains("503"));
        assert_eq!(fault_findings(&f).len(), 1);
        // 4xx is a notice next to the (unaffected) primary conclusion; 405 for HEAD says nothing.
        rep.stages = Reading::Value(stage_report(None, None, Some(404)));
        let f = conclude(&rep);
        assert!(f.iter().any(|x| x.id == "net.guided.destination_http_client_error" && x.severity == Severity::Notice));
        assert!(fault_findings(&f).is_empty());
        rep.stages = Reading::Value(stage_report(None, None, Some(405)));
        assert!(!conclude(&rep).iter().any(|x| x.id.contains("http")));
    }

    #[test]
    fn failing_targets_never_fall_through_to_no_fault() {
        // Destination lossy, gateway fine, no resolvers, outages only (loss below the problem threshold).
        let mut v = vec![Some(4.0); 400];
        for s in v.iter_mut().skip(100).take(5) {
            *s = None;
        }
        let f = conclude(&report(Some(run_of(&healthy())), Some(run_of(&v)), vec![]));
        assert_ne!(f[0].id, "net.guided.no_fault_observed", "{f:#?}");
        assert_eq!(f[0].id, "net.guided.upstream_or_destination");
    }

    #[test]
    fn tcp_only_destination_with_resets_is_called_out() {
        let mut d = run_of(&[Some(2.0), None, None, None, None, None, None, None, None, None]);
        d.refused = 1;
        let f = conclude(&report(Some(run_of(&healthy())), Some(d), vec![resolver(10, 10)]));
        assert_eq!(f[0].id, "net.guided.upstream_or_destination");
        let mut all_rst = run_of(&[Some(1.0); 10]);
        all_rst.refused = all_rst.summary.received;
        all_rst.outages =
            vec![crate::stats::Outage { start_ms: 0, end_ms: 1, duration_ms: 1, lost_probes: 3, ongoing: false }];
        let f = conclude(&report(Some(run_of(&healthy())), Some(all_rst), vec![resolver(10, 10)]));
        assert!(f[0].summary.contains("TCP reset"));
    }
}
