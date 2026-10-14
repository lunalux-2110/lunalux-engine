//! The wire contract: paths, field names, and the JSON both halves agree
//! on.
//!
//! One module rather than two mirrored ones, because the failure this
//! prevents is the only one a two-process JSON API really has: the server
//! spelling a field one way and the client the other, discovered at a bench
//! six weeks later. Both halves of this crate encode and decode through the
//! functions here, so a renamed field breaks a compile rather than a
//! registration.
//!
//! # Versioning
//!
//! Every path begins with [`PREFIX`], which carries the version. A future
//! daemon serves `/node-service/v1/…` unchanged (ADR 0022); a second
//! version would be a second prefix served beside it, not a reshaping of
//! this one.

use serde_json::{json, Map, Value};

use lunalux_nmos_node::{ReceiverChange, SenderChange};

/// Everything this service serves hangs off here.
pub const PREFIX: &str = "/node-service/v1";

/// `POST` — begin an attachment and take a lease. `{app, instance}` in,
/// `{token, lease_seconds, node_label, version}` out — `version` the
/// host's own build, absent when the host did not say (OBS-12).
pub const ATTACH: &str = "attach";

/// `POST` — register or update a receiver. Idempotent under its key.
pub const RECEIVER: &str = "receiver";

/// `POST` — register or update a sender. Idempotent under its key.
pub const SENDER: &str = "sender";

/// `POST` — stop advertising one of this attachment's resources.
///
/// `{token, key}` **removes** it: the app is saying the resource is gone
/// (an OBS source deleted), and what a controller had it doing is
/// forgotten. `{token, key, "leaving": true}` takes it off the same way but
/// keeps that, for an app putting a resource away that it will bring back
/// (ADR 0022 addendum §3, N-08). A host that predates the field ignores it
/// and removes — which is what every host did before N-08, so an app on an
/// older Bench gets that Bench's behaviour and nothing worse.
pub const REMOVE: &str = "remove";

/// The field on [`REMOVE`] that makes it *leaving* rather than removal.
pub const LEAVING: &str = "leaving";

/// `POST` — this receiver is not receiving after all (the app could not
/// show what it was patched to).
pub const RECEIVER_CLOSED: &str = "receiver-closed";

/// `POST` — this sender did or did not reach the wire.
pub const SENDER_TRANSMITTING: &str = "sender-transmitting";

/// `POST` — what this attachment's receivers are getting (N-13).
/// `{token, reports: [{key, listening_ms, bytes_per_s, frames_per_s,
/// packets_lost, frames_damaged, last_frame_age_ms}]}` — every receiver in
/// one request, once a second ([`crate::report::REPORT_EVERY`]). A report's
/// fields are [`crate::report::report_json`]'s; `key` is the app's own, as
/// on every other route. A key the attachment does not own is skipped and
/// listed in the answer's `not_ours`, never a refusal of the rest.
///
/// Sent by the writer of a living client, so it renews the lease like
/// every other call that says the app is alive; the long poll still does
/// not.
pub const RECEIVER_REPORT: &str = "receiver-report";

/// `GET` — the long poll. `?token=…&wait=<seconds>`.
pub const CHANGES: &str = "changes";

/// `GET` — every resource this attachment owns and what the node currently
/// believes about it. The resync half of "state, not edges".
pub const RESOURCES: &str = "resources";

/// `POST` — give the lease back now rather than letting it expire.
///
/// Everything the attachment still owns comes off the node **as leaving**,
/// exactly as a lapsed lease takes it (ADR 0022 addendum §3): an app
/// quitting is not an app deleting its resources, so what a controller had
/// them doing comes back when the same keys are registered again. An app
/// that means *removed* says so resource by resource with [`REMOVE`] first.
pub const DETACH: &str = "detach";

/// `GET` — this machine's PTP clock, in full: lock state, offset, path
/// delay, frequency correction and the grandmaster's whole identity
/// (ADR 0030 §6, §8).
///
/// **The only route with no token**, and deliberately: it reports the
/// *host's* own clock rather than anything an attachment owns, a
/// diagnostics page needs it before anything has registered, and a person
/// with `curl` asking "is my clock locked" should not have to take a
/// lease first. The trust posture is unchanged — loopback, ADR 0020 §4.
///
/// This is the **slow path**. The per-packet clock is the shared memory
/// region (`interfaces/ptp-shared-clock.md`); nothing that sends a packet
/// reads this route.
pub const PTP: &str = "ptp";

/// `POST` — free groups for a new sender (ADR 0037, N-29). `{for, count}`
/// in, `{groups: ["239.21.10.3:5004", …], pool}` out; a 400 with the
/// sentence when the pool is used up. No token: a question about the
/// network, not about anything an attachment owns ([`PTP`]'s reasoning).
/// See [`crate::groups`].
pub const GROUP_SUGGEST: &str = "group-suggest";

/// `POST` — what the network says about one group. `{group, for}` in,
/// `{group, free, in_use_by: [names], reserved, sentence}` out. No token,
/// for [`GROUP_SUGGEST`]'s reason.
pub const GROUP_CHECK: &str = "group-check";

/// Whether `path` belongs to this service at all, so a host can route to it
/// without knowing its routes.
pub fn owns(path: &str) -> bool {
    let path = path.split(['?', '#']).next().unwrap_or("");
    path == PREFIX || path.starts_with(&format!("{PREFIX}/"))
}

/// The route name out of a full path: `/node-service/v1/attach` → `attach`.
///
/// `None` for a path that is not this service's, and for the bare prefix.
pub fn route(path: &str) -> Option<&str> {
    let path = path.split(['?', '#']).next().unwrap_or("");
    let leaf = path.strip_prefix(PREFIX)?.trim_end_matches('/');
    let leaf = leaf.strip_prefix('/')?;
    (!leaf.is_empty() && !leaf.contains('/')).then_some(leaf)
}

/// The URL a client asks one route on, query included.
pub fn url(route: &str, query: &str) -> String {
    if query.is_empty() {
        format!("{PREFIX}/{route}")
    } else {
        format!("{PREFIX}/{route}?{query}")
    }
}

/// One `name=value` out of a query string, undecoded — every value this
/// service takes in a query is a token or a number, and neither is ever
/// escaped.
pub fn query_value<'a>(query: &'a str, name: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (key, value) = pair.split_once('=')?;
        (key == name).then_some(value)
    })
}

/// A string field a request must carry.
pub fn text(body: &Value, field: &str) -> Option<String> {
    body.get(field)
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|value| !value.is_empty())
}

/// A string field a request may carry, empty being the same as absent.
pub fn optional_text(body: &Value, field: &str) -> Option<String> {
    text(body, field)
}

/// A list of strings a request may carry; absent, not a list, or holding
/// something that is not a string is read as what it can be — the strings
/// that are there — rather than refused.
pub fn texts(body: &Value, field: &str) -> Vec<String> {
    body.get(field)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|item| !item.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// A boolean field, defaulting rather than failing: every one of them has
/// an unambiguous "no" and a client that omits it means that.
pub fn flag(body: &Value, field: &str) -> bool {
    body.get(field).and_then(Value::as_bool).unwrap_or(false)
}

/// `GET` — listen across every PTP domain and list every grandmaster
/// heard (ADR 0030 §9). `?seconds=<n>`, bounded by the scanner's own cap.
///
/// **A single path segment, `ptp-scan`, rather than `ptp/scan`.**
/// [`route`] resolves one leaf under the prefix and nothing nested, which
/// is the shape `machine-node-service.md` describes and every other route
/// here follows; adding a level for one endpoint would change the routing
/// contract for the sake of a slash.
///
/// No token, for the same reason [`PTP`] takes none: it reports what is
/// on this machine's network rather than anything an attachment owns, and
/// the operator running it has not attached anything yet — not knowing
/// the domain is the state *before* PTP is configured.
///
/// **This blocks** for the length of the scan. A host sizes its worker
/// pool for the changes long poll already, and this is shorter.
pub const PTP_SCAN: &str = "ptp-scan";

/// `GET` — how busy this machine is: CPU, memory, GPU, and every network
/// interface's bits per second in and out against its link speed, plus
/// what the host's own senders and receivers account for (TOOL-06, ADR
/// 0034 §4).
///
/// No token, for [`PTP`]'s reason: it reports the host, not anything an
/// attachment owns. The service does not measure anything itself — it
/// knows nothing about its host (ADR 0022) — so the body is the document
/// the host last published, verbatim, and a `503` before the host's first
/// measurement.
pub const UTILIZATION: &str = "utilization";

/// This machine's PTP clock, as the control channel reports it.
pub fn ptp_status_json(status: &crate::ptp::PtpStatus) -> Value {
    json!({
        "enabled": status.enabled,
        "running": status.running,
        "interface": status.interface,
        "domain": status.domain,
        // Displayed, never chosen (ADR 0030 §4) — and what the host
        // actually got, with the reason when that is the worse of the
        // two. A Linux box reporting `software` has a NIC that could not
        // do better, and the operator's next question is which part of
        // it could not.
        "mechanism": status.mechanism,
        "timestamp_note": status.timestamp_note,
        // What leaving the stamping clock for the host's raw clock costs
        // (PTP-06). `null` where they are the same clock. The region's
        // own error already includes it; these two are kept apart here
        // so a page can say which half is which.
        "reconcile_ns": status.reconcile_ns,
        "reconcile_us": status.reconcile_ns.map(|ns| ns as f64 / 1000.0),
        "state": status.state,
        "locked": status.is_locked(),
        // What separates holdover from settling, and the reason the page
        // can say something true about why the clock is where it is.
        "hears_master": status.hears_master,
        // Microseconds beside nanoseconds: a page shows µs because that
        // is the unit the number lives in, and a machine reading this
        // should not have to divide and round the same way twice.
        // Two different facts, and the page must not confuse them: the
        // bound is a max-hold over the service's window, the reading is
        // the latest tracking sample and is signed.
        "offset_ns": status.offset_ns,
        "offset_us": status.offset_ns.map(|ns| ns as f64 / 1000.0),
        "offset_now_ns": status.offset_now_ns,
        "offset_now_us": status.offset_now_ns.map(|ns| ns / 1000.0),
        "freq_ppb": status.freq_ppb,
        "freq_ppm": status.freq_ppb.map(|ppb| ppb / 1000.0),
        "path_delay_ns": status.path_delay_ns,
        "path_delay_us": status.path_delay_ns.map(|ns| ns / 1000.0),
        "steps": status.steps,
        // PTP-08: how often the clock's thread woke with nothing to read,
        // last second. The limit travels with it so a page or an
        // automation system does not hard-code where a fault starts.
        "empty_wakes_per_s": status.empty_wakes_per_s,
        "empty_wakes_limit": lunalux_ptp::service::EMPTY_WAKES_LIMIT_PER_S,
        // PTP-09: lock losses in the last hour, and the last one's cause —
        // one word for a machine, a sentence for a person. `null` when no
        // follower is running.
        "lock_losses_last_hour": status.lock_losses.as_ref().map(|l| l.last_hour),
        "last_lock_loss": status.lock_losses.as_ref().and_then(|l| l.last.as_ref()).map(|last| json!({
            "ago_s": last.ago.as_secs_f64(),
            "cause": last.cause,
            "why": last.why,
        })),
        // The trend, oldest first, as the page draws it: how long ago,
        // and what the offset was then (ADR 0030 §8). Kept by the service
        // rather than by a browser tab, so a reload does not lose it.
        "trend": status.trend.iter().map(|p| json!({
            "ago_s": p.seconds_ago,
            "offset_us": p.offset_ns / 1000.0,
        })).collect::<Vec<_>>(),
        "grandmaster": status.grandmaster.as_ref().map(grandmaster_json),
        "region": status.region.as_ref().map(|p| p.display().to_string()),
        "note": status.note,
    })
}

/// The grandmaster, in the full detail ADR 0030 §8 asks for — clock ID,
/// priority1/2, class, accuracy, domain and steps-removed.
fn grandmaster_json(master: &lunalux_ptp::service::MasterDetails) -> Value {
    json!({
        "identity": master.grandmaster.identity,
        "version": master.grandmaster.version,
        "domain": master.grandmaster.domain,
        "source_port": master.source_port,
        "priority1": master.priority1,
        "priority2": master.priority2,
        "clock_class": master.clock_class,
        "clock_accuracy": master.clock_accuracy,
        "offset_scaled_log_variance": master.offset_scaled_log_variance,
        "steps_removed": master.steps_removed,
        "time_source": master.time_source,
        // An arbitrary timescale means the grandmaster's "time" is a
        // counter since it booted, so a sender may name it but must not
        // imply traceability to TAI (PTP-01's finding).
        "arbitrary_timescale": master.arbitrary_timescale,
        "traceable": !master.arbitrary_timescale,
    })
}

/// What one cross-domain scan heard.
pub fn ptp_scan_json(report: &lunalux_ptp::scan::ScanReport) -> Value {
    json!({
        "interface": report.interface,
        "seconds": report.seconds,
        // The counters are the difference between "nothing is here" and
        // "something is here but it is not announcing", which are two
        // different places to go looking.
        "messages": report.messages,
        "announces": report.announces,
        "unparsed": report.unparsed,
        "domains": report.domains,
        "advice": report.advice,
        "masters": report.masters.iter().map(|m| json!({
            "identity": m.identity,
            "domain": m.domain,
            "announced_by": m.announced_by,
            "relayed": !m.is_grandmaster_itself(),
            "source": m.source.to_string(),
            "priority1": m.priority1,
            "priority2": m.priority2,
            "clock_class": m.clock_class,
            "clock_accuracy": m.clock_accuracy,
            "offset_scaled_log_variance": m.offset_scaled_log_variance,
            "steps_removed": m.steps_removed,
            "time_source": m.time_source,
            "announces": m.announces,
            "announce_interval_s": m.announce_interval_s,
            "last_heard_s": m.last_heard_s,
            // PTP-01's finding, carried per master: a grandmaster on an
            // arbitrary timescale has a "time" that is a counter since it
            // started, and a sender may name it without implying it is
            // traceable to TAI.
            "arbitrary_timescale": m.timescale == lunalux_ptp::follower::Timescale::Arbitrary,
            "traceable": m.timescale == lunalux_ptp::follower::Timescale::Ptp,
        })).collect::<Vec<_>>(),
    })
}

/// A receiver activation, as it crosses.
pub fn receiver_change_json(change: &ReceiverChange) -> Value {
    json!({
        "key": change.key,
        "label": change.label,
        "receiving": change.receiving,
        "sdp": change.sdp,
        "destination": destination_json(change.destination.as_ref()),
        "sender_id": change.sender_id,
        "sender_name": change.sender_name,
    })
}

/// A sender activation, as it crosses.
pub fn sender_change_json(change: &SenderChange) -> Value {
    json!({
        "key": change.key,
        "label": change.label,
        "transmitting": change.transmitting,
        "destination": destination_json(change.destination.as_ref()),
    })
}

fn destination_json(destination: Option<&(String, u16)>) -> Value {
    match destination {
        Some((group, port)) => json!({ "group": group, "port": port }),
        None => Value::Null,
    }
}

fn destination_of(value: &Value) -> Option<(String, u16)> {
    let destination = value.get("destination")?;
    let group = destination.get("group")?.as_str()?.to_string();
    let port = u16::try_from(destination.get("port")?.as_u64()?).ok()?;
    Some((group, port))
}

/// Reads back what [`receiver_change_json`] wrote. `None` if a field the
/// change cannot do without is missing — a change with no key names no
/// resource, and acting on it would be acting on the wrong one.
pub fn receiver_change_of(value: &Value) -> Option<ReceiverChange> {
    Some(ReceiverChange {
        key: value.get("key")?.as_str()?.to_string(),
        label: value
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        receiving: value
            .get("receiving")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        sdp: value
            .get("sdp")
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|sdp| !sdp.is_empty()),
        destination: destination_of(value),
        // Both absent from a host older than MV-18, which is `None`: the
        // tile names the stream by its own description, as it always did.
        sender_id: optional_text(value, "sender_id"),
        sender_name: optional_text(value, "sender_name"),
    })
}

/// Reads back what [`sender_change_json`] wrote.
pub fn sender_change_of(value: &Value) -> Option<SenderChange> {
    Some(SenderChange {
        key: value.get("key")?.as_str()?.to_string(),
        label: value
            .get("label")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        transmitting: value
            .get("transmitting")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        destination: destination_of(value),
    })
}

/// The body of a refusal: one sentence, plus the one flag a client
/// branches on.
///
/// `attach_again` is the whole of a client's error handling: a token that
/// is unknown or has expired is not a failure to report to a person, it is
/// "attach and register everything again", which the client does by itself.
pub fn error_json(message: &str, attach_again: bool) -> Value {
    let mut object = Map::new();
    object.insert("error".into(), json!(message));
    if attach_again {
        object.insert("attach_again".into(), json!(true));
    }
    Value::Object(object)
}

/// Whether a refusal said to attach again.
pub fn says_attach_again(body: &Value) -> bool {
    flag(body, "attach_again")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_service_owns_its_prefix_and_nothing_else() {
        assert!(owns("/node-service/v1/attach"));
        assert!(owns("/node-service/v1/changes?token=abc"));
        assert!(owns(PREFIX));
        assert!(!owns("/api/status"));
        assert!(!owns("/x-nmos/node/v1.3/self"));
        // A path that merely starts with the same letters is not ours.
        assert!(!owns("/node-service/v11/attach"));
    }

    #[test]
    fn a_route_is_the_leaf_without_the_query() {
        assert_eq!(route("/node-service/v1/attach"), Some("attach"));
        assert_eq!(
            route("/node-service/v1/changes?token=abc&wait=20"),
            Some("changes")
        );
        assert_eq!(route("/node-service/v1/"), None);
        assert_eq!(route("/node-service/v1/deeper/path"), None);
        assert_eq!(route("/api/status"), None);
    }

    #[test]
    fn a_url_is_what_route_reads_back() {
        let url = url(CHANGES, "token=abc&wait=20");
        assert_eq!(route(&url), Some(CHANGES));
        assert_eq!(query_value("token=abc&wait=20", "token"), Some("abc"));
        assert_eq!(query_value("token=abc&wait=20", "wait"), Some("20"));
        assert_eq!(query_value("token=abc", "wait"), None);
    }

    /// The field-name check that is the reason this module exists: what the
    /// service writes is what the client reads, for every field of both
    /// change types.
    #[test]
    fn a_change_survives_the_round_trip_whole() {
        let receiver = ReceiverChange {
            key: "lunalux-obs:3f2a".into(),
            label: "Camera 4".into(),
            receiving: true,
            sdp: Some("v=0\r\n".into()),
            destination: Some(("239.21.10.1".into(), 5004)),
            sender_id: Some("0f7c3e1a-5b2d-4c8e-9a1f-2d3c4b5a6e7f".into()),
            sender_name: Some("BMD Unit A · SDI 1".into()),
        };
        assert_eq!(
            receiver_change_of(&receiver_change_json(&receiver)),
            Some(receiver.clone())
        );

        let staged = ReceiverChange {
            sdp: None,
            destination: None,
            receiving: false,
            sender_id: None,
            sender_name: None,
            ..receiver
        };
        assert_eq!(
            receiver_change_of(&receiver_change_json(&staged)),
            Some(staged)
        );

        let sender = SenderChange {
            key: "lunalux-obs:program".into(),
            label: "Program".into(),
            transmitting: true,
            destination: Some(("239.21.10.9".into(), 5004)),
        };
        assert_eq!(sender_change_of(&sender_change_json(&sender)), Some(sender));
    }

    #[test]
    fn a_change_with_no_key_names_nothing_and_is_refused() {
        assert_eq!(receiver_change_of(&json!({ "label": "x" })), None);
        assert_eq!(sender_change_of(&json!({ "label": "x" })), None);
    }

    #[test]
    fn only_a_refusal_that_says_so_asks_for_a_new_attachment() {
        assert!(says_attach_again(&error_json("gone", true)));
        assert!(!says_attach_again(&error_json("no such key", false)));
        assert_eq!(error_json("no such key", false)["error"], "no such key");
    }
}
