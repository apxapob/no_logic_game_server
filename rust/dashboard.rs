//! Host diagnostics, isolated from the game protocol and log files.
mod history;
use crate::{Prefixed, config::Config, state::Shared};
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use history::{History, Row};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use sysinfo::{Networks, System};
use tokio::{sync::watch, task::JoinHandle};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

const HOUR: Duration = Duration::from_secs(3600);

#[derive(Clone, Copy, Default, serde::Serialize)]
struct Capacity {
    memory: u64,
    disk: u64,
}

struct Host {
    system: System,
    network: Networks,
    last: Instant,
    capacity: Capacity,
}
impl Host {
    fn new() -> Self {
        let mut system = System::new();
        system.refresh_cpu_usage();
        Self {
            system,
            network: Networks::new_with_refreshed_list(),
            last: Instant::now(),
            capacity: Capacity::default(),
        }
    }

    fn sample(&mut self, directory: &Path, online: usize, rooms: usize) -> Result<(Row, String)> {
        let disk = fs2::statvfs(directory)?;
        let free = disk.available_space();
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        self.network.refresh(true);
        let elapsed = self.last.elapsed().as_secs_f64().max(0.001);
        self.last = Instant::now();
        let cpu = (self.system.global_cpu_usage().clamp(0., 100.) * 100.).round() as u64;
        let ram = self.system.used_memory();
        self.capacity = Capacity {
            memory: self.system.total_memory(),
            disk: disk.total_space(),
        };
        let rx = self.network.values().map(|n| n.received()).sum::<u64>();
        let tx = self.network.values().map(|n| n.transmitted()).sum::<u64>();
        let now = chrono::Utc::now().timestamp() as u64;
        let row = [now, 1, cpu, ram, free, rx, tx, online as u64, rooms as u64];
        let live = json!({"time":now, "cpu":cpu as f64/100., "memory":ram, "disk":free,
            "incoming":(rx as f64/elapsed).round(), "outgoing":(tx as f64/elapsed).round(),
            "players":online, "rooms":rooms, "capacity":self.capacity});
        Ok((row, live.to_string()))
    }
}

pub fn start(
    cfg: &Config,
    state: Shared,
    mut stop: watch::Receiver<bool>,
) -> Option<(watch::Receiver<String>, JoinHandle<()>)> {
    let path = cfg.s("diagnosticsHtmlPath").trim();
    if path.is_empty() {
        return None;
    }
    let path = PathBuf::from(path);
    let endpoint = cfg.s("diagnosticsWsUrl").to_owned();
    let (tx, rx) = watch::channel(String::new());
    // OS counters, reading history and snapshot copies run off the game executor.
    let task = tokio::task::spawn_blocking(move || {
        let directory = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        if let Err(e) = fs::create_dir_all(directory) {
            eprintln!("Cannot create diagnostics directory: {e}");
            return;
        }
        let mut history = if path.exists() {
            match History::restore(&path) {
                Ok(data) => data,
                Err(e) => {
                    eprintln!("Cannot read diagnostics history, starting fresh: {e}");
                    History::default()
                }
            }
        } else {
            History::default()
        };
        let mut host = Host::new();
        tokio::runtime::Handle::current().block_on(async {
            let second = Duration::from_secs(1);
            // Sample near the middle of a wall-clock second so normal scheduler
            // jitter cannot move two adjacent observations into the same row.
            let ms = chrono::Utc::now().timestamp_subsec_millis();
            let delay = Duration::from_millis(u64::from(1500 - ms));
            let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + delay, second);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut next = Instant::now();
            let mut writer: Option<JoinHandle<bool>> = None;
            let mut dirty = false;
            let mut failed = false;
            loop {
                tokio::select! {
                    _ = stop.changed() => break,
                    _ = tick.tick() => {}
                }
                let Ok((online, rooms)) = state.query(|s| (s.online(), s.rooms.len())).await else {
                    break;
                };
                let (sample, live) = match host.sample(directory, online, rooms) {
                    Ok(data) => data,
                    Err(e) => {
                        if !failed {
                            eprintln!("Cannot sample diagnostics: {e}");
                        }
                        failed = true;
                        continue;
                    }
                };
                failed = false;
                tx.send_replace(live);
                history.record(sample);
                dirty = true;
                if writer.as_ref().is_some_and(|job| job.is_finished())
                    && !writer.take().unwrap().await.unwrap_or(false)
                {
                    next = Instant::now() + Duration::from_secs(60);
                }
                if Instant::now() >= next && writer.is_none() {
                    let snapshot = history.clone();
                    let dest = path.clone();
                    let url = endpoint.clone();
                    let capacity = host.capacity;
                    writer = Some(tokio::task::spawn_blocking(move || {
                        if let Err(e) = snapshot.publish(&dest, &url, capacity) {
                            eprintln!("Cannot write diagnostics: {e}");
                            return false;
                        }
                        true
                    }));
                    dirty = false;
                    next = Instant::now() + HOUR;
                }
            }
            if let Some(job) = writer {
                dirty |= !job.await.unwrap_or(false);
            }
            if dirty && let Err(e) = history.publish(&path, &endpoint, host.capacity) {
                eprintln!("Cannot save diagnostics on shutdown: {e}");
            }
        });
    });
    Some((rx, task))
}

pub async fn stream(
    mut ws: WebSocketStream<Prefixed>,
    mut live: watch::Receiver<String>,
    mut stop: watch::Receiver<bool>,
    control_limit: usize,
) -> Result<()> {
    live.mark_changed();
    let mut remaining = control_limit;
    loop {
        tokio::select! {
            _ = stop.changed() => break,
            changed = live.changed() => {
                if changed.is_err() { break; }
                remaining = control_limit;
                let frame = live.borrow_and_update().clone();
                if !frame.is_empty() {
                    tokio::time::timeout(Duration::from_secs(5), ws.send(Message::text(frame))).await??;
                }
            }
            // Read-only. Never route observer messages to the game protocol.
            msg = ws.next() => match msg {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) if remaining > 0 => {
                    remaining -= 1;
                    tokio::time::timeout(Duration::from_secs(5), ws.flush()).await??;
                }
                _ => break,
            }
        }
    }
    Ok(())
}
