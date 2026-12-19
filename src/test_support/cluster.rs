//! Starting and stopping the cluster of one pool slot, natively or in a
//! container.

use core::time::Duration;
use std::io::{BufRead, BufReader};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc;

use super::{ClusterSource, TestDbError, fnv1a};

/// The server settings of every pooled cluster.
const SETTINGS: [&str; 2] = ["wal_level=logical", "fsync=off"];

/// The `initdb` options both sources share, so collation does not depend on
/// the host's locales.
const INITDB_OPTIONS: [&str; 3] = [
    "--encoding=UTF8",
    "--locale-provider=builtin",
    "--locale=C.UTF-8",
];

/// How long a starting cluster may take to accept connections.
const READY_TIMEOUT: Duration = Duration::from_secs(120);

/// How many free ports a native start tries, since another process may bind
/// a port between its probe and the server's bind.
const PORT_ATTEMPTS: usize = 3;

/// The port `PostgreSQL` listens on inside a container.
const CONTAINER_PORT: &str = "5432/tcp";

/// Starts the cluster of slot `index` unless it runs, returning its port.
pub(super) fn start(source: &ClusterSource, root: &Path, index: usize) -> Result<u16, TestDbError> {
    match source {
        ClusterSource::Native { bin } => start_native(bin, &root.join(format!("slot-{index}"))),
        ClusterSource::Image { reference } => {
            start_container(reference, root, &container_name(root, index))
        }
    }
}

/// Stops the cluster of slot `index` when it runs.
pub(super) fn stop(source: &ClusterSource, root: &Path, index: usize) -> Result<(), TestDbError> {
    match source {
        ClusterSource::Native { bin } => {
            let data = root.join(format!("slot-{index}")).join("data");
            if running_port(bin, &data)?.is_some() {
                run(Command::new(bin.join("pg_ctl"))
                    .arg("stop")
                    .arg("-D")
                    .arg(&data)
                    .args(["-m", "fast", "-w"]))?;
            }
            Ok(())
        }
        ClusterSource::Image { .. } => {
            let name = container_name(root, index);
            if inspect(&name, "{{.State.Running}}").is_ok() {
                run(Command::new("docker").args(["rm", "--force", &name]))?;
            }
            Ok(())
        }
    }
}

/// Starts the native cluster in `slot`, made by `initdb` on first use.
fn start_native(bin: &Path, slot: &Path) -> Result<u16, TestDbError> {
    let data = slot.join("data");
    if let Some(port) = running_port(bin, &data)? {
        return Ok(port);
    }
    if !data.join("PG_VERSION").exists() {
        if data.exists()
            && let Err(source) = std::fs::remove_dir_all(&data)
        {
            return Err(TestDbError::Io {
                action: "removing the unfinished cluster",
                path: data,
                source,
            });
        }
        run(Command::new(bin.join("initdb"))
            .arg("-D")
            .arg(&data)
            .args(["-U", "postgres", "--auth=trust", "--no-sync"])
            .args(INITDB_OPTIONS))?;
    }
    let mut settings = String::new();
    for setting in SETTINGS {
        settings.push_str(" -c ");
        settings.push_str(setting);
    }
    let timeout = READY_TIMEOUT.as_secs().to_string();
    let mut attempt = 1;
    loop {
        let port = free_port()?;
        let started = run(detached(&mut Command::new(bin.join("pg_ctl")))
            .arg("start")
            .arg("-D")
            .arg(&data)
            .arg("-l")
            .arg(slot.join("postgres.log"))
            .args(["-w", "-t", &timeout, "-o"])
            .arg(format!(
                "-p {port} -c listen_addresses=127.0.0.1 -c unix_socket_directories=''{settings}"
            )));
        match started {
            Ok(_) => return Ok(port),
            Err(error) if attempt == PORT_ATTEMPTS => return Err(error),
            Err(_) => attempt += 1,
        }
    }
}

/// Makes `command` pass on no descriptor but the standard three, since the
/// postmaster it starts outlives this process and would hold its pipes open.
fn detached(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: the hook only marks descriptors close-on-exec, which is
        // async-signal-safe and touches no state the parent shares.
        unsafe { command.pre_exec(close_on_exec_beyond_standard) };
    }
    command
}

/// Marks every descriptor above standard error close-on-exec.
#[cfg(target_os = "linux")]
fn close_on_exec_beyond_standard() -> std::io::Result<()> {
    // SAFETY: `close_range` with `CLOSE_RANGE_CLOEXEC` only sets descriptor flags.
    let marked = unsafe {
        libc::close_range(
            3,
            libc::c_uint::MAX,
            libc::CLOSE_RANGE_CLOEXEC.cast_signed(),
        )
    };
    if marked == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Marks every descriptor above standard error close-on-exec.
#[cfg(all(unix, not(target_os = "linux")))]
fn close_on_exec_beyond_standard() -> std::io::Result<()> {
    // SAFETY: `sysconf` reads a limit and `fcntl` only sets descriptor flags.
    let limit = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) };
    let limit = libc::c_int::try_from(limit).unwrap_or(libc::c_int::MAX);
    for descriptor in 3..limit {
        // SAFETY: as above, a descriptor that is not open only fails the call.
        unsafe { libc::fcntl(descriptor, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(())
}

/// The port of the native cluster in `data` when it runs.
fn running_port(bin: &Path, data: &Path) -> Result<Option<u16>, TestDbError> {
    if !data.join("postmaster.pid").exists() {
        return Ok(None);
    }
    let status = Command::new(bin.join("pg_ctl"))
        .arg("status")
        .arg("-D")
        .arg(data)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|source| TestDbError::Spawn {
            command: format!("{} status", bin.join("pg_ctl").display()),
            source,
        })?;
    if !status.success() {
        return Ok(None);
    }
    let pid_file = data.join("postmaster.pid");
    let contents = match std::fs::read_to_string(&pid_file) {
        Ok(contents) => contents,
        Err(source) => {
            return Err(TestDbError::Io {
                action: "reading",
                path: pid_file,
                source,
            });
        }
    };
    // The fourth line of `postmaster.pid` holds the port.
    let port = contents
        .lines()
        .nth(3)
        .and_then(|line| line.trim().parse().ok());
    match port {
        Some(port) => Ok(Some(port)),
        None => Err(TestDbError::Output {
            command: format!("reading {}", pid_file.display()),
            output: contents,
        }),
    }
}

/// A port on `127.0.0.1` nothing listens on.
fn free_port() -> Result<u16, TestDbError> {
    TcpListener::bind(("127.0.0.1", 0))
        .and_then(|listener| listener.local_addr())
        .map(|address| address.port())
        .map_err(|source| TestDbError::FreePort { source })
}

/// The container of slot `index`, named after the pool directory so pools in
/// different directories never share one.
fn container_name(root: &Path, index: usize) -> String {
    format!(
        "pg_diesel_testdb_{:016x}_{index}",
        fnv1a(root.as_os_str().as_encoded_bytes())
    )
}

/// Starts the container `name` of `image` unless it runs, returning its port.
fn start_container(image: &str, root: &Path, name: &str) -> Result<u16, TestDbError> {
    match inspect(name, "{{.State.Running}}") {
        Ok(running) if running == "true" => {}
        Ok(_) => {
            run(Command::new("docker").args(["start", name]))?;
            wait_ready(name)?;
        }
        Err(_) => {
            let mut command = Command::new("docker");
            command
                .args(["run", "--detach", "--name", name, "--label"])
                .arg(format!("pg_diesel.testdb={}", root.display()))
                .args(["--env", "POSTGRES_HOST_AUTH_METHOD=trust", "--env"])
                .arg(format!("POSTGRES_INITDB_ARGS={}", INITDB_OPTIONS.join(" ")))
                .args(["--publish", "127.0.0.1::5432", image]);
            for setting in SETTINGS {
                command.args(["-c", setting]);
            }
            run(&mut command)?;
            wait_ready(name)?;
        }
    }
    let command = format!("docker port {name} {CONTAINER_PORT}");
    let published = run(Command::new("docker").args(["port", name, CONTAINER_PORT]))?;
    published
        .lines()
        .find_map(|line| line.rsplit_once(':')?.1.parse().ok())
        .ok_or(TestDbError::Output {
            command,
            output: published,
        })
}

/// Waits for the server the container `name` started last to listen on TCP
/// and accept connections, which the entrypoint's temporary server never does.
fn wait_ready(name: &str) -> Result<(), TestDbError> {
    let started_at = inspect(name, "{{.State.StartedAt}}")?;
    let mut logs = Command::new("docker")
        .args(["logs", "--follow", "--since", &started_at, name])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|source| TestDbError::Spawn {
            command: format!("docker logs --follow {name}"),
            source,
        })?;
    let stderr = logs.stderr.take();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let Some(stderr) = stderr else {
            return;
        };
        let mut listening = false;
        for line in BufReader::new(stderr).lines() {
            let Ok(line) = line else {
                return;
            };
            if line.contains("listening on IPv4 address") {
                listening = true;
            } else if listening && line.contains("database system is ready to accept connections") {
                let _ = sender.send(());
                return;
            }
        }
    });
    let ready = receiver.recv_timeout(READY_TIMEOUT);
    let _ = logs.kill();
    let _ = logs.wait();
    ready.map_err(|_| TestDbError::NotReady {
        name: name.to_owned(),
        waited: READY_TIMEOUT,
    })
}

/// The `docker inspect` field `format` of the container `name`.
fn inspect(name: &str, format: &str) -> Result<String, TestDbError> {
    run(Command::new("docker").args(["inspect", "--format", format, name]))
        .map(|output| output.trim().to_owned())
}

/// Runs `command`, returning its standard output when it succeeds.
fn run(command: &mut Command) -> Result<String, TestDbError> {
    let line = format!("{command:?}");
    let output = match command.stdin(Stdio::null()).output() {
        Ok(output) => output,
        Err(source) => {
            return Err(TestDbError::Spawn {
                command: line,
                source,
            });
        }
    };
    if !output.status.success() {
        return Err(TestDbError::Command {
            command: line,
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
