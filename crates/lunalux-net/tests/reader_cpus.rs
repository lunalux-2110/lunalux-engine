//! LX-16: a receive reader runs on the CPUs it is given, from its first
//! read and after a join.
//!
//! On the-brain, a reader sharing a CPU with its flow's receive softirq
//! lost packets at the socket in every second it did so (MV-29). The
//! default keeps readers off the CPUs the media NIC's interrupts are
//! pinned to; this checks the mechanism with an explicit list
//! (`LUNALUX_RX_CPUS`), because loopback has no interrupts to keep off.
//!
//! One test in its own file: it sets a process-wide variable, and every
//! `lunalux-rx` thread in the process is read as this test's.
#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::time::{Duration, Instant};

use lunalux_net::{
    BufferPool, FlowJoin, InterfaceSelector, ReceivePathPreference, RxConfig, RxReaders, RxSocket,
    RxSocketConfig,
};
use lunalux_ports::free_port;
use lunalux_timebase::{SystemTimeBase, TimeBase};

/// `Cpus_allowed_list` of every thread of this process named `lunalux-rx`.
fn readers_allowed() -> Vec<String> {
    let mut out = Vec::new();
    for task in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        if comm.trim() != "lunalux-rx" {
            continue;
        }
        let status = std::fs::read_to_string(task.path().join("status")).unwrap_or_default();
        if let Some(line) = status.lines().find(|l| l.starts_with("Cpus_allowed_list:")) {
            out.push(line.split_once(':').unwrap().1.trim().to_string());
        }
    }
    out
}

fn this_process_allowed() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find(|l| l.starts_with("Cpus_allowed_list:"))
        .unwrap();
    line.split_once(':').unwrap().1.trim().to_string()
}

fn within(limit: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let until = Instant::now() + limit;
    while Instant::now() < until {
        if condition() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    condition()
}

#[test]
fn readers_run_on_the_configured_cpus_from_spawn_and_after_a_join() {
    let process = this_process_allowed();
    // Two CPUs this process may use (one twice on a one-CPU box).
    let cpus: Vec<u32> = process
        .split(',')
        .flat_map(|range| {
            let (a, b) = range.split_once('-').unwrap_or((range, range));
            a.parse::<u32>().unwrap()..=b.parse::<u32>().unwrap()
        })
        .collect();
    let first = cpus[0].to_string();
    let second = cpus.get(1).unwrap_or(&cpus[0]).to_string();
    std::env::set_var("LUNALUX_RX_CPUS", &first);

    let timebase: Arc<dyn TimeBase> = Arc::new(SystemTimeBase::new());
    let config = RxConfig::new(1024)
        .with_path(ReceivePathPreference::Socket)
        .with_readers(RxReaders::PerFlow)
        .with_flow_headroom(1);
    let bind = |port| RxSocketConfig {
        bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, port),
        interface: InterfaceSelector::Default,
        sources: Vec::new(),
        recv_buffer_bytes: 1 << 20,
        reuse_port: true,
    };
    let socket = RxSocket::bind(&bind(free_port())).unwrap();
    let pool = BufferPool::new(1024, 2048).unwrap();
    let (mut thread, _flows) =
        lunalux_net::spawn_rx_flows(vec![socket], pool, Arc::clone(&timebase), &config).unwrap();

    // One reader for the flow, one parked for the headroom: both placed
    // before the spawn returned.
    let placed = readers_allowed();
    assert_eq!(placed.len(), 2, "two readers: {placed:?}");
    assert!(
        placed.iter().all(|cpus| *cpus == first),
        "every reader on CPU {first}: {placed:?}"
    );

    // A join re-reads the setting and places the slot's reader: the parked
    // one moves, the running one stays.
    std::env::set_var("LUNALUX_RX_CPUS", &second);
    let _joined = thread
        .join_flow(&FlowJoin {
            bind: SocketAddrV4::new(Ipv4Addr::LOCALHOST, free_port()),
            interface: InterfaceSelector::Default,
            sources: Vec::new(),
        })
        .unwrap();
    assert!(
        within(Duration::from_secs(2), || {
            let mut now = readers_allowed();
            now.sort();
            let mut want = vec![first.clone(), second.clone()];
            want.sort();
            now == want
        }),
        "one reader on {first}, the joined one on {second}: {:?}",
        readers_allowed()
    );
    thread.shutdown();
    std::env::set_var("LUNALUX_RX_CPUS", "off");

    // `off` from the start: readers run wherever the process may.
    let socket = RxSocket::bind(&bind(free_port())).unwrap();
    let pool = BufferPool::new(1024, 2048).unwrap();
    let (thread, _flows) =
        lunalux_net::spawn_rx_flows(vec![socket], pool, timebase, &config).unwrap();
    assert!(
        within(Duration::from_secs(2), || {
            let now = readers_allowed();
            now.len() == 2 && now.iter().all(|cpus| *cpus == process)
        }),
        "readers left on the process's CPUs ({process}): {:?}",
        readers_allowed()
    );
    thread.shutdown();
    std::env::remove_var("LUNALUX_RX_CPUS");
}
