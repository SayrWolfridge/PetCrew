use std::{
    io::{self, Read, Write},
    net::{SocketAddr, TcpStream},
    thread,
    time::{Duration, Instant},
};

const HEALTH_REQUEST: &[u8] =
    b"GET /health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n";
const PROBE_TIMEOUT: Duration = Duration::from_millis(750);
const OWNER_POLL_INTERVAL: Duration = Duration::from_millis(125);

#[derive(Debug)]
pub(crate) enum StartupError {
    OwnerBusy,
    OwnerNotReady,
    Io(&'static str, io::Error),
}

impl StartupError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::OwnerBusy => "petcrew_core_already_running",
            Self::OwnerNotReady => "core_owner_not_ready",
            Self::Io(code, _) => code,
        }
    }

    pub(crate) fn raw_os_error(&self) -> Option<i32> {
        match self {
            Self::Io(_, error) => error.raw_os_error(),
            _ => None,
        }
    }
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code())
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(_, error) => Some(error),
            _ => None,
        }
    }
}

pub(crate) enum CoreStart<C, O> {
    External(C),
    Owned(O),
}

pub(crate) fn choose_core<C, O>(
    mut probe: impl FnMut(Instant) -> Result<Option<C>, StartupError>,
    ensure_directory: impl FnOnce() -> Result<(), StartupError>,
    prepare_owner: impl FnOnce() -> Result<O, StartupError>,
) -> Result<CoreStart<C, O>, StartupError> {
    if let Some(connection) = probe(Instant::now() + PROBE_TIMEOUT)? {
        return Ok(CoreStart::External(connection));
    }
    ensure_directory()?;
    if let Some(connection) = probe(Instant::now() + PROBE_TIMEOUT)? {
        return Ok(CoreStart::External(connection));
    }
    prepare_owner().map(CoreStart::Owned)
}

pub(crate) fn wait_for_owner<C>(
    timeout: Duration,
    probe: impl FnMut(Instant) -> Result<Option<C>, StartupError>,
) -> Result<C, StartupError> {
    wait_with_clock(timeout, probe, Instant::now, thread::sleep)
}

fn wait_with_clock<C>(
    timeout: Duration,
    mut probe: impl FnMut(Instant) -> Result<Option<C>, StartupError>,
    now: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
) -> Result<C, StartupError> {
    let deadline = now() + timeout;
    loop {
        let current = now();
        if current >= deadline {
            return Err(StartupError::OwnerNotReady);
        }
        let connection = probe(deadline.min(current + PROBE_TIMEOUT))?;
        if now() >= deadline {
            return Err(StartupError::OwnerNotReady);
        }
        if let Some(connection) = connection {
            return Ok(connection);
        }
        sleep(OWNER_POLL_INTERVAL.min(deadline.saturating_duration_since(now())));
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let time = deadline.saturating_duration_since(Instant::now());
    if time.is_zero() {
        return Err(io::Error::from(io::ErrorKind::TimedOut));
    }
    Ok(time)
}

fn read_status_line(
    deadline: Instant,
    mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
) -> io::Result<bool> {
    let mut buffer = [0; 128];
    let mut filled = 0;
    while filled < buffer.len() {
        let count = match read(&mut buffer[filled..], remaining(deadline)?) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        remaining(deadline)?;
        if count == 0 {
            return Ok(false);
        }
        filled += count;
        if let Some(newline) = buffer[..filled].iter().position(|byte| *byte == b'\n') {
            let line = &buffer[..newline];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            return Ok(line == b"HTTP/1.1 200" || line.starts_with(b"HTTP/1.1 200 "));
        }
    }
    Ok(false)
}

pub(crate) fn probe_http_health(address: &SocketAddr, deadline: Instant) -> io::Result<bool> {
    let mut stream = TcpStream::connect_timeout(address, remaining(deadline)?)?;
    let mut request = HEALTH_REQUEST;
    while !request.is_empty() {
        stream.set_write_timeout(Some(remaining(deadline)?))?;
        request = match stream.write(request) {
            Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
            Ok(count) => &request[count..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
    }
    read_status_line(deadline, |buffer, timeout| {
        stream.set_read_timeout(Some(timeout))?;
        stream.read(buffer)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, collections::VecDeque};

    #[test]
    fn external_core_between_probes_is_used_without_taking_ownership() {
        let mut probes = VecDeque::from([None, Some("external")]);
        let selected = choose_core(
            |_| Ok(probes.pop_front().unwrap()),
            || Ok(()),
            || -> Result<(), StartupError> { panic!("external Core must keep ownership") },
        );
        assert!(matches!(selected, Ok(CoreStart::External("external"))));
        assert!(probes.is_empty());
    }

    #[test]
    fn healthy_first_probe_and_cold_owner_take_distinct_paths() {
        let selected = choose_core(
            |_| Ok(Some("external")),
            || panic!("existing Core needs no directory setup"),
            || -> Result<(), StartupError> { panic!("existing Core needs no acquisition") },
        );
        assert!(matches!(selected, Ok(CoreStart::External("external"))));
        let selected = choose_core(|_| Ok(None::<()>), || Ok(()), || Ok("local"));
        assert!(matches!(selected, Ok(CoreStart::Owned("local"))));
    }

    #[test]
    fn lock_conflict_and_other_io_errors_remain_distinct() {
        let start = || {
            choose_core(
                |_| Ok(None::<()>),
                || Ok(()),
                || Err::<(), _>(StartupError::OwnerBusy),
            )
        };
        assert!(matches!(start(), Err(StartupError::OwnerBusy)));
        let result = choose_core(
            |_| Ok(None::<()>),
            || Ok(()),
            || {
                Err::<(), _>(StartupError::Io(
                    "core_lock",
                    io::Error::from(io::ErrorKind::PermissionDenied),
                ))
            },
        );
        assert!(
            matches!(result, Err(StartupError::Io("core_lock", error)) if error.kind() == io::ErrorKind::PermissionDenied)
        );
    }

    #[test]
    fn retained_owner_can_become_ready_within_budget() {
        let clock = Cell::new(Instant::now());
        let end = clock.get() + Duration::from_millis(300);
        let mut probes = VecDeque::from([None, Some("same owner")]);
        let result = wait_with_clock(
            Duration::from_millis(300),
            |deadline| {
                assert!(deadline <= end);
                Ok(probes.pop_front().unwrap())
            },
            || clock.get(),
            |interval| clock.set(clock.get() + interval),
        );
        assert_eq!(result.unwrap(), "same owner");
        assert!(probes.is_empty());
    }

    #[test]
    fn retained_owner_timeout_bounds_every_probe_and_rejects_late_readiness() {
        let clock = Cell::new(Instant::now());
        let budget = Duration::from_millis(300);
        let end = clock.get() + budget;
        let result = wait_with_clock(
            budget,
            |deadline| {
                assert!(deadline <= end);
                clock.set(end);
                Ok(Some("late"))
            },
            || clock.get(),
            |interval| clock.set(clock.get() + interval),
        );
        assert!(matches!(result, Err(StartupError::OwnerNotReady)));
        assert_eq!(clock.get(), end);
        let calls = Cell::new(0);
        assert!(matches!(
            wait_with_clock(
                budget,
                |_| {
                    calls.set(calls.get() + 1);
                    Ok(None::<()>)
                },
                || clock.get(),
                |interval| clock.set(clock.get() + interval)
            ),
            Err(StartupError::OwnerNotReady)
        ));
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn fragmented_health_status_uses_one_deadline_and_requires_a_complete_line() {
        let mut parts = VecDeque::from([&b"HTTP/1."[..], &b"1 200 O"[..], &b"K\r"[..], &b"\n"[..]]);
        assert!(read_status_line(
            Instant::now() + Duration::from_secs(2),
            |buffer, timeout| {
                assert!(timeout <= Duration::from_secs(2));
                let part = parts.pop_front().unwrap();
                buffer[..part.len()].copy_from_slice(part);
                Ok(part.len())
            }
        )
        .unwrap());
        let result = read_status_line(Instant::now(), |_, _| panic!("expired probe must not read"));
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
        let mut truncated = &b"HTTP/1.1 200 OK"[..];
        assert!(
            !read_status_line(Instant::now() + Duration::from_secs(2), |output, _| {
                truncated.read(output)
            })
            .unwrap()
        );
        let mut wrong_code = &b"HTTP/1.1 2000 Invalid\r\n"[..];
        assert!(
            !read_status_line(Instant::now() + Duration::from_secs(2), |output, _| {
                wrong_code.read(output)
            })
            .unwrap()
        );
    }

    #[cfg(windows)]
    #[test]
    fn real_windows_lock_is_retained_while_monitor_attaches() {
        use crate::core_ownership::acquire_core_ownership;
        use std::{fs, time::SystemTime};

        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "petcrew-startup-owner-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        let owner = acquire_core_ownership(&path).unwrap();
        let chosen = choose_core(
            |_| Ok(None::<()>),
            || Ok(()),
            || {
                acquire_core_ownership(&path).map_err(|error| {
                    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
                    StartupError::OwnerBusy
                })
            },
        );
        assert!(matches!(chosen, Err(StartupError::OwnerBusy)));
        let clock = Cell::new(Instant::now());
        let first = Cell::new(true);
        let attached = wait_with_clock(
            Duration::from_secs(1),
            |_| Ok((!first.replace(false)).then_some("external")),
            || clock.get(),
            |interval| clock.set(clock.get() + interval),
        );
        assert_eq!(attached.unwrap(), "external");
        assert!(
            matches!(acquire_core_ownership(&path), Err(error) if error.kind() == io::ErrorKind::AlreadyExists)
        );
        drop(owner);
        drop(acquire_core_ownership(&path).unwrap());
        fs::remove_dir(&path).unwrap();
    }
}
