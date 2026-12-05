//! Read-only foreground workload sampling. This module is independent of egui.
mod network;
pub(crate) mod procfs;
mod scope;

use crate::platform::elapsed_clock;
use crossbeam_channel::{Receiver, Sender, TryRecvError, bounded};
use procfs::{Io, Stat};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    time::{Duration, Instant},
};

pub use procfs::ProcessId;

#[derive(Clone, Copy, Debug)]
pub struct Target {
    pub(crate) leader: ProcessId,
    pub(crate) interactive: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sampling {
    pub interval: Duration,
    pub discovery: Duration,
    pub pss: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Status {
    Idle,
    Unavailable,
    Active,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Rates {
    pub storage_read: Option<f64>,
    pub storage_write: Option<f64>,
    pub logical_read: Option<f64>,
    pub logical_write: Option<f64>,
    pub reads: Option<f64>,
    pub writes: Option<f64>,
}

#[derive(Debug)]
pub struct Process {
    pub id: ProcessId,
    pub parent: u32,
    pub group: u32,
    pub name: String,
    pub command_line: Option<String>,
    pub state: char,
    pub threads: Option<u32>,
    pub elapsed: Duration,
    pub user: Option<f64>,
    pub kernel: Option<f64>,
    pub cpu: Option<f64>,
    pub resident: Option<u64>,
    pub virtual_bytes: Option<u64>,
    pub pss: Option<u64>,
    pub io: Rates,
    pub canceled_write: Option<i64>,
}

#[derive(Debug)]
pub struct Snapshot {
    pub status: Status,
    pub group: Option<u32>,
    pub processes: Vec<Process>,
    pub cpu: Option<f64>,
    pub logical_cpus: Option<u32>,
    pub ram: Option<u64>,
    pub resident: Option<u64>,
    pub virtual_bytes: Option<u64>,
    pub peak_resident: Option<u64>,
    pub pss: Option<u64>,
    pub io: Rates,
    pub total_read: Option<u64>,
    pub total_write: Option<u64>,
    pub io_partial: bool,
    pub restricted_io: bool,
    pub scoped_storage: Option<scope::Storage>,
    pub nested_terminal: bool,
    pub network: network::Snapshot,
    /// Changes whenever the foreground group or its stable identity changes.
    pub workload: u64,
    pub collect_time: Duration,
}

impl Snapshot {
    fn empty(status: Status, collector: &Collector) -> Self {
        Self {
            status,
            group: None,
            processes: Vec::new(),
            cpu: None,
            logical_cpus: collector.logical_cpus,
            ram: collector.ram,
            resident: None,
            virtual_bytes: None,
            peak_resident: None,
            pss: None,
            io: Rates::default(),
            total_read: None,
            total_write: None,
            io_partial: false,
            restricted_io: false,
            scoped_storage: None,
            nested_terminal: false,
            network: network::Snapshot::default(),
            workload: collector.workload,
            collect_time: Duration::ZERO,
        }
    }
}

fn sysconf(name: libc::c_int) -> Option<u64> {
    // SAFETY: sysconf accepts a selector and does not access caller memory.
    let result = unsafe { libc::sysconf(name) };
    (result > 0).then_some(result as u64)
}

fn members(
    stats: &[Stat],
    leader: &Stat,
    group: u32,
    interactive_root: bool,
) -> HashSet<ProcessId> {
    let mut selected = HashSet::new();
    let mut parents = HashMap::<_, Vec<_>>::new();
    let mut queue = VecDeque::new();
    for stat in stats.iter().filter(|stat| stat.live()) {
        parents.entry(stat.parent).or_default().push(stat);
        if stat.group == group
            && stat.session == leader.session
            && stat.tty == leader.tty
            && selected.insert(stat.id)
        {
            queue.push_back(stat);
        }
    }
    while let Some(parent) = queue.pop_front() {
        if interactive_root && parent.id.pid == group {
            continue;
        }
        for child in parents.get(&parent.id.pid).into_iter().flatten() {
            let same_terminal = child.session == parent.session && child.tty == parent.tty;
            // sudo, script and similar foreground wrappers can own a nested PTY.
            // Admit it only through a live ancestor and a controlling session
            // leader. Detached descendants without a terminal remain out of scope.
            let nested_terminal = child.session == child.id.pid
                && child.tty != 0
                && child.foreground > 0
                && child.tty != parent.tty;
            if parent.id.started <= child.id.started
                && (same_terminal || nested_terminal)
                && selected.insert(child.id)
            {
                queue.push_back(child);
            }
        }
    }
    selected
}

struct Sample {
    parent: u32,
    user: Option<u64>,
    kernel: Option<u64>,
    io: Io,
    command_line: Option<String>,
    pss: Option<u64>,
}

struct Collector {
    generation: u64,
    group: Option<u32>,
    workload: u64,
    discovery_at: Option<Duration>,
    detail_at: Option<Duration>,
    last_sample: Option<Duration>,
    member_ids: HashSet<ProcessId>,
    previous: HashMap<ProcessId, Sample>,
    total_read: Option<u64>,
    total_write: Option<u64>,
    peak_resident: Option<u64>,
    network: network::Tracker,
    scopes: scope::Tracker,
    ram: Option<u64>,
    ticks: Option<u64>,
    page_size: Option<u64>,
    logical_cpus: Option<u32>,
}

impl Collector {
    fn new() -> Self {
        Self {
            generation: 0,
            group: None,
            workload: 0,
            discovery_at: None,
            detail_at: None,
            last_sample: None,
            member_ids: HashSet::new(),
            previous: HashMap::new(),
            total_read: None,
            total_write: None,
            peak_resident: None,
            network: network::Tracker::default(),
            scopes: scope::Tracker::default(),
            ram: procfs::memory_kib("/proc/meminfo", "MemTotal"),
            ticks: sysconf(libc::_SC_CLK_TCK),
            page_size: sysconf(libc::_SC_PAGESIZE),
            logical_cpus: sysconf(libc::_SC_NPROCESSORS_ONLN).and_then(|n| n.try_into().ok()),
        }
    }

    fn reset_workload(&mut self, group: Option<u32>) {
        self.group = group;
        self.workload = self.workload.wrapping_add(1);
        self.discovery_at = None;
        self.detail_at = None;
        self.last_sample = None;
        self.member_ids.clear();
        self.previous.clear();
        self.total_read = None;
        self.total_write = None;
        self.peak_resident = None;
        self.network = network::Tracker::default();
        self.scopes = scope::Tracker::default();
    }

    fn anchor(target: Target) -> Option<Stat> {
        // Linux exports the controlling PTY's foreground PGID as tpgid in
        // stat. Pin discovery to the original leader identity and its tty.
        let leader = Stat::read(target.leader.pid)?;
        (leader.id == target.leader
            && leader.session == leader.id.pid
            && leader.tty != 0
            && leader.foreground > 0
            && leader.live())
        .then_some(leader)
    }

    fn collect(&mut self, request: Request) -> Snapshot {
        let started = Instant::now();
        let mut snapshot = self.sample(request);
        snapshot.collect_time = started.elapsed();
        snapshot
    }

    fn sample(&mut self, request: Request) -> Snapshot {
        if self.generation != request.generation {
            self.reset_workload(None);
            self.generation = request.generation;
        }
        let Some(leader) = Self::anchor(request.target) else {
            self.reset_workload(None);
            return Snapshot::empty(Status::Unavailable, self);
        };
        let Ok(group) = u32::try_from(leader.foreground) else {
            return Snapshot::empty(Status::Unavailable, self);
        };
        let now = elapsed_clock();
        let elapsed = self
            .last_sample
            .map(|previous| now.saturating_sub(previous));
        if self.group != Some(group)
            || elapsed.is_some_and(|gap| gap > request.sampling.interval * 4)
        {
            self.reset_workload(Some(group));
        }

        let owned = |stat: &Stat| stat.session == leader.session && stat.tty == leader.tty;
        let discover = self
            .discovery_at
            .is_none_or(|t| now - t >= request.sampling.discovery);
        let stats: Vec<_> = if discover {
            let Ok(all) = procfs::discover() else {
                return Snapshot::empty(Status::Unavailable, self);
            };
            self.discovery_at = Some(now);
            all.collect()
        } else {
            self.member_ids
                .iter()
                .filter_map(|id| Stat::read(id.pid).filter(|stat| stat.id == *id))
                .collect()
        };
        let group_leader = if group == leader.id.pid {
            Some(&leader)
        } else {
            stats
                .iter()
                .find(|stat| stat.id.pid == group && owned(stat))
        };
        // exec can replace the original shell while preserving its PID,
        // start tick and process group. Check what is actually running.
        let interactive_root = group_leader.is_some_and(|stat| {
            (stat.id != request.target.leader || request.target.interactive)
                && is_shell(&stat.name)
                && procfs::command_line(stat.id.pid).is_some_and(|args| interactive_args(&args))
        });
        let current = members(&stats, &leader, group, interactive_root);
        // A group with no surviving identity cannot safely inherit the last
        // sample's rates, peak or totals even if its numeric PGID matches.
        if !self.member_ids.is_empty() && self.member_ids.is_disjoint(&current) {
            self.reset_workload(Some(group));
        }
        self.member_ids = current;
        let same_foreground = || {
            Self::anchor(request.target)
                .is_some_and(|end| end.foreground == leader.foreground && end.tty == leader.tty)
        };
        if interactive_root
            && self.member_ids.len() == 1
            && group_leader
                .is_some_and(|root| root.state == 'S' && self.member_ids.contains(&root.id))
        {
            // The idle shell needs discovery, but there are no metrics to read.
            self.previous.clear();
            self.last_sample = None;
            self.total_read = None;
            self.total_write = None;
            self.peak_resident = None;
            self.network = network::Tracker::default();
            self.scopes = scope::Tracker::default();
            return if same_foreground() {
                Snapshot::empty(Status::Idle, self)
            } else {
                self.reset_workload(None);
                Snapshot::empty(Status::Unavailable, self)
            };
        }

        let stats = stats
            .into_iter()
            .filter(|s| self.member_ids.contains(&s.id));
        let detailed = request
            .sampling
            .pss
            .is_some_and(|interval| self.detail_at.is_none_or(|time| now - time >= interval));
        if detailed {
            self.detail_at = Some(now);
        }
        let dt = self
            .last_sample
            .replace(now)
            .map(|t| (now - t).as_secs_f64())
            .filter(|t| *t > 0.);
        let mut snapshot = Snapshot::empty(Status::Active, self);
        snapshot.group = Some(group);
        let mut next = HashMap::with_capacity(self.member_ids.len());
        // Linux can fold waited-for children's I/O into their parent. Omit
        // that interval for parents of previously observed children that left.
        let reaping_parents: HashSet<_> = self
            .previous
            .iter()
            .filter(|(id, _)| !self.member_ids.contains(id))
            .map(|(_, sample)| sample.parent)
            .collect();
        let mut sockets = network::Candidates::default();
        for stat in stats {
            let previous = self.previous.get(&stat.id);
            let (io, restricted_io) = Io::read(stat.id.pid);
            let command_line = match previous {
                Some(sample) if !discover => sample.command_line.clone(),
                _ => procfs::command_line(stat.id.pid),
            };
            let resident = self
                .page_size
                .and_then(|size| procfs::resident(&stat, size));
            let pss = if detailed {
                procfs::memory_kib(&format!("/proc/{}/smaps_rollup", stat.id.pid), "Pss")
            } else if request.sampling.pss.is_some() {
                previous.and_then(|p| p.pss)
            } else {
                None
            };
            let descriptors = network::socket_inodes(stat.id.pid);
            // PID paths can change while reading several files. Discard the
            // entire sample for that PID on identity, tty or group changes.
            if !Stat::read(stat.id.pid).is_some_and(|checked| {
                checked.id == stat.id
                    && checked.live()
                    && checked.session == stat.session
                    && checked.tty == stat.tty
                    && checked.group == stat.group
                    && checked.parent == stat.parent
            }) {
                continue;
            }
            snapshot.restricted_io |= restricted_io;
            snapshot.nested_terminal |= !owned(&stat);
            sockets.add(descriptors);
            let seconds = |value: Option<u64>| Some(value? as f64 / self.ticks? as f64);
            let cpu = previous.and_then(|p| {
                Some(
                    seconds(Some(
                        delta(p.user, stat.user)?.checked_add(delta(p.kernel, stat.kernel)?)?,
                    ))? / dt?
                        * 100.,
                )
            });
            let io_rates = previous
                .zip(dt)
                .filter(|_| !reaping_parents.contains(&stat.id.pid))
                .map(|(p, dt)| {
                    accumulate(
                        &mut self.total_read,
                        delta(p.io.storage_read, io.storage_read),
                    );
                    accumulate(
                        &mut self.total_write,
                        delta(p.io.storage_write, io.storage_write),
                    );
                    rates(p.io, io, dt)
                })
                .unwrap_or_default();
            snapshot.processes.push(Process {
                id: stat.id,
                parent: stat.parent,
                group: stat.group,
                name: stat.name,
                command_line: command_line.clone(),
                state: stat.state,
                threads: stat.threads,
                elapsed: seconds(Some(stat.id.started)).map_or(Duration::ZERO, |started| {
                    Duration::from_secs_f64((now.as_secs_f64() - started).max(0.))
                }),
                user: seconds(stat.user),
                kernel: seconds(stat.kernel),
                cpu,
                resident,
                virtual_bytes: stat.virtual_bytes,
                pss,
                io: io_rates,
                canceled_write: io.canceled,
            });
            next.insert(
                stat.id,
                Sample {
                    parent: stat.parent,
                    user: stat.user,
                    kernel: stat.kernel,
                    io,
                    command_line,
                    pss,
                },
            );
        }
        let scopes = (snapshot.restricted_io || sockets.restricted)
            .then(|| scope::Workload::read(&snapshot.processes));
        if sockets.restricted
            && let Some(scopes) = &scopes
        {
            sockets.cgroups.extend(scopes.cgroup_ids());
        }
        snapshot.network = self.network.sample(sockets, now);
        if snapshot.restricted_io {
            snapshot.scoped_storage = scopes
                .as_ref()
                .and_then(|scope| self.scopes.sample(scope, now));
        } else {
            self.scopes = scope::Tracker::default();
        }
        if !same_foreground() {
            self.reset_workload(None);
            return Snapshot::empty(Status::Unavailable, self);
        }
        self.aggregate(snapshot, next)
    }

    fn aggregate(&mut self, mut snapshot: Snapshot, next: HashMap<ProcessId, Sample>) -> Snapshot {
        if snapshot.processes.is_empty() {
            self.previous.clear();
            self.discovery_at = None;
            return Snapshot::empty(Status::Unavailable, self);
        }
        snapshot.processes.sort_unstable_by_key(|p| p.id);
        snapshot.cpu = sum(snapshot.processes.iter().map(|p| p.cpu));
        // Complete memory estimates only; a partial RSS or PSS sum is misleading.
        snapshot.resident = snapshot.processes.iter().map(|p| p.resident).sum();
        snapshot.virtual_bytes = snapshot.processes.iter().map(|p| p.virtual_bytes).sum();
        snapshot.pss = snapshot.processes.iter().map(|p| p.pss).sum();
        self.peak_resident = self.peak_resident.max(snapshot.resident);
        snapshot.peak_resident = self.peak_resident;
        let total =
            |get: fn(&Rates) -> Option<f64>| sum(snapshot.processes.iter().map(|p| get(&p.io)));
        snapshot.io = Rates {
            storage_read: total(|r| r.storage_read),
            storage_write: total(|r| r.storage_write),
            logical_read: total(|r| r.logical_read),
            logical_write: total(|r| r.logical_write),
            reads: total(|r| r.reads),
            writes: total(|r| r.writes),
        };
        snapshot.io_partial = snapshot
            .processes
            .iter()
            .any(|p| p.io.storage_read.is_none() || p.io.storage_write.is_none());
        snapshot.total_read = self.total_read;
        snapshot.total_write = self.total_write;
        self.previous = next;
        snapshot
    }
}

fn is_shell(name: &str) -> bool {
    matches!(name, "bash" | "fish" | "zsh" | "sh" | "dash" | "ksh")
}

fn interactive_args(command_line: &str) -> bool {
    let mut has_script = false;
    let mut interactive = false;
    let mut args = command_line.split_whitespace().skip(1);
    while let Some(arg) = args.next() {
        if matches!(arg, "--rcfile" | "--init-file") {
            args.next();
        } else if arg == "--command" {
            return false;
        } else if let Some(flags) = arg
            .strip_prefix('-')
            .filter(|flags| !flags.starts_with('-'))
        {
            if flags.contains('c') {
                return false;
            }
            interactive |= flags.contains('i');
        } else if !arg.starts_with("--") {
            has_script = true;
        }
    }
    interactive || !has_script
}

fn delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    after?.checked_sub(before?)
}

fn accumulate(total: &mut Option<u64>, delta: Option<u64>) {
    if let Some(delta) = delta {
        *total = Some(total.unwrap_or_default().saturating_add(delta));
    }
}

fn sum(values: impl Iterator<Item = Option<f64>>) -> Option<f64> {
    values.flatten().reduce(|a, b| a + b)
}

fn rates(before: Io, after: Io, seconds: f64) -> Rates {
    let rate = |a, b| delta(a, b).map(|value| value as f64 / seconds);
    Rates {
        storage_read: rate(before.storage_read, after.storage_read),
        storage_write: rate(before.storage_write, after.storage_write),
        logical_read: rate(before.logical_read, after.logical_read),
        logical_write: rate(before.logical_write, after.logical_write),
        reads: rate(before.reads, after.reads),
        writes: rate(before.writes, after.writes),
    }
}

#[derive(Clone, Copy)]
struct Request {
    target: Target,
    sampling: Sampling,
    generation: u64,
}

/// Lazily starts one sampler. It blocks without work until the visible
/// sidebar requests a sample. Only one request/result can be in flight.
#[derive(Default)]
pub struct Monitor {
    worker: Option<Worker>,
}

struct Worker {
    requests: Sender<Request>,
    results: Receiver<(u64, Snapshot)>,
    pending: bool,
}

impl Monitor {
    pub fn poll(&mut self) -> Option<(u64, Snapshot)> {
        let worker = self.worker.as_mut()?;
        match worker.results.try_recv() {
            Ok(result) => {
                worker.pending = false;
                Some(result)
            }
            Err(TryRecvError::Disconnected) => {
                self.worker = None;
                None
            }
            Err(TryRecvError::Empty) => None,
        }
    }

    pub fn request(
        &mut self,
        target: Target,
        sampling: Sampling,
        generation: u64,
        wake: impl Fn() + Send + 'static,
    ) -> std::io::Result<bool> {
        if self.worker.is_none() {
            let (requests, work) = bounded::<Request>(1);
            let (publish, results) = bounded(1);
            std::thread::Builder::new()
                .name("tide-resource-monitor".into())
                .spawn(move || {
                    let mut collector = Collector::new();
                    while let Ok(request) = work.recv() {
                        let snapshot = collector.collect(request);
                        if publish.send((request.generation, snapshot)).is_err() {
                            break;
                        }
                        wake();
                    }
                })?;
            self.worker = Some(Worker {
                requests,
                results,
                pending: false,
            });
        }
        let worker = self.worker.as_mut().unwrap();
        if worker.pending {
            return Ok(false);
        }
        worker
            .requests
            .try_send(Request {
                target,
                sampling,
                generation,
            })
            .map_err(std::io::Error::other)?;
        worker.pending = true;
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stat(pid: u32, parent: u32, group: u32, started: u64, state: char) -> Stat {
        Stat {
            id: ProcessId { pid, started },
            name: "fixture".into(),
            parent,
            group,
            session: 1,
            tty: 32,
            foreground: 10,
            state,
            user: None,
            kernel: None,
            threads: None,
            virtual_bytes: None,
            rss_pages: None,
        }
    }

    #[test]
    fn pipelines_and_descendants_exclude_background_and_reused_parent_pids() {
        let stats = [
            stat(10, 1, 10, 100, 'S'),
            stat(11, 1, 10, 102, 'R'),
            stat(12, 10, 12, 104, 'S'),
            stat(13, 12, 12, 105, 'S'),
            stat(14, 1, 14, 107, 'R'),
            stat(15, 12, 15, 80, 'S'),
            stat(16, 1, 10, 110, 'Z'),
        ];
        let ids = members(&stats, &stats[0], 10, false);
        assert_eq!(ids, stats[..4].iter().map(|s| s.id).collect());
        assert_eq!(
            members(&stats, &stats[0], 10, true),
            stats[..2].iter().map(|s| s.id).collect()
        );
    }

    #[test]
    fn rates_distinguish_cached_reads_missing_fields_and_resets() {
        let before = Io {
            storage_read: Some(8),
            storage_write: Some(1024),
            logical_read: Some(10),
            reads: Some(1),
            ..Default::default()
        };
        let after = Io {
            storage_read: Some(8),
            storage_write: Some(0),
            logical_read: Some(110),
            reads: Some(3),
            ..Default::default()
        };
        let rate = rates(before, after, 0.5);
        assert_eq!(
            (
                rate.storage_read,
                rate.storage_write,
                rate.logical_read,
                rate.reads,
                rate.writes
            ),
            (Some(0.), None, Some(200.), Some(4.), None)
        );
    }
}
