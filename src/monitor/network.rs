//! Attribute Linux TCP_INFO by socket inode or an anchored sudo cgroup.
//! Socket cookies keep the delta baseline tied to the same connection.
use std::{
    collections::{HashMap, HashSet},
    fs, io,
    mem::size_of,
    os::fd::{AsRawFd, FromRawFd, OwnedFd},
    time::{Duration, Instant},
};

type Cookie = (u64, u64);

#[derive(Clone, Copy, Default)]
struct Bytes {
    received: u64,
    acknowledged: u64,
}

#[derive(Default, Debug)]
pub struct Snapshot {
    pub received: Option<f64>,
    pub sent: Option<f64>,
    pub total_received: Option<u64>,
    pub total_sent: Option<u64>,
    pub sockets: Option<usize>,
    pub partial: bool,
}

#[derive(Default)]
pub(super) struct Candidates {
    inodes: HashSet<u64>,
    pub(super) cgroups: HashSet<u64>,
    pub(super) restricted: bool,
    inspected: bool,
}

impl Candidates {
    pub fn add(&mut self, descriptors: io::Result<Self>) {
        match descriptors {
            Ok(set) => {
                self.inodes.extend(set.inodes);
                self.inspected |= set.inspected;
                self.restricted |= set.restricted;
            }
            Err(_) => self.restricted = true,
        }
    }
}

pub(super) fn socket_inodes(pid: u32) -> io::Result<Candidates> {
    let mut result = Candidates::default();
    for entry in fs::read_dir(format!("/proc/{pid}/fd"))? {
        let target = entry.and_then(|entry| fs::read_link(entry.path()));
        match target {
            Ok(link) => {
                result.inspected = true;
                if let Some(inode) = link
                    .to_str()
                    .and_then(|s| s.strip_prefix("socket:[")?.strip_suffix(']')?.parse().ok())
                {
                    result.inodes.insert(inode);
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(_) => result.restricted = true,
        }
    }
    result.inspected |= !result.restricted;
    Ok(result)
}

#[derive(Default)]
pub(super) struct Tracker {
    previous: HashMap<Cookie, Bytes>,
    last: Option<Duration>,
    totals: Bytes,
    observed: bool,
}

impl Tracker {
    pub fn sample(&mut self, candidates: Candidates, now: Duration) -> Snapshot {
        let mut values = HashMap::new();
        let mut partial = candidates.restricted;
        let mut available = candidates.inspected;
        if !candidates.inodes.is_empty() || !candidates.cgroups.is_empty() {
            let v4 = dump_tcp(libc::AF_INET, &candidates, &mut values);
            let v6 = dump_tcp(libc::AF_INET6, &candidates, &mut values);
            partial |= v4.is_err() || v6.is_err();
            available = (available || !values.is_empty()) && (v4.is_ok() || v6.is_ok());
        }
        let dt = self
            .last
            .replace(now)
            .map(|then| now.saturating_sub(then).as_secs_f64());
        let mut change = Bytes::default();
        let mut comparable = values.is_empty() && available && !partial;
        for (key, bytes) in &values {
            let Some(old) = self.previous.get(key) else {
                continue;
            };
            if let (Some(received), Some(sent)) = (
                bytes.received.checked_sub(old.received),
                bytes.acknowledged.checked_sub(old.acknowledged),
            ) {
                comparable = true;
                change.received = change.received.saturating_add(received);
                change.acknowledged = change.acknowledged.saturating_add(sent);
            }
        }
        self.totals.received = self.totals.received.saturating_add(change.received);
        self.totals.acknowledged = self.totals.acknowledged.saturating_add(change.acknowledged);
        self.observed |= comparable;
        let rate = |bytes| {
            dt.filter(|t| *t > 0. && comparable)
                .map(|t| bytes as f64 / t)
        };
        let snapshot = Snapshot {
            received: rate(change.received),
            sent: rate(change.acknowledged),
            total_received: self.observed.then_some(self.totals.received),
            total_sent: self.observed.then_some(self.totals.acknowledged),
            sockets: available.then_some(values.len()),
            partial,
        };
        self.previous = values;
        snapshot
    }
}

const HEADER: usize = 16; // nlmsghdr
const DIAG_REQUEST: usize = 56; // inet_diag_req_v2
const DIAG_MESSAGE: usize = 72; // inet_diag_msg
const SOCK_DIAG_BY_FAMILY: u16 = 20;
const INET_DIAG_INFO: u16 = 2;
const INET_DIAG_CGROUP_ID: u16 = 21;
const TCP_LISTEN: u8 = 10;

fn u16_at(bytes: &[u8], offset: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(
        bytes.get(offset..offset + 2)?.try_into().ok()?,
    ))
}

fn u32_at(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

fn u64_at(bytes: &[u8], offset: usize) -> Option<u64> {
    Some(u64::from_ne_bytes(
        bytes.get(offset..offset + 8)?.try_into().ok()?,
    ))
}

fn aligned(length: usize) -> usize {
    (length + 3) & !3
}

fn tcp_info(message: &[u8], candidates: &Candidates) -> Option<(Cookie, Bytes)> {
    // UAPI fields: idiag_inode, idiag_state and inet_diag_sockid.idiag_cookie.
    let inode = u64::from(u32_at(message, 68)?);
    if inode == 0 || *message.get(1)? == TCP_LISTEN {
        return None;
    }
    let mut belongs = candidates.inodes.contains(&inode);
    if !belongs && candidates.cgroups.is_empty() {
        return None;
    }
    let cookie = u64_at(message, 44)?;
    let mut attrs = message.get(DIAG_MESSAGE..)?;
    let mut bytes = None;
    while attrs.len() >= 4 {
        let length = usize::from(u16_at(attrs, 0)?);
        if length < 4 || length > attrs.len() {
            return None;
        }
        let value = &attrs[4..length];
        match u16_at(attrs, 2)? & 0x3fff {
            INET_DIAG_INFO => {
                // Linux tcp_info ABI offsets of bytes_acked and bytes_received.
                bytes = Some(Bytes {
                    acknowledged: u64_at(value, 120)?,
                    received: u64_at(value, 128)?,
                });
            }
            INET_DIAG_CGROUP_ID => {
                belongs |= u64_at(value, 0).is_some_and(|id| candidates.cgroups.contains(&id));
            }
            _ => (),
        }
        if belongs && let Some(bytes) = bytes {
            return Some(((inode, cookie), bytes));
        }
        attrs = attrs.get(aligned(length)..)?;
    }
    None
}

fn dump_tcp(
    family: i32,
    candidates: &Candidates,
    values: &mut HashMap<Cookie, Bytes>,
) -> io::Result<()> {
    // SAFETY: socket returns a fresh descriptor owned by this function.
    let fd = unsafe {
        libc::socket(
            libc::AF_NETLINK,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC,
            libc::NETLINK_SOCK_DIAG,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };
    let timeout = libc::timeval {
        tv_sec: 0,
        tv_usec: 60_000,
    };
    // SAFETY: timeout is valid storage of the expected type and size.
    let configured = unsafe {
        libc::setsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            std::ptr::from_ref(&timeout).cast(),
            size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if configured < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: zero is valid for sockaddr_nl. pid zero addresses the kernel.
    let mut kernel: libc::sockaddr_nl = unsafe { std::mem::zeroed() };
    kernel.nl_family = libc::AF_NETLINK as libc::sa_family_t;
    let mut request = [0_u8; HEADER + DIAG_REQUEST];
    let size = request.len() as u32;
    request[..4].copy_from_slice(&size.to_ne_bytes());
    request[4..6].copy_from_slice(&SOCK_DIAG_BY_FAMILY.to_ne_bytes());
    request[6..8].copy_from_slice(&0x301_u16.to_ne_bytes()); // NLM_F_REQUEST | NLM_F_DUMP
    request[8..12].copy_from_slice(&1_u32.to_ne_bytes());
    request[HEADER] = family as u8;
    request[HEADER + 1] = libc::IPPROTO_TCP as u8;
    request[HEADER + 2] = 1 << (INET_DIAG_INFO - 1);
    request[HEADER + 4..HEADER + 8].copy_from_slice(&u32::MAX.to_ne_bytes());
    // SAFETY: request and destination buffers stay live through sendto.
    let sent = unsafe {
        libc::sendto(
            fd.as_raw_fd(),
            request.as_ptr().cast(),
            request.len(),
            0,
            std::ptr::from_ref(&kernel).cast(),
            size_of::<libc::sockaddr_nl>() as libc::socklen_t,
        )
    };
    if sent < 0 {
        return Err(io::Error::last_os_error());
    }
    let deadline = Instant::now() + Duration::from_millis(80);
    let mut buffer = [0_u8; 64 * 1024];
    while Instant::now() < deadline {
        let mut sender = kernel;
        let mut sender_size = size_of::<libc::sockaddr_nl>() as libc::socklen_t;
        // SAFETY: buffer and sender storage are writable with the supplied lengths.
        let received = unsafe {
            libc::recvfrom(
                fd.as_raw_fd(),
                buffer.as_mut_ptr().cast(),
                buffer.len(),
                libc::MSG_TRUNC,
                std::ptr::from_mut(&mut sender).cast(),
                &mut sender_size,
            )
        };
        if received < 0 {
            return Err(io::Error::last_os_error());
        }
        if sender.nl_pid != 0 {
            continue;
        }
        let mut messages = buffer
            .get(..received as usize)
            .ok_or_else(|| io::Error::other("Truncated socket diagnostics"))?;
        while messages.len() >= HEADER {
            let length = u32_at(messages, 0).unwrap() as usize;
            if length < HEADER || length > messages.len() {
                return Err(io::Error::other("Invalid socket diagnostic message"));
            }
            let kind = u16_at(messages, 4);
            let flags = u16_at(messages, 6).unwrap();
            let seq = u32_at(messages, 8);
            let payload = &messages[HEADER..length];
            if seq == Some(1) {
                match kind {
                    Some(3) if flags & 16 == 0 && u32_at(payload, 0).unwrap_or(0) == 0 => {
                        return Ok(());
                    }
                    Some(2 | 3) => {
                        return Err(io::Error::other("Socket diagnostic dump interrupted"));
                    }
                    Some(SOCK_DIAG_BY_FAMILY) => {
                        if let Some((key, counters)) = tcp_info(payload, candidates) {
                            values.insert(key, counters);
                        }
                    }
                    _ => {}
                }
            }
            messages = messages.get(aligned(length)..).unwrap_or_default();
        }
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "Socket diagnostic dump timed out",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{TcpListener, TcpStream},
    };

    #[test]
    fn attributes_sockets_only_to_matching_inodes_or_cgroups() {
        let id = 1_u64 << 40;
        let mut message = [0; DIAG_MESSAGE];
        message[68..72].copy_from_slice(&42_u32.to_ne_bytes());
        let mut info = [0; 4 + 136];
        let info_length = info.len() as u16;
        info[..2].copy_from_slice(&info_length.to_ne_bytes());
        info[2..4].copy_from_slice(&INET_DIAG_INFO.to_ne_bytes());
        info[4 + 120..4 + 128].copy_from_slice(&8_u64.to_ne_bytes());
        info[4 + 128..4 + 136].copy_from_slice(&16_u64.to_ne_bytes());
        let mut scope = [0; 12];
        scope[..2].copy_from_slice(&12_u16.to_ne_bytes());
        scope[2..4].copy_from_slice(&INET_DIAG_CGROUP_ID.to_ne_bytes());
        scope[4..].copy_from_slice(&id.to_ne_bytes());
        let mut candidates = Candidates {
            cgroups: HashSet::from([id]),
            ..Candidates::default()
        };

        for attributes in [[info.as_slice(), &scope], [scope.as_slice(), &info]] {
            let record = [&message, attributes[0], attributes[1]].concat();
            let ((inode, _), bytes) = tcp_info(&record, &candidates).unwrap();
            assert_eq!((inode, bytes.acknowledged, bytes.received), (42, 8, 16));
        }
        let unscoped = [message.as_slice(), &info].concat();
        assert!(tcp_info(&unscoped, &candidates).is_none());
        candidates.cgroups = HashSet::from([id + 1]);
        let other_scope = [&message[..], &scope, &info].concat();
        assert!(tcp_info(&other_scope, &candidates).is_none());
        candidates.inodes.insert(42);
        assert!(tcp_info(&other_scope, &candidates).is_some());
        message[1] = TCP_LISTEN;
        assert!(tcp_info(&[message.as_slice(), &info].concat(), &candidates).is_none());
    }

    #[test]
    fn loopback_tcp_counters_track_both_directions_for_the_owned_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        let inode = fs::read_link(format!("/proc/self/fd/{}", client.as_raw_fd()))
            .unwrap()
            .to_string_lossy()
            .trim_start_matches("socket:[")
            .trim_end_matches(']')
            .parse()
            .unwrap();
        let candidates = || Candidates {
            inodes: HashSet::from([inode]),
            inspected: true,
            ..Candidates::default()
        };
        let mut tracker = Tracker::default();
        assert_eq!(
            tracker.sample(candidates(), Duration::from_secs(1)).sockets,
            Some(1)
        );
        client.write_all(&[7; 8192]).unwrap();
        server.read_exact(&mut [0; 8192]).unwrap();
        server.write_all(&[9; 4096]).unwrap();
        client.read_exact(&mut [0; 4096]).unwrap();
        let sample = tracker.sample(candidates(), Duration::from_secs(2));
        assert_eq!(sample.sockets, Some(1));
        assert_eq!(sample.total_received, Some(4096));
        assert_eq!(sample.total_sent, Some(8192));
        assert_eq!(sample.sent, Some(8192.));
    }
}
