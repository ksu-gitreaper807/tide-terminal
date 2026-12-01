//! Linux accounting. Each stat record is tied to a PID and its start tick.
use std::{
    fs,
    io::{self, Read},
};

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct ProcessId {
    pub pid: u32,
    pub started: u64,
}

#[derive(Debug)]
pub(super) struct Stat {
    pub id: ProcessId,
    pub name: String,
    pub parent: u32,
    pub group: u32,
    pub session: u32,
    pub tty: i64,
    pub foreground: i64,
    pub state: char,
    pub user: Option<u64>,
    pub kernel: Option<u64>,
    pub threads: Option<u32>,
    pub virtual_bytes: Option<u64>,
    pub rss_pages: Option<u64>,
}

pub(crate) fn stat_fields(pid: u32, text: &str) -> Option<(&str, &str)> {
    let (head, fields) = text.rsplit_once(") ")?;
    let (prefix, name) = head.split_once(" (")?;
    (prefix.parse::<u32>().ok()? == pid).then_some((name, fields))
}

impl Stat {
    fn parse(pid: u32, text: &str) -> Option<Self> {
        let (name, fields) = stat_fields(pid, text)?;
        let mut fields = fields.split_whitespace().enumerate();
        let mut field = |index| fields.find(|(i, _)| *i == index).map(|(_, s)| s);
        let state = field(0)?.chars().next()?;
        let parent = field(1)?.parse().ok()?;
        let group = field(2)?.parse().ok()?;
        let session = field(3)?.parse().ok()?;
        let tty = field(4)?.parse().ok()?;
        let foreground = field(5)?.parse().ok()?;
        let user = field(11)?.parse().ok();
        let kernel = field(12)?.parse().ok();
        let threads = field(17)?.parse().ok();
        let started = field(19)?.parse().ok()?;
        let virtual_bytes = field(20).and_then(|s| s.parse().ok());
        let rss_pages = field(21).and_then(|s| s.parse().ok());
        Some(Self {
            id: ProcessId { pid, started },
            name: name.chars().filter(|c| !c.is_control()).collect(),
            parent,
            group,
            session,
            tty,
            foreground,
            state,
            user,
            kernel,
            threads,
            virtual_bytes,
            rss_pages,
        })
    }

    pub fn read(pid: u32) -> Option<Self> {
        let bytes = fs::read(format!("/proc/{pid}/stat")).ok()?;
        Self::parse(pid, &String::from_utf8_lossy(&bytes))
    }

    pub fn live(&self) -> bool {
        !matches!(self.state, 'Z' | 'X' | 'x')
    }
}

pub(super) fn discover() -> io::Result<impl Iterator<Item = Stat>> {
    Ok(fs::read_dir("/proc")?
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .filter_map(Stat::read))
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Io {
    pub storage_read: Option<u64>,
    pub storage_write: Option<u64>,
    pub logical_read: Option<u64>,
    pub logical_write: Option<u64>,
    pub reads: Option<u64>,
    pub writes: Option<u64>,
    pub canceled: Option<i64>,
}

impl Io {
    fn parse(text: &str) -> Self {
        let mut io = Self::default();
        for (key, value) in text.lines().filter_map(|line| line.split_once(':')) {
            let value = value.trim();
            match key {
                "read_bytes" => io.storage_read = value.parse().ok(),
                "write_bytes" => io.storage_write = value.parse().ok(),
                "rchar" => io.logical_read = value.parse().ok(),
                "wchar" => io.logical_write = value.parse().ok(),
                "syscr" => io.reads = value.parse().ok(),
                "syscw" => io.writes = value.parse().ok(),
                "cancelled_write_bytes" => io.canceled = value.parse().ok(),
                _ => (),
            }
        }
        io
    }

    pub fn read(pid: u32) -> (Self, bool) {
        match fs::read_to_string(format!("/proc/{pid}/io")) {
            Ok(text) => (Self::parse(&text), false),
            Err(error) => (
                Self::default(),
                error.kind() == io::ErrorKind::PermissionDenied,
            ),
        }
    }
}

pub(super) fn memory_kib(path: &str, key: &str) -> Option<u64> {
    fs::read_to_string(path).ok()?.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        if name != key {
            return None;
        }
        value
            .split_whitespace()
            .next()?
            .parse::<u64>()
            .ok()?
            .checked_mul(1024)
    })
}

pub(super) fn resident(stat: &Stat, page_size: u64) -> Option<u64> {
    stat.rss_pages
        .and_then(|pages| pages.checked_mul(page_size))
        .or_else(|| {
            let text = fs::read_to_string(format!("/proc/{}/statm", stat.id.pid)).ok()?;
            text.split_whitespace()
                .nth(1)?
                .parse::<u64>()
                .ok()?
                .checked_mul(page_size)
        })
        .or_else(|| memory_kib(&format!("/proc/{}/status", stat.id.pid), "VmRSS"))
}

pub(super) fn command_line(pid: u32) -> Option<String> {
    let mut bytes = Vec::new();
    fs::File::open(format!("/proc/{pid}/cmdline"))
        .ok()?
        .take(4096)
        .read_to_end(&mut bytes)
        .ok()?;
    let mut display = String::from_utf8_lossy(&bytes).into_owned();
    while display.ends_with('\0') {
        display.pop();
    }
    display = display
        .chars()
        .filter_map(|c| match c {
            '\0' => Some(' '),
            c if c.is_control() => None,
            c => Some(c),
        })
        .collect();
    (!display.is_empty()).then_some(display)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stat_parsing_handles_embedded_parentheses_and_rejects_unmatched_pid() {
        let text = "12 (weird ) name) S 10 12 11 34816 12 0 0 0 0 0 200 30 0 0 20 0 4 0 100 8192 2";
        let stat = Stat::parse(12, text).unwrap();
        assert_eq!(
            (stat.name.as_str(), stat.id.started, stat.foreground),
            ("weird ) name", 100, 12)
        );
        assert_eq!(
            (stat.user, stat.kernel, stat.threads, stat.rss_pages),
            (Some(200), Some(30), Some(4), Some(2))
        );
        assert!(Stat::parse(13, text).is_none());
        assert!(Stat::parse(12, "12 (weird) S").is_none());
    }

    #[test]
    fn io_parser_keeps_unavailable_fields_and_signed_cancellations() {
        let io =
            Io::parse("rchar: 400\nread_bytes: 0\nwrite_bytes: bad\ncancelled_write_bytes: -32\n");
        assert_eq!(
            (
                io.logical_read,
                io.storage_read,
                io.storage_write,
                io.canceled
            ),
            (Some(400), Some(0), None, Some(-32))
        );
    }
}
