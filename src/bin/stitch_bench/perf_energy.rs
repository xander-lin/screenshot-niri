use std::fs::File;
use std::io::{self, BufRead, BufReader, ErrorKind, Read, Seek, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const PERF: &str = "/usr/bin/perf";
const EVENT: &str = "power/energy-pkg/";
const IO_TIMEOUT: Duration = Duration::from_secs(2);

pub(super) struct PerfEnergy {
    child: Option<Child>,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    stderr: File,
    sudo: bool,
}

impl PerfEnergy {
    pub(super) fn start(sudo: bool) -> io::Result<Self> {
        // A separate file avoids filling a pipe before the result is read.
        let stderr = tempfile::tempfile_in("/tmp")?;
        let mut command = if sudo {
            let mut command = Command::new("/usr/bin/sudo");
            command.args(["-n", PERF]);
            command
        } else {
            Command::new(PERF)
        };
        let mut child = command
            .args([
                "stat",
                "-a",
                "-e",
                EVENT,
                "--control",
                "fd:0,1",
                "-D",
                "-1",
                "-j",
                "--timeout",
                "300000",
            ])
            .current_dir("/")
            .env_clear()
            .env("LC_ALL", "C")
            // Keep the collector out of the benchmark's foreground group.
            .process_group(0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::from(stderr.try_clone()?))
            .spawn()?;
        let mut sampling = Self {
            stdin: child.stdin.take().expect("piped perf stdin"),
            stdout: BufReader::new(child.stdout.take().expect("piped perf stdout")),
            stderr,
            child: Some(child),
            sudo,
        };
        if let Err(error) = sampling.control(b"enable\n") {
            let _ = sampling.shutdown();
            let mut detail = String::new();
            sampling.stderr.rewind()?;
            (&sampling.stderr).take(1024).read_to_string(&mut detail)?;
            let collector = if sudo {
                "sudo -n perf stat"
            } else {
                "perf stat"
            };
            return Err(io::Error::new(
                error.kind(),
                format!(
                    "{collector} could not enable {EVENT}: {error}. {}",
                    detail.trim()
                ),
            ));
        }
        Ok(sampling)
    }

    pub(super) fn finish(mut self) -> io::Result<f64> {
        self.control(b"disable\n")?;
        let (status, interrupted) = self.shutdown()?;
        let sigint_exit =
            status.signal() == Some(libc::SIGINT) || status.code() == Some(128 + libc::SIGINT);
        if !(status.success() || interrupted && sigint_exit) {
            return Err(io::Error::other(format!("perf stat exited with {status}")));
        }
        self.stderr.rewind()?;
        package_joules(BufReader::new(&self.stderr))
    }

    fn control(&mut self, command: &[u8]) -> io::Result<()> {
        // The fixed messages together are much smaller than the pipe capacity.
        self.stdin.write_all(command)?;
        read_ack(&mut self.stdout, Instant::now() + IO_TIMEOUT)
    }

    fn shutdown(&mut self) -> io::Result<(ExitStatus, bool)> {
        let mut child = self.child.take().expect("perf child is still owned");
        let stop = self.stdin.write_all(b"stop\n");
        match stop_and_wait(&mut child) {
            Ok(result) => stop.map(|()| result),
            Err(error) => {
                if child.try_wait().is_ok_and(|status| status.is_none()) {
                    if self.sudo {
                        // Let sudo forward the signal rather than orphaning perf.
                        let _ = signal(&child, libc::SIGTERM);
                    } else {
                        let _ = child.kill();
                    }
                    // The fixed perf timeout is the last resort for sudo. Do
                    // not block the caller while waiting to reap the child.
                    let _ = thread::Builder::new().spawn(move || child.wait());
                }
                Err(error)
            }
        }
    }
}

impl Drop for PerfEnergy {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.stdin.write_all(b"disable\n");
            let _ = self.shutdown();
        }
    }
}

fn read_ack(output: &mut BufReader<impl AsFd + Read>, deadline: Instant) -> io::Result<()> {
    // perf may write the terminating NUL of its C string after the newline.
    let mut line = [0; 5];
    for index in 0..line.len() {
        if output.buffer().is_empty() {
            let mut fd = libc::pollfd {
                fd: output.get_ref().as_fd().as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(ErrorKind::TimedOut, "perf control ACK"));
                }
                // SAFETY: fd points to one initialized entry; output owns the fd.
                let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis() as i32 + 1) };
                if ready > 0 {
                    break;
                }
                if ready < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() != ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
        output.read_exact(&mut line[index..=index])?;
        if line[index] == b'\n' {
            let ack = &line[..=index];
            if ack.strip_prefix(b"\0").unwrap_or(ack) == b"ack\n" {
                return Ok(());
            }
            break;
        }
    }
    Err(io::Error::new(
        ErrorKind::InvalidData,
        "invalid perf control ACK",
    ))
}

fn stop_and_wait(child: &mut Child) -> io::Result<(ExitStatus, bool)> {
    if let Some(status) = wait_for_exit(child, Duration::from_millis(50))? {
        return Ok((status, false));
    }
    // Some perf stat versions ACK stop without exiting. SIGINT makes perf
    // print its final readings, and sudo can forward it to perf.
    let interrupt = signal(child, libc::SIGINT);
    if let Some(status) = wait_for_exit(child, IO_TIMEOUT)? {
        return Ok((status, interrupt.is_ok()));
    }
    interrupt?;
    Err(io::Error::new(
        ErrorKind::TimedOut,
        "perf stat did not exit",
    ))
}

fn wait_for_exit(child: &mut Child, timeout: Duration) -> io::Result<Option<ExitStatus>> {
    let deadline = Instant::now() + timeout;
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        thread::sleep(remaining.min(Duration::from_millis(5)));
    }
    child.try_wait()
}

fn signal(child: &Child, number: libc::c_int) -> io::Result<()> {
    // SAFETY: The caller owns this child and has not reaped it.
    if unsafe { libc::kill(child.id() as libc::pid_t, number) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn package_joules(stderr: impl BufRead) -> io::Result<f64> {
    let invalid = || {
        io::Error::new(
            ErrorKind::InvalidData,
            "expected one positive package reading in Joules",
        )
    };
    let mut joules = None;
    for line in stderr.split(b'\n') {
        let Ok(record) = serde_json::from_slice::<serde_json::Value>(&line?) else {
            continue;
        };
        if record["event"].as_str() != Some(EVENT) {
            continue;
        }
        let value = record["counter-value"]
            .as_str()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|value| value.is_finite() && *value > 0.0)
            .ok_or_else(invalid)?;
        if record["unit"].as_str() != Some("Joules")
            || record["pcnt-running"]
                .as_f64()
                .is_some_and(|percent| percent < 100.)
            || joules.replace(value).is_some()
        {
            return Err(invalid());
        }
    }
    joules.ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;

    #[test]
    fn ack_protocol_handles_perf_nul_and_missing_ack() {
        let (reader, mut writer) = UnixStream::pair().unwrap();
        let mut reader = BufReader::new(reader);
        writer.write_all(b"ack\n\0ack\nno\n").unwrap();
        let deadline = Instant::now() + IO_TIMEOUT;
        read_ack(&mut reader, deadline).unwrap();
        read_ack(&mut reader, deadline).unwrap();
        assert_eq!(
            read_ack(&mut reader, deadline).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            read_ack(&mut reader, Instant::now()).unwrap_err().kind(),
            ErrorKind::TimedOut
        );
    }

    #[test]
    fn reads_only_one_positive_package_counter() {
        let output = br#"Events enabled
Events disabled
{"counter-value":"1.549072","unit":"Joules","event":"power/energy-pkg/","event-runtime":96819354,"pcnt-running":100.00}"#;
        assert_eq!(package_joules(&output[..]).unwrap(), 1.549072);
        let partial = br#"{"counter-value":"1.5","unit":"Joules","event":"power/energy-pkg/","pcnt-running":89.10}"#;
        assert!(package_joules(&partial[..]).is_err());
        for invalid in ["0", "-1", "inf", "<not counted>"] {
            let stderr =
                format!(r#"{{"counter-value":"{invalid}","unit":"Joules","event":"{EVENT}"}}"#);
            assert_eq!(
                package_joules(stderr.as_bytes()).unwrap_err().kind(),
                ErrorKind::InvalidData
            );
        }
    }
}
