//! Sample CPU time and resident memory for a Linux process tree.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use serde::Serialize;

use crate::isolation::IsolatedEnv;
use crate::mcp_footprint::checked_output;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Clone, Copy)]
pub(crate) struct ProcUnits {
    ticks: f64,
    page_mib: f64,
}

impl ProcUnits {
    pub(crate) async fn read(iso: &IsolatedEnv) -> Result<Self> {
        let mut command = Command::new("getconf");
        iso.configure_command(&mut command);
        let ticks = checked_output(command.arg("CLK_TCK"))
            .await?
            .trim()
            .parse::<f64>()?;
        let mut command = Command::new("getconf");
        iso.configure_command(&mut command);
        let page_size = checked_output(command.arg("PAGESIZE"))
            .await?
            .trim()
            .parse::<f64>()?;
        Ok(Self {
            ticks,
            page_mib: page_size / 1048576.0,
        })
    }

    pub(crate) fn process(self, pid: u32) -> Option<Process> {
        let path = PathBuf::from(format!("/proc/{pid}/stat"));
        let stat = fs::read_to_string(path).ok()?;
        let (_, fields) = stat.rsplit_once(')')?;
        let mut fields = fields.split_whitespace();
        let ppid = fields.nth(1)?.parse().ok()?;
        let user = fields.nth(9)?.parse::<f64>().ok()?;
        let system = fields.next()?.parse::<f64>().ok()?;
        let child_user = fields.next()?.parse::<f64>().ok()?;
        let child_system = fields.next()?.parse::<f64>().ok()?;
        let start = fields.nth(4)?.parse().ok()?;
        let rss = fields.nth(1)?.parse::<f64>().ok()?;
        Some(Process {
            ppid,
            start,
            cpu_s: (user + system) / self.ticks,
            finished_children_cpu_s: (child_user + child_system) / self.ticks,
            rss_mib: rss * self.page_mib,
        })
    }

    pub(crate) fn snapshot(self, pid: u32) -> Snapshot {
        let mut rows = BTreeMap::new();
        if let Ok(entries) = fs::read_dir("/proc") {
            for entry in entries.flatten() {
                if let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() {
                    if let Some(process) = self.process(pid) {
                        rows.insert(pid, process);
                    }
                }
            }
        }
        let mut descendants = BTreeSet::from([pid]);
        loop {
            let count = descendants.len();
            for (&id, process) in &rows {
                if descendants.contains(&process.ppid) {
                    descendants.insert(id);
                }
            }
            if descendants.len() == count {
                break;
            }
        }
        descendants.remove(&pid);
        let children = descendants
            .into_iter()
            .filter_map(|id| {
                let argv = fs::read(format!("/proc/{id}/cmdline")).ok()?;
                let role = if argv
                    .split(|&byte| byte == 0)
                    .any(|arg| arg == b"extract-worker")
                {
                    "worker"
                } else {
                    "other"
                };
                Some((
                    id,
                    ChildProcess {
                        process: rows.remove(&id)?,
                        role,
                    },
                ))
            })
            .collect();
        Snapshot {
            parent: rows.remove(&pid),
            children,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct Process {
    ppid: u32,
    pub(crate) start: u64,
    pub(crate) cpu_s: f64,
    /// Processor time of the child processes that ended and were waited for.
    #[serde(skip)]
    pub(crate) finished_children_cpu_s: f64,
    pub(crate) rss_mib: f64,
}

#[derive(Serialize)]
pub(crate) struct ChildProcess {
    #[serde(flatten)]
    pub(crate) process: Process,
    pub(crate) role: &'static str,
}

#[derive(Serialize)]
pub(crate) struct Snapshot {
    pub(crate) parent: Option<Process>,
    pub(crate) children: BTreeMap<u32, ChildProcess>,
}

pub(crate) struct Sampler {
    stop: Sender<()>,
    thread: Option<JoinHandle<Samples>>,
}

#[derive(Default, Serialize)]
pub(crate) struct Peaks {
    pub(crate) parent: f64,
    pub(crate) worker: f64,
    pub(crate) other: f64,
    pub(crate) tree: f64,
}

#[derive(Default)]
pub(crate) struct Samples {
    pub(crate) peaks: Peaks,
    pub(crate) observed_children: BTreeMap<u32, u64>,
}

impl Sampler {
    pub(crate) fn start(units: ProcUnits, pid: u32) -> Self {
        let (stop, signal) = mpsc::channel();
        let thread = thread::spawn(move || {
            let mut samples = Samples::default();
            loop {
                let snapshot = units.snapshot(pid);
                let mut worker = 0.0;
                let mut other = 0.0;
                for (id, child) in snapshot.children {
                    if child.role == "worker" {
                        worker += child.process.rss_mib;
                    } else {
                        other += child.process.rss_mib;
                    }
                    samples.observed_children.insert(id, child.process.start);
                }
                samples.peaks.worker = samples.peaks.worker.max(worker);
                samples.peaks.other = samples.peaks.other.max(other);
                if let Some(parent) = snapshot.parent {
                    samples.peaks.parent = samples.peaks.parent.max(parent.rss_mib);
                    samples.peaks.tree = samples.peaks.tree.max(parent.rss_mib + worker + other);
                }
                if !matches!(
                    signal.recv_timeout(Duration::from_millis(50)),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    break;
                }
            }
            samples
        });
        Self {
            stop,
            thread: Some(thread),
        }
    }

    pub(crate) fn finish(&mut self) -> std::thread::Result<Samples> {
        let _ = self.stop.send(());
        self.thread
            .take()
            .map(|thread| thread.join())
            .unwrap_or_else(|| Ok(Samples::default()))
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}
