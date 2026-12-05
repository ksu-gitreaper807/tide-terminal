use std::{
    path::Path,
    thread,
    time::{Duration, Instant},
};
use tide_terminal::{
    monitor::{Monitor, Sampling, Snapshot, Status},
    session::{Launch, Options, Session},
};

const INTERVAL: Duration = Duration::from_millis(300);

fn sample(monitor: &mut Monitor, session: &Session, generation: u64) -> Snapshot {
    assert!(
        monitor
            .request(
                session.monitor_target(),
                Sampling {
                    interval: INTERVAL,
                    discovery: INTERVAL,
                    pss: Some(Duration::from_secs(1))
                },
                generation,
                || {},
            )
            .unwrap()
    );
    let end = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some((token, snapshot)) = monitor.poll() {
            assert_eq!(token, generation);
            return snapshot;
        }
        assert!(Instant::now() < end, "sampler did not publish");
        thread::sleep(Duration::from_millis(5));
    }
}

fn shell(dir: &Path) -> Session {
    let mut options = Options::shell("/bin/bash", dir.into());
    options.launch = Launch::Shell {
        path: "/bin/bash".into(),
        clean: true,
    };
    options.private = true;
    let session = Session::spawn(options).unwrap();
    let end = Instant::now() + Duration::from_secs(5);
    while !session.state.lock().unwrap().at_prompt {
        assert!(Instant::now() < end, "shell did not reach prompt");
        thread::sleep(Duration::from_millis(15));
    }
    session
}

fn until(
    monitor: &mut Monitor,
    session: &Session,
    generation: u64,
    predicate: impl Fn(&Snapshot) -> bool,
) -> Snapshot {
    let end = Instant::now() + Duration::from_secs(8);
    loop {
        let snapshot = sample(monitor, session, generation);
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < end, "unexpected snapshot: {snapshot:?}");
        thread::sleep(INTERVAL);
    }
}

#[test]
fn real_pipeline_reports_cpu_memory_cached_reads_and_isolates_terminal_sessions() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("sample.py"),
        r#"
import os, threading, time
memory = bytearray(32 * 1024 * 1024)
for i in range(0, len(memory), 4096):
    memory[i] = 1
with open('cached', 'wb') as stream:
    stream.write(memory[:1024 * 1024])
    stream.flush()
    os.fsync(stream.fileno())
threading.Thread(target=time.sleep, args=(12,), daemon=True).start()
end = time.monotonic() + 12
while time.monotonic() < end:
    with open('cached', 'rb') as stream:
        stream.read()
    time.sleep(0.005)
"#,
    )
    .unwrap();
    let first = shell(dir.path());
    let second = shell(dir.path());
    let mut monitor = Monitor::default();
    assert_eq!(sample(&mut monitor, &first, 1).status, Status::Idle);
    first
        .write(b"sleep 20 & python3 sample.py | cat\n".to_vec())
        .unwrap();
    let group = until(&mut monitor, &first, 1, |snapshot| {
        snapshot.processes.len() >= 2
            && snapshot.cpu.is_some_and(|cpu| cpu > 0.)
            && snapshot.io.logical_read.is_some_and(|read| read > 0.)
    });
    assert_eq!(group.status, Status::Active);
    let python = group
        .processes
        .iter()
        .find(|p| p.name == "python3")
        .unwrap();
    assert!(group.processes.iter().any(|p| p.name == "cat"));
    assert!(!group.processes.iter().any(|p| p.name == "sleep"));
    assert_eq!(python.group, group.group.unwrap());
    assert!(python.threads.unwrap() >= 2);
    assert!(python.resident.unwrap() > 32 * 1024 * 1024);
    assert!(group.peak_resident >= group.resident);
    assert!(python.user.is_some() && python.kernel.is_some());
    assert!(
        python
            .command_line
            .as_deref()
            .unwrap()
            .contains("sample.py")
    );
    assert!(python.io.logical_read.unwrap() > python.io.storage_read.unwrap());
    assert_eq!(sample(&mut monitor, &second, 2).status, Status::Idle);

    // Ctrl+Z returns foreground control to Bash. The stopped pipeline and
    // unrelated background sleep must not show up as the active workload.
    first.write(vec![0x1a]).unwrap();
    until(&mut monitor, &first, 3, |snapshot| {
        snapshot.status == Status::Idle
    });
    first.write(b"fg\n".to_vec()).unwrap();
    until(&mut monitor, &first, 3, |snapshot| {
        snapshot.status == Status::Active && snapshot.group == group.group
    });
    first.write(vec![0x03]).unwrap();
    until(&mut monitor, &first, 3, |snapshot| {
        snapshot.status == Status::Idle
    });

    second.write(b"exec sleep 10\n".to_vec()).unwrap();
    let replacement = until(&mut monitor, &second, 4, |snapshot| {
        snapshot.status == Status::Active && snapshot.processes.iter().any(|p| p.name == "sleep")
    });
    assert_eq!(replacement.processes.len(), 1);
    assert_eq!(replacement.group, Some(replacement.processes[0].id.pid));
}

#[test]
fn nested_pty_includes_restricted_workload_cpu_and_memory() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("restricted.py"),
        r#"
import ctypes, time
assert ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) == 0  # PR_SET_DUMPABLE
data = bytearray(b'x') * (24 * 1024 * 1024)
end = time.monotonic() + 9
while time.monotonic() < end:
    sum(data[:65536])
"#,
    )
    .unwrap();
    let session = shell(dir.path());
    session
        .write(b"script -q -c 'python3 restricted.py' /dev/null\n".to_vec())
        .unwrap();
    let mut monitor = Monitor::default();
    let reading = until(&mut monitor, &session, 1, |snapshot| {
        snapshot.nested_terminal
            && snapshot.processes.iter().any(|process| {
                process.name == "python3"
                    && process.resident.is_some_and(|rss| rss >= 24 * 1024 * 1024)
                    && process.cpu.is_some_and(|cpu| cpu > 0.)
            })
    });
    // SAFETY: geteuid reads the current process identity and has no arguments.
    if unsafe { libc::geteuid() } != 0 {
        assert!(reading.restricted_io);
    }
    assert!(reading.network.partial || !reading.restricted_io);
}

#[test]
fn restricted_sudo_workload_uses_user_scope_metrics() {
    use std::{
        io::{Read, Write},
        net::TcpListener,
        os::unix::fs::PermissionsExt,
    };
    // Optional integration check needs a real user manager and a block-backed test directory.
    let Some(location) = std::env::var_os("TIDE_TEST_SCOPE_DIRECTORY") else {
        return;
    };
    let dir = tempfile::tempdir_in(location).unwrap();
    let sudo = dir.path().join("sudo");
    std::fs::write(&sudo, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::fs::write(
        dir.path().join("disk.py"),
        r#"
import ctypes, os, pathlib, socket, time
assert ctypes.CDLL(None).prctl(4, 0, 0, 0, 0) == 0  # PR_SET_DUMPABLE
port = int(pathlib.Path("port").read_text())
with open("current", "wb") as f, socket.create_connection(("127.0.0.1", port)) as conn:
    for _ in range(35):
        f.write(os.urandom(512 * 1024))
        f.flush()
        os.fsync(f.fileno())
        conn.sendall(b'a' * 8192)
        assert len(conn.recv(4096, socket.MSG_WAITALL)) == 4096
        time.sleep(.12)
"#,
    )
    .unwrap();

    for direct in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        std::fs::write(
            dir.path().join("port"),
            listener.local_addr().unwrap().port().to_string(),
        )
        .unwrap();
        let peer = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            while stream.read_exact(&mut [0; 8192]).is_ok() {
                if stream.write_all(&[0; 4096]).is_err() {
                    break;
                }
            }
        });
        let mut options = Options::shell("/bin/bash", dir.path().into());
        options.private = true;
        options.env.push((
            "PATH".into(),
            format!(
                "{}:{}",
                dir.path().display(),
                std::env::var("PATH").unwrap()
            ),
        ));
        options.launch = if direct {
            Launch::Command(vec![
                sudo.to_str().unwrap().into(),
                "python3".into(),
                "disk.py".into(),
            ])
        } else {
            Launch::Shell {
                path: "/bin/bash".into(),
                clean: true,
            }
        };
        let session = Session::spawn(options).unwrap();
        if !direct {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !session.state.lock().unwrap().at_prompt {
                assert!(Instant::now() < deadline, "shell did not reach prompt");
                thread::sleep(Duration::from_millis(15));
            }
            session.write(b"sudo python3 disk.py\n".to_vec()).unwrap();
        }
        let mut monitor = Monitor::default();
        let disk_ready = |reading: &Snapshot| {
            reading.scoped_storage.is_some_and(|disk| {
                disk.total_write >= 512 * 1024 && disk.write.is_some_and(|rate| rate > 0.)
            })
        };
        let reading = until(&mut monitor, &session, 1, |reading| {
            disk_ready(reading)
                && reading.network.received.is_some_and(|rate| rate > 0.)
                && reading.network.sent.is_some_and(|rate| rate > 0.)
        });
        assert!(reading.restricted_io);
        assert!(!reading.scoped_storage.unwrap().partial);
        assert!(
            reading
                .processes
                .iter()
                .any(|p| p.name == "python3" && p.io.storage_write.is_none())
        );
        // The listening socket and the other end of the connection belong to
        // the test process outside the sudo scope.
        assert_eq!(reading.network.sockets, Some(1));
        assert!(reading.network.total_received.unwrap() >= 4096);
        assert!(reading.network.total_sent.unwrap() >= 8192);
        drop(session);
        peer.join().unwrap();
    }
}
