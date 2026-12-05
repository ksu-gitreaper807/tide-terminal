//! Identify Tide's dedicated sudo scopes for block I/O and TCP attribution.
use super::Process;
use std::{
    collections::{HashMap, HashSet},
    fs,
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, Default)]
pub struct Storage {
    pub read: Option<f64>,
    pub write: Option<f64>,
    pub total_read: u64,
    pub total_write: u64,
    pub partial: bool,
}

#[derive(Clone, Copy, Default)]
struct Counters {
    read: u64,
    write: u64,
}

impl Counters {
    fn parse(text: &str) -> Option<Self> {
        let mut totals = Self::default();
        for line in text.lines().filter(|line| !line.is_empty()) {
            let mut fields = line.split_whitespace();
            let (major, minor) = fields.next()?.split_once(':')?;
            major.parse::<u32>().ok()?;
            minor.parse::<u32>().ok()?;
            let (mut read, mut write) = (None, None);
            for field in fields {
                if let Some(value) = field.strip_prefix("rbytes=") {
                    read = Some(value.parse::<u64>().ok()?);
                } else if let Some(value) = field.strip_prefix("wbytes=") {
                    write = Some(value.parse::<u64>().ok()?);
                }
            }
            totals.read = totals.read.saturating_add(read?);
            totals.write = totals.write.saturating_add(write?);
        }
        Some(totals)
    }
}

fn scope(text: &str) -> Option<(&Path, u32)> {
    let group = Path::new(text.lines().find_map(|line| line.strip_prefix("0::"))?);
    if !group.is_absolute()
        || !group
            .components()
            .skip(1)
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let owner = group
        .file_name()?
        .to_str()?
        .strip_prefix("tide-sudo-")?
        .strip_suffix(".scope")?
        .parse()
        .ok()?;
    Some((group.strip_prefix("/").ok()?, owner))
}

struct Scope {
    directory: PathBuf,
    identity: (u64, u64),
}

pub(super) struct Workload {
    scopes: Vec<Scope>,
    partial: bool,
}

impl Workload {
    pub(super) fn read(processes: &[Process]) -> Self {
        let mut memberships = Vec::new();
        for process in processes {
            let Some(group) = fs::read_to_string(format!("/proc/{}/cgroup", process.id.pid)).ok()
            else {
                continue;
            };
            let Some((path, owner)) = scope(&group) else {
                continue;
            };
            if super::Stat::read(process.id.pid)
                .is_some_and(|stat| stat.live() && stat.id == process.id)
            {
                memberships.push((path.to_owned(), owner, process.id.pid));
            }
        }
        // Only use scopes whose launcher is still part of this workload and
        // still belongs to that exact scope.
        let anchored: HashSet<_> = memberships
            .iter()
            .filter(|(_, owner, pid)| owner == pid)
            .map(|(path, _, _)| path.as_path())
            .collect();
        let scopes: Vec<_> = anchored
            .iter()
            .filter_map(|path| {
                let directory = Path::new("/sys/fs/cgroup").join(path);
                let metadata = directory.metadata().ok()?;
                Some(Scope {
                    directory,
                    identity: (metadata.dev(), metadata.ino()),
                })
            })
            .collect();
        let partial = scopes.len() != anchored.len()
            || memberships
                .iter()
                .filter(|(path, _, _)| anchored.contains(path.as_path()))
                .count()
                != processes.len();
        Self { scopes, partial }
    }

    pub(super) fn cgroup_ids(&self) -> impl Iterator<Item = u64> {
        // The socket diagnostic cgroup ID is the cgroup v2 directory inode.
        self.scopes.iter().map(|scope| scope.identity.1)
    }
}

#[derive(Default)]
pub(super) struct Tracker {
    previous: HashMap<(u64, u64), Counters>,
    when: Option<Duration>,
}

impl Tracker {
    pub(super) fn sample(&mut self, workload: &Workload, now: Duration) -> Option<Storage> {
        let mut readings = HashMap::new();
        for scope in &workload.scopes {
            if let Ok(text) = fs::read_to_string(scope.directory.join("io.stat"))
                && let Some(counters) = Counters::parse(&text)
            {
                readings.insert(scope.identity, counters);
            }
        }
        let partial = workload.partial || readings.len() != workload.scopes.len();
        self.update(readings, now, partial)
    }

    fn update(
        &mut self,
        readings: HashMap<(u64, u64), Counters>,
        now: Duration,
        partial: bool,
    ) -> Option<Storage> {
        let dt = self
            .when
            .replace(now)
            .map(|then| now.saturating_sub(then).as_secs_f64())
            .filter(|elapsed| *elapsed > 0.);
        let mut result = Storage {
            partial,
            ..Storage::default()
        };
        for (identity, counters) in &readings {
            result.total_read = result.total_read.saturating_add(counters.read);
            result.total_write = result.total_write.saturating_add(counters.write);
            if let Some((previous, dt)) = self.previous.get(identity).zip(dt) {
                let read = counters.read.checked_sub(previous.read);
                let write = counters.write.checked_sub(previous.write);
                result.partial |= read.is_none() || write.is_none();
                add_rate(&mut result.read, read, dt);
                add_rate(&mut result.write, write, dt);
            } else {
                result.partial = true;
            }
        }
        self.previous = readings;
        (!self.previous.is_empty()).then_some(result)
    }
}

fn add_rate(total: &mut Option<f64>, change: Option<u64>, dt: f64) {
    if let Some(bytes) = change {
        *total = Some(total.unwrap_or(0.) + bytes as f64 / dt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_dedicated_scopes_and_sums_block_device_counters() {
        let path = "0::/user.slice/app.slice/tide-sudo-123.scope\n";
        assert_eq!(
            scope(path),
            Some((Path::new("user.slice/app.slice/tide-sudo-123.scope"), 123))
        );
        assert!(scope("0::/user.slice/background.scope").is_none());
        assert!(scope("0::/../tide-sudo-123.scope").is_none());
        let totals =
            Counters::parse("259:0 rbytes=512 wbytes=1024 rios=2\n259:1 wbytes=64 rbytes=0\n")
                .unwrap();
        assert_eq!((totals.read, totals.write), (512, 1088));
        assert!(Counters::parse("259:0 rios=2").is_none());
    }

    #[test]
    fn scope_rates_use_deltas_and_discard_replaced_cgroup_baselines() {
        let mut tracker = Tracker::default();
        let readings = |inode, read, write| HashMap::from([((1, inode), Counters { read, write })]);
        let first = tracker
            .update(readings(4, 1024, 512), Duration::from_secs(1), false)
            .unwrap();
        assert_eq!((first.read, first.total_read), (None, 1024));
        let next = tracker
            .update(readings(4, 1536, 1024), Duration::from_secs(3), false)
            .unwrap();
        assert_eq!((next.read, next.write), (Some(256.), Some(256.)));
        let other = tracker
            .update(readings(7, 9000, 8000), Duration::from_secs(4), false)
            .unwrap();
        assert_eq!((other.read, other.write), (None, None));
    }
}
