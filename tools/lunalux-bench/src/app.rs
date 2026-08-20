//! The tool's shared state: one device, one bench interface, one results
//! directory, one run at a time.
//!
//! Locks are fine here and everywhere else in this tool — it is control
//! plane, not the hot path (conventions.md). What matters is that no lock
//! is ever held while something slow happens: the status poller does its
//! device and network work first and only then swaps the result in, so a
//! browser polling the page never waits on a device that has been
//! unplugged.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunalux_net::find_interface;
use lunalux_nmos::{NmosClient, StreamSource, TcpTransport};

use crate::catalog;
use crate::results::ResultsStore;
use crate::run::{self, RunContext, RunHandle, RunRequest, RunState};
use crate::status::{self, BenchStatus};

/// How often the bench status refreshes when nobody is running a test.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

pub struct App {
    device: NmosClient<TcpTransport>,
    interface: String,
    results: ResultsStore,
    status: Mutex<BenchStatus>,
    /// The current run, or the last one that finished — the UI keeps
    /// showing a finished run's verdict until another is started.
    run: Mutex<Option<Arc<RunHandle>>>,
    measuring: Arc<AtomicBool>,
}

impl App {
    pub fn new(
        host: &str,
        port: u16,
        interface: &str,
        results_root: std::path::PathBuf,
    ) -> Arc<Self> {
        let device = NmosClient::connect(host, port);
        let status = status::poll(&device, interface, false);
        Arc::new(Self {
            device,
            interface: interface.to_string(),
            results: ResultsStore::new(results_root),
            status: Mutex::new(status),
            run: Mutex::new(None),
            measuring: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Starts the background poll that keeps the status panel live.
    pub fn spawn_status_poller(self: &Arc<Self>) {
        let app = Arc::clone(self);
        std::thread::Builder::new()
            .name("bench-status".into())
            .spawn(move || loop {
                app.refresh_status();
                std::thread::sleep(POLL_INTERVAL);
            })
            .expect("a thread for the status poll");
    }

    /// Polls the device and the wire, then publishes the result.
    ///
    /// While a measurement is running the wire is left alone: joining the
    /// same group from a second socket adds work to the very kernel path
    /// the bench is measuring.
    pub fn refresh_status(&self) {
        let sample_arrival = !self.measuring.load(Ordering::Relaxed);
        let fresh = status::poll(&self.device, &self.interface, sample_arrival);
        *self.status.lock().unwrap() = fresh;
    }

    pub fn status(&self) -> BenchStatus {
        self.status.lock().unwrap().clone()
    }

    pub fn results(&self) -> &ResultsStore {
        &self.results
    }

    /// The current or most recent run.
    pub fn run_state(&self) -> Option<RunState> {
        self.run
            .lock()
            .unwrap()
            .as_ref()
            .map(|handle| handle.snapshot())
    }

    /// Starts a test. Refused while another is still going: two runs would
    /// share an interface and each would be measuring the other's load.
    pub fn start_run(&self, request: RunRequest) -> Result<(), String> {
        let Some(test) = catalog::find(&request.test_id) else {
            return Err(format!("There is no test called \"{}\".", request.test_id));
        };
        let mut current = self.run.lock().unwrap();
        if current.as_ref().is_some_and(|run| !run.is_finished()) {
            return Err("A test is already running — stop it first.".to_string());
        }
        let context = RunContext {
            device: self.device.clone(),
            interface: self.interface.clone(),
            interface_address: self.interface_address(),
            results: self.results.clone(),
            measuring: Arc::clone(&self.measuring),
        };
        *current = Some(run::spawn(context, test, request));
        Ok(())
    }

    pub fn stop_run(&self) {
        if let Some(run) = self.run.lock().unwrap().as_ref() {
            run.stop();
        }
    }

    /// The operator pressed Continue on a guided step.
    pub fn confirm_step(&self) {
        if let Some(run) = self.run.lock().unwrap().as_ref() {
            run.confirm();
        }
    }

    /// Switches a channel on or off by hand, from the status panel. Tests
    /// do this for themselves; this is for the operator who just wants the
    /// picture on.
    pub fn set_channel(&self, channel: &str, on: bool) -> Result<(), String> {
        let sender = self
            .device
            .find_video_sender(channel)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        self.device
            .set_transmitting(&sender, on)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        // The panel should show the change without waiting for the next
        // poll, and the device needs a moment before it is true.
        std::thread::sleep(Duration::from_millis(400));
        self.refresh_status();
        Ok(())
    }

    /// Points the box's receiver for `channel` (e.g. `"SDI 1"`) at the
    /// stream described by the SDP file at `sdp_path` and switches it on —
    /// the M4 demo's "patch the box onto lunalux-pattern" step, driven from
    /// the panel instead of curl. `sdp_path` is what `lunalux-pattern
    /// --sdp-out <path>` writes.
    pub fn patch_receiver(&self, channel: &str, sdp_path: &str) -> Result<(), String> {
        let receiver = self
            .device
            .find_video_receiver(channel)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        let sdp = std::fs::read_to_string(sdp_path)
            .map_err(|e| format!("Could not read {sdp_path}: {e}"))?;
        self.device
            .patch_receiver(&receiver, StreamSource::Sdp(&sdp), true)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        std::thread::sleep(Duration::from_millis(400));
        self.refresh_status();
        Ok(())
    }

    /// Switches a receiver off by hand, from the panel.
    pub fn disconnect_receiver(&self, channel: &str) -> Result<(), String> {
        let receiver = self
            .device
            .find_video_receiver(channel)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        self.device
            .disconnect_receiver(&receiver)
            .map_err(|e| format!("{} {}", e, e.what_to_do()))?;
        std::thread::sleep(Duration::from_millis(400));
        self.refresh_status();
        Ok(())
    }

    fn interface_address(&self) -> Option<Ipv4Addr> {
        find_interface(&self.interface)
            .ok()
            .flatten()
            .and_then(|i| i.primary_ipv4())
    }
}
