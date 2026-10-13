//! N-29 (ADR 0037): the OBS output's destination box asks the machine for
//! a group, and whether a typed one is free — through the C ABI, over the
//! real loopback door, with the engine's port read from the settings the
//! way a plugin's is.
//!
//! One file of its own because it points `$LUNALUX_CONFIG` at settings of
//! its own, which is process-wide.

use std::ffi::{c_char, CStr, CString};
use std::io::{Read, Write};
use std::net::{SocketAddrV4, TcpListener, TcpStream};
use std::sync::Arc;

use lunalux_ffi::{
    lunalux_group_check, lunalux_group_suggest, LL_ERR_CONFIG, LL_ERR_OPEN, LL_GROUP_TAKEN, LL_OK,
};
use lunalux_nmos_node::{Identity, Node, NodeConfig};
use lunalux_node_service::{GroupCheck, GroupOracle, GroupSuggestion, Service};

/// The-brain's Pattern 1 on 239.21.12.1; everything else free.
struct Network;

impl GroupOracle for Network {
    fn suggest(&self, _for: &str, count: usize) -> Result<GroupSuggestion, String> {
        Ok(GroupSuggestion {
            groups: (0..count as u8)
                .map(|n| SocketAddrV4::new([239, 21, 10, 3 + n].into(), 5004))
                .collect(),
            pool: "239.21.10.1–239.21.10.254 port 5004".into(),
        })
    }
    fn check(&self, group: SocketAddrV4, _for: &str) -> GroupCheck {
        GroupCheck {
            group,
            in_use_by: if group.ip().octets() == [239, 21, 12, 1] {
                vec!["the-brain · Pattern 1".into()]
            } else {
                Vec::new()
            },
            reserved: None,
            unchecked: None,
        }
    }
}

fn host() -> u16 {
    let node = Arc::new(Node::new(NodeConfig::default(), Identity::in_memory()));
    let service = Arc::new(Service::new(node));
    service.answer_groups(Network);
    let listener = TcpListener::bind("127.0.0.1:0").expect("a free port");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            answer(&service, stream);
        }
    });
    port
}

fn answer(service: &Service, mut stream: TcpStream) {
    let mut raw = Vec::new();
    let mut chunk = [0u8; 4096];
    let (head, body) = loop {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return,
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
        }
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            continue;
        };
        let head = String::from_utf8_lossy(&raw[..split]).to_string();
        let length: usize = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().ok())?
            })
            .unwrap_or(0);
        if raw.len() >= split + 4 + length {
            break (
                head,
                String::from_utf8_lossy(&raw[split + 4..split + 4 + length]).to_string(),
            );
        }
    };
    let mut start = head.lines().next().unwrap_or_default().split_whitespace();
    let method = start.next().unwrap_or_default().to_string();
    let path = start.next().unwrap_or_default().to_string();
    let answer = service.respond(&method, &path, Some(&body));
    let payload = answer.body.to_string();
    let _ = stream.write_all(
        format!(
            "HTTP/1.1 {} OK\r\nContent-Type: application/json\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{payload}",
            answer.status,
            payload.len()
        )
        .as_bytes(),
    );
}

/// The settings a plugin reads its engine's port from.
fn settings_with_engine_on(port: u16) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("lunalux-ffi-groups-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, format!("[bench]\nport = {port}\n")).unwrap();
    path
}

fn read(buffer: &[u8]) -> String {
    CStr::from_bytes_until_nul(buffer)
        .unwrap()
        .to_str()
        .unwrap()
        .to_string()
}

fn check(group: &str) -> (i32, String) {
    let group = CString::new(group).unwrap();
    let sender = CString::new("OBS").unwrap();
    let mut sentence = [0u8; 256];
    // SAFETY: two NUL-terminated strings and a buffer of its stated size.
    let code = unsafe {
        lunalux_group_check(
            group.as_ptr(),
            sender.as_ptr(),
            sentence.as_mut_ptr().cast::<c_char>(),
            sentence.len(),
        )
    };
    (code, read(&sentence))
}

#[test]
fn the_obs_output_is_offered_a_group_and_told_who_has_a_typed_one() {
    std::env::set_var("LUNALUX_CONFIG", settings_with_engine_on(host()));

    let sender = CString::new("OBS").unwrap();
    let mut out = [0u8; 64];
    // SAFETY: a NUL-terminated string and a buffer of its stated size.
    let code = unsafe {
        lunalux_group_suggest(
            sender.as_ptr(),
            out.as_mut_ptr().cast::<c_char>(),
            out.len(),
        )
    };
    assert_eq!(code, LL_OK);
    assert_eq!(read(&out), "239.21.10.3:5004");

    assert_eq!(
        check("239.21.10.3:5004"),
        (LL_OK, "239.21.10.3 is free.".into())
    );
    assert_eq!(
        check("239.21.12.1:5021"),
        (
            LL_GROUP_TAKEN,
            "239.21.12.1 is in use by the-brain · Pattern 1.".into()
        )
    );
    assert_eq!(
        check("239.21.12.1").0,
        LL_ERR_CONFIG,
        "a group needs its port"
    );

    // No engine on this machine: said, never a made-up group.
    let closed = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::env::set_var("LUNALUX_CONFIG", settings_with_engine_on(closed));
    let (code, why) = check("239.21.10.3:5004");
    assert_eq!(code, LL_ERR_OPEN);
    assert!(why.contains("not running"), "{why}");
}
