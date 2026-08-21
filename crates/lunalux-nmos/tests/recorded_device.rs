//! The IS-04/IS-05 client, driven by responses recorded from the bench
//! device on 2026-08-19 (`tests/fixtures/bmd-converter/`, README there).
//!
//! This is the test that lets the client change without the bench being
//! powered on: every request the client makes is answered with the bytes
//! the real Blackmagic converter answered with, including its `"auto"`
//! staged ports and its 404 body.

use std::collections::HashMap;
use std::sync::Mutex;

use lunalux_nmos::{
    HttpResponse, HttpTransport, Method, NmosClient, NmosError, StreamSource, TransportError,
};

const SDI1: &str = "709b6c4f-e935-5b71-a323-8f93ceb872c7";
const SDI2: &str = "3f552504-c2ee-5647-9bbc-07749f2f0336";

// Receiver ids, captured from the same bench device 2026-08-20 alongside
// the sender fixtures above — this is a Blackmagic bidirectional 2110
// converter, so every SDI channel is both a sender (SDI-in to network) and
// a receiver (network to SDI-out).
const RX_SDI1: &str = "15ca603c-a351-5d90-86c0-8d965fe6110b";
const RX_SDI2: &str = "9e3f5bb1-2aa9-53a5-8367-9236228c3839";

/// A transport that answers from recorded bodies and remembers what it was
/// asked, so a test can assert on the request as well as the response.
struct Recorded {
    responses: HashMap<String, HttpResponse>,
    /// Every (method, path, body) seen, in order.
    seen: Mutex<Vec<(Method, String, Option<String>)>>,
    /// When set, every request fails this way instead (device off).
    fails: Option<TransportError>,
}

impl Recorded {
    fn device() -> Self {
        let mut responses = HashMap::new();
        let mut ok = |path: String, body: &str| {
            responses.insert(
                path,
                HttpResponse {
                    status: 200,
                    body: body.to_string(),
                },
            );
        };
        ok(
            "/x-nmos/node/v1.3/senders".into(),
            include_str!("fixtures/bmd-converter/senders.json"),
        );
        for (id, active, sdp) in [
            (
                SDI1,
                include_str!("fixtures/bmd-converter/active-sdi1.json"),
                include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp"),
            ),
            (
                SDI2,
                include_str!("fixtures/bmd-converter/active-sdi2.json"),
                include_str!("fixtures/bmd-converter/transportfile-sdi2.sdp"),
            ),
        ] {
            ok(
                format!("/x-nmos/connection/v1.1/single/senders/{id}/active"),
                active,
            );
            ok(
                format!("/x-nmos/connection/v1.1/single/senders/{id}/transportfile"),
                sdp,
            );
        }
        ok(
            format!("/x-nmos/connection/v1.1/single/senders/{SDI1}/staged"),
            include_str!("fixtures/bmd-converter/staged-sdi1.json"),
        );
        ok(
            "/x-nmos/node/v1.3/receivers".into(),
            include_str!("fixtures/bmd-converter/receivers.json"),
        );
        ok(
            format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/active"),
            include_str!("fixtures/bmd-converter/receiver-active-sdi1.json"),
        );
        ok(
            format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/staged"),
            include_str!("fixtures/bmd-converter/receiver-staged-sdi1.json"),
        );
        ok(
            format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI2}/active"),
            include_str!("fixtures/bmd-converter/receiver-active-sdi2.json"),
        );
        ok(
            format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI2}/staged"),
            include_str!("fixtures/bmd-converter/receiver-staged-sdi2.json"),
        );
        Self {
            responses,
            seen: Mutex::new(Vec::new()),
            fails: None,
        }
    }

    /// The device is off / unplugged.
    fn unplugged() -> Self {
        Self {
            fails: Some(TransportError::Unreachable(
                "10.0.0.2:8090: Operation timed out".into(),
            )),
            ..Self::device()
        }
    }

    fn with(mut self, path: &str, status: u16, body: &str) -> Self {
        self.responses.insert(
            path.to_string(),
            HttpResponse {
                status,
                body: body.to_string(),
            },
        );
        self
    }

    fn requests(&self) -> Vec<(Method, String, Option<String>)> {
        self.seen.lock().unwrap().clone()
    }
}

impl HttpTransport for Recorded {
    fn endpoint(&self) -> String {
        "10.0.0.2:8090".into()
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        self.seen
            .lock()
            .unwrap()
            .push((method, path.to_string(), json_body.map(str::to_string)));
        if let Some(failure) = &self.fails {
            return Err(failure.clone());
        }
        // A PATCH to a known sender's staged endpoint is accepted, the way
        // the device accepts it: 200 with the staged document echoed back.
        if method == Method::Patch {
            if let Some(response) = self.responses.get(path) {
                return Ok(response.clone());
            }
        }
        Ok(self.responses.get(path).cloned().unwrap_or(HttpResponse {
            status: 404,
            body: include_str!("fixtures/bmd-converter/error-unknown-sender.json").to_string(),
        }))
    }
}

#[test]
fn the_video_senders_are_the_three_sdi_channels() {
    let device = NmosClient::with_transport(Recorded::device());

    // The device lists nine senders: three channels × video/audio/ancillary.
    assert_eq!(device.senders().unwrap().len(), 9);

    let video = device.video_senders().unwrap();
    let names: Vec<&str> = video.iter().map(|s| s.description.as_str()).collect();
    assert_eq!(names, ["SDI 1", "SDI 2", "SDI 3"]);
    assert_eq!(video[0].id, SDI1);
}

#[test]
fn a_channel_is_found_by_the_name_a_person_would_type() {
    let device = NmosClient::with_transport(Recorded::device());
    assert_eq!(device.find_video_sender("SDI 1").unwrap().id, SDI1);
    assert_eq!(device.find_video_sender(" sdi 2 ").unwrap().id, SDI2);
}

#[test]
fn asking_for_a_channel_the_device_lacks_says_which_it_has() {
    let device = NmosClient::with_transport(Recorded::device());
    let error = device.find_video_sender("SDI 4").unwrap_err();
    let NmosError::NoSuchSender { name, available } = &error else {
        panic!("wrong error: {error:?}");
    };
    assert_eq!(name, "SDI 4");
    assert_eq!(available, &["SDI 1", "SDI 2", "SDI 3"]);
    assert!(error.what_to_do().contains("SDI 1, SDI 2, SDI 3"));
}

#[test]
fn active_state_reports_transmitting_and_where_to() {
    let device = NmosClient::with_transport(Recorded::device());

    // On the bench at capture time: SDI 1 transmitting, SDI 2 idle.
    let on = device
        .active(&device.find_video_sender("SDI 1").unwrap())
        .unwrap();
    assert!(on.transmitting);
    assert_eq!(on.destination.unwrap().to_string(), "239.10.10.1:5004");

    let off = device
        .active(&device.find_video_sender("SDI 2").unwrap())
        .unwrap();
    assert!(!off.transmitting);
    // An idle sender still has a destination configured — "off" and
    // "unconfigured" are different states and the panel shows both.
    assert_eq!(off.destination.unwrap().to_string(), "239.10.10.2:5005");
}

#[test]
fn the_staged_document_reads_despite_its_auto_ports() {
    let device = NmosClient::with_transport(Recorded::device());
    let staged = device
        .staged(&device.find_video_sender("SDI 1").unwrap())
        .unwrap();
    assert!(staged.transmitting);
    assert_eq!(staged.destination.unwrap().to_string(), "239.10.10.1:5004");
}

#[test]
fn the_format_comes_from_the_devices_own_transport_file() {
    let device = NmosClient::with_transport(Recorded::device());
    let format = device
        .stream_format(&device.find_video_sender("SDI 1").unwrap())
        .unwrap();
    assert_eq!(format.label(), "1920x1080p60");
    assert_eq!(
        format.destination.as_ref().unwrap().to_string(),
        "239.10.10.1:5004"
    );
    assert_eq!(format.expected_packet_rate(), 254_950);
    assert!(format.sdp.contains("a=fmtp:96"), "the SDP is kept verbatim");
    assert!(format.matches(1920, 1080, 60.0));
    assert!(!format.matches(1280, 720, 60.0));
}

#[test]
fn turning_a_sender_on_and_off_always_carries_the_activation() {
    // The hardware lesson this test exists for: master_enable without a
    // paired activate_immediate is accepted and silently does nothing.
    for on in [true, false] {
        let transport = Recorded::device();
        let device = NmosClient::with_transport(&transport);
        let sender = device.find_video_sender("SDI 1").unwrap();
        device.set_transmitting(&sender, on).unwrap();

        let (method, path, body) = transport
            .requests()
            .into_iter()
            .find(|(m, _, _)| *m == Method::Patch)
            .expect("a PATCH was sent");
        assert_eq!(method, Method::Patch);
        assert_eq!(
            path,
            format!("/x-nmos/connection/v1.1/single/senders/{SDI1}/staged")
        );
        let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
        assert_eq!(body["master_enable"], serde_json::json!(on));
        assert_eq!(body["activation"]["mode"], "activate_immediate");
    }
}

#[test]
fn the_video_receivers_are_the_three_sdi_channels() {
    let device = NmosClient::with_transport(Recorded::device());

    // Nine receivers, same three-channels-times-three-essences shape as
    // the senders — this box is bidirectional.
    assert_eq!(device.receivers().unwrap().len(), 9);

    let video = device.video_receivers().unwrap();
    let names: Vec<&str> = video.iter().map(|r| r.description.as_str()).collect();
    assert_eq!(names, ["SDI 1", "SDI 2", "SDI 3"]);
    assert_eq!(video[0].id, RX_SDI1);
}

#[test]
fn a_receiver_is_found_by_the_name_a_person_would_type() {
    let device = NmosClient::with_transport(Recorded::device());
    assert_eq!(device.find_video_receiver("SDI 1").unwrap().id, RX_SDI1);
    assert_eq!(device.find_video_receiver(" sdi 2 ").unwrap().id, RX_SDI2);
}

#[test]
fn asking_for_a_receiver_the_device_lacks_says_which_it_has() {
    let device = NmosClient::with_transport(Recorded::device());
    let error = device.find_video_receiver("SDI 4").unwrap_err();
    let NmosError::NoSuchReceiver { name, available } = &error else {
        panic!("wrong error: {error:?}");
    };
    assert_eq!(name, "SDI 4");
    assert_eq!(available, &["SDI 1", "SDI 2", "SDI 3"]);
    assert!(error.what_to_do().contains("SDI 1, SDI 2, SDI 3"));
}

#[test]
fn receiver_active_and_staged_read_as_idle_before_anything_patches_them() {
    // On the bench at capture time neither receiver had been patched onto
    // anything yet: master_enable false, no multicast group resolved.
    let device = NmosClient::with_transport(Recorded::device());
    let receiver = device.find_video_receiver("SDI 1").unwrap();

    let active = device.receiver_active(&receiver).unwrap();
    assert!(!active.enabled);
    assert_eq!(active.listening_to, None);

    let staged = device.receiver_staged(&receiver).unwrap();
    assert!(!staged.enabled);
    assert_eq!(staged.listening_to, None);
}

#[test]
fn a_patched_receivers_active_document_reads_the_group_it_resolved() {
    // Captured 2026-08-20 from the M4 milestone demo: SDI 1's receiver
    // after `patch_receiver` pointed it at lunalux-pattern's stream. The
    // box resolved its own transport_params from the transport_file this
    // crate sent it — this is what that resolution reads back as.
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/active"),
        200,
        include_str!("fixtures/bmd-converter/receiver-active-sdi1-patched.json"),
    );
    let device = NmosClient::with_transport(transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let active = device.receiver_active(&receiver).unwrap();
    assert!(active.enabled);
    assert_eq!(active.listening_to.unwrap().to_string(), "239.20.20.1:6000");
}

#[test]
fn patching_a_receiver_from_a_non_nmos_senders_own_sdp_always_carries_the_activation() {
    // lunalux-pattern never registers with this box's IS-04, so its own SDP
    // — not a StreamDescription borrowed from another sender — is what a
    // controller actually has on hand at the bench.
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let sdp = include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp");

    device
        .patch_receiver(&receiver, StreamSource::Sdp(sdp), true)
        .unwrap();

    let (method, path, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    assert_eq!(method, Method::Patch);
    assert_eq!(
        path,
        format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/staged")
    );
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    assert_eq!(body["master_enable"], true);
    assert_eq!(body["sender_id"], serde_json::Value::Null);
    assert_eq!(body["activation"]["mode"], "activate_immediate");
    // The bench converter rejects a hand-built transport_params (see
    // patch_receiver's doc comment) but accepts the SDP verbatim.
    assert_eq!(body["transport_file"]["type"], "application/sdp");
    assert_eq!(body["transport_file"]["data"], sdp);
}

#[test]
fn patching_a_receiver_from_an_already_parsed_description_skips_the_reparse() {
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 2").unwrap();
    let sdp = include_str!("fixtures/bmd-converter/transportfile-sdi2.sdp");
    let parsed = lunalux_sdp::parse(sdp).unwrap();

    device
        .patch_receiver(
            &receiver,
            StreamSource::Description(&parsed.description),
            true,
        )
        .unwrap();

    let (_, _, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    let data = body["transport_file"]["data"].as_str().unwrap();
    // Regenerated from the parsed description, not passed through — so this
    // checks the group survived the round trip rather than byte equality.
    assert!(data.contains("239.10.10.2"), "{data}");
}

#[test]
fn a_stream_description_with_no_video_refuses_to_patch_a_receiver() {
    let device = NmosClient::with_transport(Recorded::device());
    let receiver = device.find_video_receiver("SDI 2").unwrap();
    let audio_only = include_str!("../../lunalux-sdp/tests/fixtures/valid_audio_l24.sdp");
    let error = device
        .patch_receiver(&receiver, StreamSource::Sdp(audio_only), true)
        .unwrap_err();
    assert!(
        matches!(error, NmosError::NoTransportFile { .. }),
        "{error:?}"
    );
}

#[test]
fn disconnecting_a_receiver_always_carries_the_activation() {
    // The disable-direction hardware quirk M2-HW-01 confirmed for senders
    // applies here too: master_enable false alone is accepted and does
    // nothing without the paired activate_immediate.
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    device.disconnect_receiver(&receiver).unwrap();

    let (method, path, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    assert_eq!(method, Method::Patch);
    assert_eq!(
        path,
        format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/staged")
    );
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    assert_eq!(body["master_enable"], false);
    assert_eq!(body["activation"]["mode"], "activate_immediate");
}

#[test]
fn a_receiver_that_has_gone_away_is_reported_as_a_missing_channel() {
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/active"),
        404,
        include_str!("fixtures/bmd-converter/error-unknown-sender.json"),
    );
    let device = NmosClient::with_transport(transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let error = device.receiver_active(&receiver).unwrap_err();
    assert!(
        matches!(error, NmosError::NoSuchReceiver { .. }),
        "{error:?}"
    );
}

#[test]
fn an_input_with_nothing_plugged_in_says_so_in_cabling_terms() {
    // The device answers with an SDP that has no video in it when the
    // channel has no signal; that is a "plug something in", not a bug.
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/senders/{SDI2}/transportfile"),
        200,
        "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=SDI 2\r\nt=0 0\r\n",
    );
    let device = NmosClient::with_transport(transport);
    let sender = device.find_video_sender("SDI 2").unwrap();
    let error = device.stream_format(&sender).unwrap_err();
    assert!(
        matches!(error, NmosError::NoTransportFile { .. }),
        "{error:?}"
    );
    assert_eq!(
        error.to_string(),
        "\"SDI 2\" is not describing a video stream"
    );
    assert!(error
        .what_to_do()
        .contains("Plug a video source into the SDI 2 input"));
}

#[test]
fn a_device_that_is_not_answering_names_the_address_and_the_cable() {
    let device = NmosClient::with_transport(Recorded::unplugged());
    let error = device.video_senders().unwrap_err();
    let NmosError::Unreachable { endpoint, .. } = &error else {
        panic!("wrong error: {error:?}");
    };
    assert_eq!(endpoint, "10.0.0.2:8090");
    assert_eq!(
        error.to_string(),
        "cannot reach the video device at 10.0.0.2:8090"
    );
    assert!(error.what_to_do().contains("network cable"));
    assert!(!device.is_reachable());
}

#[test]
fn something_else_answering_on_that_port_is_not_mistaken_for_a_device() {
    let transport =
        Recorded::device().with("/x-nmos/node/v1.3/senders", 200, "<html>router</html>");
    let device = NmosClient::with_transport(transport);
    let error = device.senders().unwrap_err();
    assert!(
        matches!(error, NmosError::NotAnNmosDevice { .. }),
        "{error:?}"
    );
    assert!(error.what_to_do().contains("address and port"));
}

#[test]
fn a_device_with_only_audio_senders_says_it_has_no_video_outputs() {
    let transport = Recorded::device().with(
        "/x-nmos/node/v1.3/senders",
        200,
        r#"[{"id":"a","description":"SDI 1/Audio","label":"a"}]"#,
    );
    let device = NmosClient::with_transport(transport);
    let error = device.video_senders().unwrap_err();
    assert!(matches!(error, NmosError::NoVideoSenders), "{error:?}");
}

#[test]
fn a_sender_that_has_gone_away_is_reported_as_a_missing_channel() {
    // 404 with the device's real error body — the client must turn that
    // into "this device has no video output called …", not "HTTP 404".
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/senders/{SDI1}/active"),
        404,
        include_str!("fixtures/bmd-converter/error-unknown-sender.json"),
    );
    let device = NmosClient::with_transport(transport);
    let sender = device.find_video_sender("SDI 1").unwrap();
    let error = device.active(&sender).unwrap_err();
    assert!(matches!(error, NmosError::NoSuchSender { .. }), "{error:?}");
}

#[test]
fn a_device_that_refuses_a_change_reports_the_refusal_with_its_status() {
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/senders/{SDI1}/staged"),
        500,
        "{\"error\":\"busy\"}",
    );
    let device = NmosClient::with_transport(transport);
    let sender = device.find_video_sender("SDI 1").unwrap();
    let error = device.set_transmitting(&sender, true).unwrap_err();
    let NmosError::Refused { status, .. } = &error else {
        panic!("wrong error: {error:?}");
    };
    assert_eq!(*status, 500);
    // The status belongs in the detail, never in the operator's sentence.
    assert!(error.detail().contains("500"));
    assert!(error.detail().contains("busy"));
}

/// A device that refuses the first `refusals` connections and then behaves.
/// The bench saw exactly this on 2026-08-19: one refused connection from a
/// device that was answering in two milliseconds either side of it.
struct Flaky {
    inner: Recorded,
    refusals: Mutex<u32>,
}

impl HttpTransport for Flaky {
    fn endpoint(&self) -> String {
        self.inner.endpoint()
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        json_body: Option<&str>,
    ) -> Result<HttpResponse, TransportError> {
        {
            let mut left = self.refusals.lock().unwrap();
            if *left > 0 {
                *left -= 1;
                return Err(TransportError::Unreachable(
                    "10.0.0.2:8090: Connection refused".into(),
                ));
            }
        }
        self.inner.request(method, path, json_body)
    }
}

#[test]
fn a_single_refused_connection_does_not_lose_the_device() {
    let device = NmosClient::with_transport(Flaky {
        inner: Recorded::device(),
        refusals: Mutex::new(2),
    });
    // Two refusals, then the real answer: a read gets through.
    assert_eq!(device.video_senders().unwrap().len(), 3);
}

#[test]
fn a_device_that_stays_away_is_still_reported_as_unreachable() {
    let device = NmosClient::with_transport(Flaky {
        inner: Recorded::device(),
        refusals: Mutex::new(99),
    });
    let error = device.video_senders().unwrap_err();
    assert!(matches!(error, NmosError::Unreachable { .. }), "{error:?}");
}
