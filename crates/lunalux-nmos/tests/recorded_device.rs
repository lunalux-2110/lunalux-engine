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
    Activation, Essence, HttpResponse, HttpTransport, Method, NmosClient, NmosError, StreamSource,
    TransportError,
};

/// The three devices this box lists — one per SDI channel. IS-05 is a
/// property of a *device*, so which device a sender belongs to is what
/// decides where its routing changes go.
const DEV_SDI1: &str = "d8fad1d0-e39f-5b8b-9ae9-5bd5436a416b";

/// The connection API this box publishes in every device's `controls` —
/// v1.0 and v1.1 are both offered and v1.1 is the one that must be picked.
const CONNECTION_V1_1: &str = "http://10.0.0.2:8090/x-nmos/connection/v1.1";

const SDI1: &str = "709b6c4f-e935-5b71-a323-8f93ceb872c7";
const SDI2: &str = "3f552504-c2ee-5647-9bbc-07749f2f0336";

// Receiver ids, captured from the same bench device 2026-08-20 alongside
// the sender fixtures above — this is a Blackmagic bidirectional 2110
// converter, so every SDI channel is both a sender (SDI-in to network) and
// a receiver (network to SDI-out).
const RX_SDI1: &str = "15ca603c-a351-5d90-86c0-8d965fe6110b";
const RX_SDI2: &str = "9e3f5bb1-2aa9-53a5-8367-9236228c3839";

/// SDI 1's **audio** receiver — a separate resource with its own
/// `caps` (`audio/L24`), which is the fact NMOS-FIX-01 turns on: the
/// controller patched the video one and nothing ever carried the sound.
const RX_SDI1_AUDIO: &str = "80f27354-3665-54d1-a157-ec3c6337db28";

/// SDI 1's audio sender, from the same capture.
const SDI1_AUDIO: &str = "4bfb3e6a-e82e-5f83-94bc-8deb60cc87d7";

/// A transport file carrying **both** essences, the shape LunaLux's own
/// senders publish: a `sync-test` pattern is a picture and its beeps off
/// one media clock, so one sender describes both in one file. Written for
/// this test rather than recorded — the recorded files are the converter's
/// own, and it serves one essence per sender.
const BOTH_ESSENCES: &str = "v=0\r\n\
     o=- 1 1 IN IP4 10.0.0.9\r\n\
     s=Pattern 1\r\n\
     t=0 0\r\n\
     m=video 5004 RTP/AVP 96\r\n\
     c=IN IP4 239.20.20.1/64\r\n\
     a=rtpmap:96 raw/90000\r\n\
     a=fmtp:96 sampling=YCbCr-4:2:2; depth=10; width=1920; height=1080; \
     exactframerate=60; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPN;\r\n\
     a=mediaclk:direct=0\r\n\
     m=audio 5006 RTP/AVP 97\r\n\
     c=IN IP4 239.20.20.2/64\r\n\
     a=rtpmap:97 L24/48000/2\r\n\
     a=ptime:1\r\n\
     a=mediaclk:direct=0\r\n";

/// SDI 1/Audio's transport file, in the shape 2110-30 gives one. Also
/// written rather than recorded: the bench's SDI inputs had no signal on
/// the day the audio senders were captured, so the box had no audio
/// transport file to serve.
const AUDIO_ONLY: &str = "v=0\r\n\
     o=- 2626469105 185 IN IP4 10.0.0.2\r\n\
     s=SDI 1/Audio\r\n\
     t=0 0\r\n\
     m=audio 5006 RTP/AVP 97\r\n\
     c=IN IP4 239.10.10.2/255\r\n\
     a=rtpmap:97 L24/48000/2\r\n\
     a=ptime:1\r\n\
     a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127\r\n\
     a=mediaclk:direct=0\r\n";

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
        ok(
            "/x-nmos/node/v1.3/devices".into(),
            include_str!("fixtures/bmd-converter/devices.json"),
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
            // The transport file lives where the sender's `manifest_href`
            // says it does — `/x-manifest/…`, not the IS-05 location this
            // client used to build. Only this one is recorded, so a client
            // that goes back to guessing fails here rather than passing by
            // luck (M6-02's finding, M6-05's fix).
            ok(format!("/x-manifest/senders/{id}/manifest"), sdp);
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

/// OBS-10: what the bench converter says its SDI outputs can be given,
/// read from its own recorded answer — `video/raw`, and so not a PyroWave
/// flow. This is the fact a controller must not offer a -22 sender past.
#[test]
fn the_converter_says_its_sdi_outputs_take_uncompressed_video_only() {
    let device = NmosClient::with_transport(Recorded::device());
    for receiver in device.video_receivers().unwrap() {
        assert_eq!(receiver.media_types, ["video/raw"], "{receiver:?}");
        assert!(receiver.accepts("video/raw"));
        assert!(!receiver.accepts("video/pyrowave"), "{receiver:?}");
        // ADR 0035 decision 9: it advertises no large-packet cap, so it
        // takes the standard size and never a large-packet sender.
        assert_eq!(receiver.max_udp, None, "{receiver:?}");
        assert!(!receiver.takes_datagram(Some(8020)), "{receiver:?}");
    }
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

/// N-12: "Patch at hh:mm:ss" stages the same PATCH with a scheduled
/// absolute activation — the wall-clock moment in TAI, 37 s ahead of UTC.
#[test]
fn a_scheduled_patch_carries_its_tai_moment() {
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let sdp = include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp");

    // 2026-09-28 12:00:00.250 UTC.
    let when = Activation::at_unix_ms(1_790_596_800_250);
    assert_eq!(when, Activation::At("1790596837:250000000".into()));
    device
        .patch_receiver_at(&receiver, StreamSource::Sdp(sdp), true, &when)
        .unwrap();

    let (_, _, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    assert_eq!(body["activation"]["mode"], "activate_scheduled_absolute");
    assert_eq!(body["activation"]["requested_time"], "1790596837:250000000");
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
        &format!("/x-manifest/senders/{SDI2}/manifest"),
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
        refusals: Mutex::new(1),
    });
    // One refusal, then the real answer: a read gets through. One retry
    // since N-26 (it was two): a struggling device is asked less, not more.
    assert_eq!(device.video_senders().unwrap().len(), 3);
}

#[test]
fn a_background_poll_asks_once() {
    // N-26: a poll's client attempts each read once — a device that did
    // not answer is asked again on a later pass, not thrice in a second.
    let device = NmosClient::with_transport(Flaky {
        inner: Recorded::device(),
        refusals: Mutex::new(1),
    })
    .with_read_attempts(1);
    assert!(device.video_senders().is_err());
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

// ---------------------------------------------------------------------------
// M6-05's two client fixes, pinned against the same recorded device.
// ---------------------------------------------------------------------------

/// Fix 1 (M6-02's finding). The transport file comes from the address the
/// **sender published**, not one this client builds. Only the published
/// address is recorded, so a client that goes back to guessing gets a 404
/// here rather than passing because the one box we own happens to serve
/// both.
#[test]
fn a_senders_transport_file_is_fetched_from_the_address_it_published() {
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let sender = device.find_video_sender("SDI 1").unwrap();
    assert_eq!(
        sender.manifest_href,
        format!("http://10.0.0.2:8090/x-manifest/senders/{SDI1}/manifest"),
        "the sender list carries the manifest address the device published"
    );

    let sdp = device.transport_file(&sender).unwrap();
    assert!(sdp.contains("239.10.10.1"));

    let asked: Vec<String> = transport
        .requests()
        .into_iter()
        .map(|(_, path, _)| path)
        .collect();
    assert!(
        asked.contains(&format!("/x-manifest/senders/{SDI1}/manifest")),
        "the published address was never asked: {asked:?}"
    );
    assert!(
        !asked.iter().any(|path| path.ends_with("/transportfile")),
        "the guessed IS-05 address was asked anyway: {asked:?}"
    );
}

/// Fix 1's fallback, and its limit. A sender that publishes no manifest is
/// still readable — through the connection API the *device* published, so
/// even the fallback is a discovered address rather than a compiled-in one.
#[test]
fn a_sender_that_publishes_no_manifest_falls_back_to_the_connection_api() {
    let senders = r#"[{
        "id": "no-manifest",
        "description": "SDI 1",
        "label": "SDI 1",
        "device_id": "d8fad1d0-e39f-5b8b-9ae9-5bd5436a416b"
    }]"#;
    let transport = Recorded::device()
        .with("/x-nmos/node/v1.3/senders", 200, senders)
        .with(
            "/x-nmos/connection/v1.1/single/senders/no-manifest/transportfile",
            200,
            include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp"),
        );
    let device = NmosClient::with_transport(&transport);
    let sender = device.find_video_sender("SDI 1").unwrap();
    assert!(sender.manifest_href.is_empty());
    assert!(device.transport_file(&sender).unwrap().contains("m=video"));
}

/// Fix 1's honesty clause: a failure says *which* address was asked, so
/// "the device said the stream is here and it is not" is distinguishable
/// from "LunaLux had to guess".
#[test]
fn a_missing_transport_file_says_which_address_was_asked() {
    let transport = Recorded::device().with(
        &format!("/x-manifest/senders/{SDI1}/manifest"),
        200,
        "v=0\r\no=- 1 1 IN IP4 10.0.0.2\r\ns=SDI 1\r\nt=0 0\r\n",
    );
    let device = NmosClient::with_transport(transport);
    let sender = device.find_video_sender("SDI 1").unwrap();
    let error = device.stream_format(&sender).unwrap_err();
    assert!(
        error.detail().contains("the address the sender published"),
        "{}",
        error.detail()
    );
    assert!(
        error.detail().contains("/x-manifest/"),
        "{}",
        error.detail()
    );
}

/// Fix 2 (M6-03's finding, note 4). The connection API's location *and*
/// version come from the device's own `controls` list. This box offers
/// v1.0 and v1.1; the highest both sides know is the one that must be
/// used, and it must be read rather than assumed even though the answer
/// happens to match what M2-08 hardcoded.
#[test]
fn the_connection_api_is_read_from_the_devices_controls_not_assumed() {
    let device = NmosClient::with_transport(Recorded::device());
    let devices = device.devices().unwrap();
    assert_eq!(devices.len(), 3, "one device per SDI channel");

    let sdi1 = devices.iter().find(|d| d.id == DEV_SDI1).unwrap();
    assert_eq!(sdi1.display_name(), "SDI 1");
    let api = sdi1.connection_api("the bench converter").unwrap();
    assert_eq!(api.base_url, CONNECTION_V1_1);
    assert_eq!(api.version.to_string(), "v1.1", "the highest both speak");

    // And the sender/receiver lists carry the device each belongs to, which
    // is what points a routing change at the right controls list.
    let sender = device.find_video_sender("SDI 1").unwrap();
    assert_eq!(sender.device_id, DEV_SDI1);
    assert_eq!(
        device.find_video_receiver("SDI 1").unwrap().device_id,
        DEV_SDI1
    );
}

/// Fix 2 again, from the other end: the PATCH goes to the URL the device
/// published, and the device list is read once however many resources are
/// touched.
#[test]
fn a_patch_goes_to_the_published_connection_api_and_the_device_list_is_read_once() {
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let sdp = include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp");

    device
        .patch_receiver(&receiver, StreamSource::Sdp(sdp), true)
        .unwrap();
    device.receiver_active(&receiver).unwrap();
    device.disconnect_receiver(&receiver).unwrap();

    let asked = transport.requests();
    let device_reads = asked
        .iter()
        .filter(|(_, path, _)| path == "/x-nmos/node/v1.3/devices")
        .count();
    assert_eq!(
        device_reads, 1,
        "a controller reading a node's resources must not refetch its device list each time"
    );
    let patched: Vec<&String> = asked
        .iter()
        .filter(|(method, _, _)| *method == Method::Patch)
        .map(|(_, path, _)| path)
        .collect();
    assert!(!patched.is_empty());
    for path in patched {
        assert_eq!(
            path,
            &format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/staged")
        );
    }
}

/// Fix 2's refusal, in the exact shape LunaLux's own node has today: it
/// lists devices, and their `controls` are empty because IS-05 arrives with
/// M6-04. A controller must say so by name rather than PATCH a guessed URL
/// and report the 404 that comes back.
#[test]
fn a_node_that_lists_no_connection_api_is_refused_by_name() {
    let transport = Recorded::device().with(
        "/x-nmos/node/v1.3/devices",
        200,
        include_str!("fixtures/lunalux-node/devices.json"),
    );
    let device = NmosClient::with_transport(&transport).called("Bench Mac");
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let sdp = include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp");

    let error = device
        .patch_receiver(&receiver, StreamSource::Sdp(sdp), true)
        .unwrap_err();
    let NmosError::NoConnectionApi {
        node,
        device: named,
        offered,
        needs_authorization,
    } = &error
    else {
        panic!("wrong error: {error:?}");
    };
    assert_eq!(node, "Bench Mac", "a failure names the node by its label");
    assert_eq!(named, "LunaLux");
    assert_eq!(offered, "nothing at all");
    assert!(!needs_authorization);
    assert!(error.to_string().contains("Bench Mac"), "{error}");
    // The list it did give belongs in the detail, next to the message.
    assert!(
        error.detail().contains("nothing at all"),
        "{}",
        error.detail()
    );

    // And nothing was sent: refusing means refusing, not trying anyway.
    assert!(
        !transport
            .requests()
            .iter()
            .any(|(method, _, _)| *method == Method::Patch),
        "a PATCH was sent to a device that never said where to send one"
    );
}

/// A device that does connection management but only for a signed-in
/// controller is a different problem from one that does none, and gets a
/// different sentence.
#[test]
fn a_connection_api_that_wants_a_login_says_that_rather_than_nothing() {
    let devices = r#"[{
        "id": "d8fad1d0-e39f-5b8b-9ae9-5bd5436a416b",
        "label": "SDI 1",
        "controls": [
            {"authorization": true, "href": "https://10.0.0.2/x-nmos/connection/v1.1",
             "type": "urn:x-nmos:control:sr-ctrl/v1.1"}
        ]
    }]"#;
    let device = NmosClient::with_transport(Recorded::device().with(
        "/x-nmos/node/v1.3/devices",
        200,
        devices,
    ))
    .called("locked box");
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let error = device.disconnect_receiver(&receiver).unwrap_err();
    let NmosError::NoConnectionApi {
        needs_authorization,
        ..
    } = &error
    else {
        panic!("wrong error: {error:?}");
    };
    assert!(needs_authorization);
    assert!(
        error.what_to_do().contains("signed-in"),
        "{}",
        error.what_to_do()
    );
}

/// A device offering only a version this client has never spoken is
/// refused the same way, rather than being talked to in a dialect neither
/// side agreed on.
#[test]
fn a_connection_api_version_this_client_does_not_speak_is_refused() {
    let devices = r#"[{
        "id": "d8fad1d0-e39f-5b8b-9ae9-5bd5436a416b",
        "label": "SDI 1",
        "controls": [
            {"authorization": false, "href": "http://10.0.0.2:8090/x-nmos/connection/v2.0",
             "type": "urn:x-nmos:control:sr-ctrl/v2.0"}
        ]
    }]"#;
    let device = NmosClient::with_transport(Recorded::device().with(
        "/x-nmos/node/v1.3/devices",
        200,
        devices,
    ))
    .called("a newer box");
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let error = device.receiver_active(&receiver).unwrap_err();
    assert!(
        matches!(error, NmosError::NoConnectionApi { .. }),
        "{error:?}"
    );
    assert!(
        error.detail().contains("sr-ctrl/v2.0"),
        "{}",
        error.detail()
    );
}

/// A node that will not describe its devices cannot be routed, and says
/// that as a fault in the answer rather than as a missing channel.
#[test]
fn a_node_that_lists_no_devices_at_all_is_a_bad_answer_not_a_missing_channel() {
    let device =
        NmosClient::with_transport(Recorded::device().with("/x-nmos/node/v1.3/devices", 200, "[]"));
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let error = device.receiver_active(&receiver).unwrap_err();
    let NmosError::BadResponse { detail, .. } = &error else {
        panic!("wrong error: {error:?}");
    };
    assert!(detail.contains("lists no devices"), "{detail}");
}

/// The device says which essence each of its receivers takes, and that
/// answer is IS-04's own — no reading of names involved.
#[test]
fn a_receivers_essence_is_read_from_the_format_the_device_publishes() {
    let device = NmosClient::with_transport(Recorded::device());
    let receivers = device.receivers().unwrap();
    let essence = |id: &str| {
        receivers
            .iter()
            .find(|r| r.id == id)
            .map(|r| r.essence)
            .unwrap()
    };
    assert_eq!(essence(RX_SDI1), Essence::Video);
    assert_eq!(essence(RX_SDI1_AUDIO), Essence::Audio);
    // `urn:x-nmos:format:data` is ST 2110-40 ancillary, which this client
    // names rather than lumping in with video.
    assert_eq!(
        essence("e3f9a13d-103f-58e1-a190-887129676cbc"),
        Essence::Ancillary
    );
}

/// The specification's own answer to "which audio goes with this video":
/// the two halves of SDI 1 are tagged into one group, and nothing here
/// parses a name to find that out.
#[test]
fn the_group_hint_puts_a_channels_essences_in_one_group() {
    let device = NmosClient::with_transport(Recorded::device());
    let receivers = device.receivers().unwrap();
    let group = |id: &str| {
        receivers
            .iter()
            .find(|r| r.id == id)
            .and_then(|r| r.group.clone())
            .unwrap()
    };
    let video = group(RX_SDI1);
    let audio = group(RX_SDI1_AUDIO);
    assert_eq!(video.group, "Receive0");
    assert_eq!(audio.group, "Receive0");
    assert_eq!(video.role, "Video");
    assert_eq!(audio.role, "Audio");
    // The box appends its own third field (`…:device`); a group hint is
    // still a group and a role, and the rest is not this client's
    // business.
    assert_ne!(group(RX_SDI2).group, "Receive0");
}

/// The fault NMOS-FIX-01 was raised for, at the layer it lived in: an
/// audio sender's transport file was refused for the crime of not being
/// video, so the controller never had a description to patch with.
#[test]
fn an_audio_senders_transport_file_is_no_longer_refused_for_having_no_video() {
    let transport = Recorded::device().with(
        &format!("/x-manifest/senders/{SDI1_AUDIO}/manifest"),
        200,
        AUDIO_ONLY,
    );
    let device = NmosClient::with_transport(transport);
    let audio = device
        .senders()
        .unwrap()
        .into_iter()
        .find(|s| s.id == SDI1_AUDIO)
        .unwrap();
    assert_eq!(audio.essence, Essence::Audio);
    assert_eq!(device.transport_file(&audio).unwrap(), AUDIO_ONLY);

    // And it describes itself, so a routing page can list it as something
    // to route instead of greying it out as "not sending a picture".
    let sent = device.sent_stream(&audio).unwrap();
    assert_eq!(sent.label(), "L24 48k 2ch");
    assert_eq!(sent.destination().unwrap().to_string(), "239.10.10.2:5006");
}

/// A video sender is still read as video, and still refused when its input
/// has nothing plugged into it — the cabling diagnosis M2-08 wrote.
#[test]
fn a_video_sender_is_still_judged_by_its_video() {
    let transport = Recorded::device().with(
        &format!("/x-manifest/senders/{SDI1}/manifest"),
        200,
        AUDIO_ONLY,
    );
    let device = NmosClient::with_transport(transport);
    let video = device.find_video_sender("SDI 1").unwrap();
    let error = device.transport_file(&video).unwrap_err();
    assert!(
        matches!(error, NmosError::NoTransportFile { .. }),
        "{error:?}"
    );
    assert!(error.detail().contains("no video in them"), "{error:?}");
}

/// The carve: a box that advertised `audio/L24` is handed a description of
/// audio, not one that opens with a video section it never offered to
/// decode. The session header — who sent it, when, what clock it is on —
/// is the whole file's and stays.
#[test]
fn an_audio_receiver_is_handed_the_audio_alone() {
    // The audio receiver accepts a staged PATCH the same way its video
    // twin does; only its video twin's endpoints were captured.
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1_AUDIO}/staged"),
        200,
        "{}",
    );
    let device = NmosClient::with_transport(&transport);
    let audio_in = device
        .receivers()
        .unwrap()
        .into_iter()
        .find(|r| r.id == RX_SDI1_AUDIO)
        .unwrap();

    device
        .patch_receiver(&audio_in, StreamSource::Sdp(BOTH_ESSENCES), true)
        .unwrap();

    let (_, path, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    assert_eq!(
        path,
        format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1_AUDIO}/staged")
    );
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    let sent = body["transport_file"]["data"].as_str().unwrap();
    assert!(sent.contains("m=audio 5006"), "{sent}");
    assert!(!sent.contains("m=video"), "{sent}");
    // The audio's own group, not the video's — the two essences are
    // separate groups on a 2110 plant.
    assert!(sent.contains("239.20.20.2"), "{sent}");
    assert!(!sent.contains("239.20.20.1"), "{sent}");
    assert!(
        sent.contains("s=Pattern 1"),
        "the session header survives: {sent}"
    );
}

/// The carve is not about audio — it is about **one essence per
/// receiver**. Measured on the bench converter 2026-09-20: handed a
/// LunaLux `sync-test` file describing a picture and its beeps, the
/// *video* receiver refused it 400 `setRxPeerSDP Failed: SDP parsing`
/// exactly as the audio one did, and took the video alone with a 200.
#[test]
fn a_video_receiver_is_handed_the_video_alone() {
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();

    device
        .patch_receiver(&receiver, StreamSource::Sdp(BOTH_ESSENCES), true)
        .unwrap();

    let (_, _, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    let sent = body["transport_file"]["data"].as_str().unwrap();
    assert!(sent.contains("m=video 5004"), "{sent}");
    assert!(!sent.contains("m=audio"), "{sent}");
    assert!(sent.contains("239.20.20.1"), "{sent}");
}

/// …and a sender that publishes one essence is passed through byte for
/// byte. Every transport file this project had ever sent a converter
/// before NMOS-FIX-01 was of this shape, so the path proven since M4-05
/// is unchanged — which is the thing a carve could plausibly have broken.
#[test]
fn a_single_essence_file_is_still_handed_over_verbatim() {
    let transport = Recorded::device();
    let device = NmosClient::with_transport(&transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let sdp = include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp");

    device
        .patch_receiver(&receiver, StreamSource::Sdp(sdp), true)
        .unwrap();

    let (_, _, body) = transport
        .requests()
        .into_iter()
        .find(|(m, _, _)| *m == Method::Patch)
        .expect("a PATCH was sent");
    let body: serde_json::Value = serde_json::from_str(&body.unwrap()).unwrap();
    assert_eq!(body["transport_file"]["data"], sdp);
}

/// An audio receiver offered a file with no sound in it is refused before
/// anything is sent, and the sentence says what was missing.
#[test]
fn an_audio_receiver_is_not_offered_a_file_with_no_audio_in_it() {
    let device = NmosClient::with_transport(Recorded::device());
    let audio_in = device
        .receivers()
        .unwrap()
        .into_iter()
        .find(|r| r.id == RX_SDI1_AUDIO)
        .unwrap();
    let video_only = include_str!("fixtures/bmd-converter/transportfile-sdi1.sdp");

    let error = device
        .patch_receiver(&audio_in, StreamSource::Sdp(video_only), true)
        .unwrap_err();

    assert!(error.to_string().contains("SDI 1/Audio"), "{error}");
    assert!(error.detail().contains("no audio"), "{error:?}");
}

/// What the OBS output sent a converter at the 2026-09-23 bench, video half:
/// a canvas left at OBS's 30 fps default.
fn obs_video_sdp(rate: &str) -> String {
    format!(
        "v=0\r\n\
         o=- 4284485155 1 IN IP4 10.0.0.100\r\n\
         s=OBS\r\n\
         t=0 0\r\n\
         m=video 42335 RTP/AVP 96\r\n\
         c=IN IP4 239.21.10.100/64\r\n\
         a=source-filter: incl IN IP4 239.21.10.100 10.0.0.100\r\n\
         a=rtpmap:96 raw/90000\r\n\
         a=fmtp:96 sampling=YCbCr-4:2:2; width=1280; height=720; exactframerate={rate}; \
         depth=10; colorimetry=BT709; PM=2110GPM; SSN=ST2110-20:2017; TP=2110TPW\r\n\
         a=ts-refclk:ptp=IEEE1588-2008:7C-2E-0D-FF-FE-1B-A4-74:127\r\n\
         a=mediaclk:direct=0\r\n"
    )
}

/// The converter's answer to it, 2026-09-21 and again 2026-09-23.
const RATE_REFUSAL: &str = "{\"code\":400,\"error\":\"SDP format refused\",\"debug\":null}";

#[test]
fn a_converter_refusing_30_fps_is_named_as_that_and_not_as_a_fault() {
    // OBS-06. The generic refusal says "try again, then power-cycle the
    // device" — which is what the bench did, and it cost a converter
    // reboot to find out the answer was "set OBS to 60".
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/staged"),
        400,
        RATE_REFUSAL,
    );
    let device = NmosClient::with_transport(transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();
    let sdp = obs_video_sdp("30");

    let error = device
        .patch_receiver(&receiver, StreamSource::Sdp(&sdp), true)
        .unwrap_err();

    let NmosError::RateRefused {
        width,
        height,
        rate,
        ..
    } = &error
    else {
        panic!("wrong error: {error:?}");
    };
    assert_eq!((*width, *height, rate.as_str()), (1280, 720, "30"));
    assert!(
        error.to_string().contains("30 frames per second"),
        "{error}"
    );
    assert!(error.what_to_do().contains("60"), "{}", error.what_to_do());
    assert!(!error.what_to_do().contains("power-cycle"));
    // The device's own words stay findable, in the detail.
    assert!(error.detail().contains("400"));
    assert!(error.detail().contains("SDP format refused"));
}

#[test]
fn a_refusal_at_a_rate_nobody_has_measured_stays_a_plain_refusal() {
    // Only the measured rate is named. A 400 for a 60 fps picture is some
    // other problem, and guessing "it's the frame rate" would send the
    // operator after the one thing that is already right.
    let transport = Recorded::device().with(
        &format!("/x-nmos/connection/v1.1/single/receivers/{RX_SDI1}/staged"),
        400,
        RATE_REFUSAL,
    );
    let device = NmosClient::with_transport(transport);
    let receiver = device.find_video_receiver("SDI 1").unwrap();

    for rate in ["60", "60000/1001", "25"] {
        let sdp = obs_video_sdp(rate);
        let error = device
            .patch_receiver(&receiver, StreamSource::Sdp(&sdp), true)
            .unwrap_err();
        assert!(
            matches!(error, NmosError::Refused { status: 400, .. }),
            "{rate}: {error:?}"
        );
    }
}
