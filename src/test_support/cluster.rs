//! Starting and stopping the cluster of one pool slot, natively or in a
//! container.

use core::time::Duration;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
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

/// Stops a server no client connected to for a whole period, run by `sh`.
const STOP_WHEN_IDLE: &str = include_str!("stop_when_idle.sh");

/// Runs the start command after the first six arguments, then leaves
/// [`STOP_WHEN_IDLE`] in the background watching the server it started.
const START_WATCHED: &str = r#"
script=$1 period=$2 lock=$3 psql=$4 port=$5 pid_file=$6
shift 6
"$@" || exit
sh -c "$script" sh "$period" "$(head -n 1 "$pid_file")" "$psql" "$port" "$lock" &
"#;

/// As [`START_WATCHED`] inside a container, whose server is process 1 once
/// the image's entrypoint has started it.
const CONTAINER_START_WATCHED: &str = r#"
sh -c "$1" sh "$2" 1 psql 5432 "$3" &
shift 3
exec docker-entrypoint.sh "$@"
"#;

/// The advisory lock in `postgres` that [`STOP_WHEN_IDLE`] holds exclusively
/// while it stops a server and a connecting lease holds shared.
pub(super) const RUNNING_LOCK: i64 = 0x7067_6469_6573_656c;

/// How long a starting cluster may take to accept connections.
const READY_TIMEOUT: Duration = Duration::from_mins(2);

/// How many free ports a native start tries, since another process may bind
/// a port between its probe and the server's bind.
const PORT_ATTEMPTS: usize = 3;

/// The port `PostgreSQL` listens on inside a container.
const CONTAINER_PORT: &str = "5432/tcp";

/// Where a container keeps its cluster, the volume the image declares.
const CONTAINER_VOLUME: &str = "/var/lib/postgresql";

/// Renaming it hides every container and volume made before from
/// [`remove_orphans`].
const POOL_LABEL: &str = "pg_diesel.testdb";

/// The settings that stop a base backup's recovery at its consistency point,
/// paused for [`super::Endpoint::promote`]. `PostgreSQL` refuses a recovery
/// target without a `restore_command`, which consistency never runs.
const RECOVERY_SETTINGS: &str = "
recovery_target = 'immediate'
recovery_target_action = 'pause'
restore_command = 'false'
";

/// Starts the cluster of slot `index` unless it runs, returning its port. A
/// started cluster stops itself once idle for `idle_timeout`.
pub(super) fn start(
    source: &ClusterSource,
    root: &Path,
    index: usize,
    idle_timeout: Duration,
) -> Result<u16, TestDbError> {
    match source {
        ClusterSource::Native { bin } => {
            start_native(bin, &root.join(format!("slot-{index}")), idle_timeout)
        }
        ClusterSource::Image { reference } => {
            start_container(reference, root, &container_name(root, index), idle_timeout)
        }
    }
}

/// The period [`STOP_WHEN_IDLE`] sleeps, in whole seconds and never zero.
fn idle_seconds(idle_timeout: Duration) -> String {
    let rounded_up = u64::from(idle_timeout.subsec_nanos() > 0);
    idle_timeout
        .as_secs()
        .saturating_add(rounded_up)
        .max(1)
        .to_string()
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

/// Stops the cluster of slot `index` and deletes its data, so its next start
/// makes a new cluster.
pub(super) fn discard(
    source: &ClusterSource,
    root: &Path,
    index: usize,
) -> Result<(), TestDbError> {
    stop(source, root, index)?;
    match source {
        ClusterSource::Native { .. } => {
            let data = root.join(format!("slot-{index}")).join("data");
            match std::fs::remove_dir_all(&data) {
                Err(source) if source.kind() != std::io::ErrorKind::NotFound => {
                    Err(TestDbError::Io {
                        action: "removing",
                        path: data,
                        source,
                    })
                }
                _ => Ok(()),
            }
        }
        ClusterSource::Image { .. } => {
            run(Command::new("docker")
                .args(["volume", "rm", "--force"])
                .arg(container_name(root, index)))?;
            Ok(())
        }
    }
}

/// Starts the empty slot `index` on a base backup of the cluster of slot
/// `primary_index`, which listens on `primary_port`, recovering to the
/// backup's consistency point and pausing there. Returns the port.
pub(super) fn start_clone(
    source: &ClusterSource,
    root: &Path,
    index: usize,
    primary_index: usize,
    primary_port: u16,
    idle_timeout: Duration,
) -> Result<u16, TestDbError> {
    match source {
        ClusterSource::Native { bin } => {
            let slot = root.join(format!("slot-{index}"));
            let data = slot.join("data");
            run(Command::new(bin.join("pg_basebackup"))
                .args([
                    "--host=127.0.0.1",
                    "--username=postgres",
                    "--no-sync",
                    "--checkpoint=fast",
                ])
                .arg(format!("--port={primary_port}"))
                .args(["--wal-method=stream", "--pgdata"])
                .arg(&data))?;
            let settings = data.join("postgresql.auto.conf");
            OpenOptions::new()
                .append(true)
                .open(&settings)
                .and_then(|mut file| file.write_all(RECOVERY_SETTINGS.as_bytes()))
                .map_err(|source| TestDbError::Io {
                    action: "appending to",
                    path: settings,
                    source,
                })?;
            let signal = data.join("recovery.signal");
            File::create(&signal).map_err(|source| TestDbError::Io {
                action: "creating",
                path: signal,
                source,
            })?;
            start_native(bin, &slot, idle_timeout)
        }
        ClusterSource::Image { reference } => {
            let name = container_name(root, index);
            create_volume(root, &name)?;
            run(Command::new("docker")
                .args(["run", "--rm", "--user", "postgres", "--network"])
                .arg(format!("container:{}", container_name(root, primary_index)))
                .arg("--volume")
                .arg(format!("{name}:{CONTAINER_VOLUME}"))
                .args([
                    reference,
                    "sh",
                    "-c",
                    "pg_basebackup --host=127.0.0.1 --username=postgres --no-sync --checkpoint=fast \
                     --wal-method=stream --pgdata=\"$PGDATA\" \
                     && printf %s \"$1\" >> \"$PGDATA/postgresql.auto.conf\" \
                     && touch \"$PGDATA/recovery.signal\"",
                    "sh",
                    RECOVERY_SETTINGS,
                ]))?;
            start_container(reference, root, &name, idle_timeout)
        }
    }
}

/// Starts the native cluster in `slot`, made by `initdb` on first use.
fn start_native(bin: &Path, slot: &Path, idle_timeout: Duration) -> Result<u16, TestDbError> {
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
        let started = run(detached(&mut Command::new("sh"))
            .args(["-c", START_WATCHED, "sh", STOP_WHEN_IDLE])
            .args([idle_seconds(idle_timeout), RUNNING_LOCK.to_string()])
            .arg(bin.join("psql"))
            .arg(port.to_string())
            .arg(data.join("postmaster.pid"))
            .arg(bin.join("pg_ctl"))
            .args(["start", "-s", "-D"])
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

/// Makes `command` pass on no descriptor but the standard three and lead a
/// process group of its own, since the postmaster and watcher it starts
/// outlive this process, would hold its pipes open and must survive a signal
/// to its group.
fn detached(command: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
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

/// The label naming the pool directory `root`, absolute so that a process in
/// another working directory finds it too.
fn pool_label(root: &Path) -> String {
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    format!("{POOL_LABEL}={}", root.display())
}

/// Creates the volume `name` of the pool in `root` unless it exists.
fn create_volume(root: &Path, name: &str) -> Result<(), TestDbError> {
    run(Command::new("docker")
        .args(["volume", "create", "--label", &pool_label(root)])
        .arg(name))?;
    Ok(())
}

/// Removes the stopped containers and the volumes of pools whose directory
/// is gone. Docker refuses to remove what a running container uses, and
/// another process may be removing the same ones, so failures are ignored.
fn remove_orphans() {
    let format = format!("{{{{.Label \"{POOL_LABEL}\"}}}}");
    let filter = format!("label={POOL_LABEL}");
    let orphans = |listing: &[&str], name: &str| -> Vec<String> {
        run(Command::new("docker")
            .args(listing)
            .args(["--filter", &filter, "--format"])
            .arg(format!("{name} {format}")))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(_, root)| is_deleted(Path::new(root)))
        .map(|(name, _)| name.to_owned())
        .collect()
    };
    let containers = orphans(&["ps", "--all"], "{{.Names}}");
    if !containers.is_empty() {
        let _ = run(Command::new("docker").arg("rm").args(&containers));
    }
    // A container's volume has its name, and no label when it is older than the volume labels.
    let mut volumes = orphans(&["volume", "ls"], "{{.Name}}");
    volumes.extend(containers);
    if !volumes.is_empty() {
        let _ = run(Command::new("docker").args(["volume", "rm"]).args(&volumes));
    }
}

/// Whether nothing exists at the pool directory `root`, which a relative path
/// or a failed lookup leaves open.
fn is_deleted(root: &Path) -> bool {
    root.is_absolute() && matches!(root.try_exists(), Ok(false))
}

/// Starts the container `name` of `image` unless it runs, returning its port.
fn start_container(
    image: &str,
    root: &Path,
    name: &str,
    idle_timeout: Duration,
) -> Result<u16, TestDbError> {
    match inspect(name, "{{.State.Running}}") {
        Ok(running) if running == "true" => {}
        Ok(_) => {
            run(Command::new("docker").args(["start", name]))?;
            wait_ready(name)?;
        }
        Err(_) => {
            remove_orphans();
            create_volume(root, name)?;
            let mut command = Command::new("docker");
            command
                .args(["run", "--detach", "--name", name, "--label"])
                .arg(pool_label(root))
                .arg("--volume")
                .arg(format!("{name}:{CONTAINER_VOLUME}"))
                .args(["--env", "POSTGRES_HOST_AUTH_METHOD=trust", "--env"])
                .arg(format!("POSTGRES_INITDB_ARGS={}", INITDB_OPTIONS.join(" ")))
                .args(["--publish", "127.0.0.1::5432", "--entrypoint", "sh", image])
                .args(["-c", CONTAINER_START_WATCHED, "sh", STOP_WHEN_IDLE])
                .args([idle_seconds(idle_timeout), RUNNING_LOCK.to_string()])
                .arg("postgres");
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
/// and accept connections, read-only ones included while it recovers, which
/// the entrypoint's temporary server never does.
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
            } else if listening && line.contains("database system is ready to accept") {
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

#[cfg(all(test, unix))]
mod tests {
    use super::{
        ClusterSource, TestDbError, close_on_exec_beyond_standard, discard, idle_seconds,
        running_port, start_clone,
    };
    use core::time::Duration;
    use std::path::Path;

    #[test]
    fn an_idle_timeout_rounds_up_to_whole_seconds_and_never_to_none() {
        let seconds =
            [0, 1, 1_000, 1_001].map(|millis| idle_seconds(Duration::from_millis(millis)));
        assert_eq!(seconds, ["1", "1", "1", "2"]);
    }

    /// A bin directory under `dir` whose `pg_ctl` is `program`, which a link
    /// provides since a freshly written script can fail to execute while
    /// another test's fork still holds it open for writing.
    fn fake_bin(dir: &Path, program: &str) -> std::path::PathBuf {
        let bin = dir.join("bin");
        std::fs::create_dir(&bin).expect("the bin directory");
        std::os::unix::fs::symlink(program, bin.join("pg_ctl")).expect("the fake pg_ctl");
        bin
    }

    /// A data directory under `dir` whose `postmaster.pid` holds `contents`.
    fn data_with_pid_file(dir: &Path, contents: &str) -> std::path::PathBuf {
        let data = dir.join("data");
        std::fs::create_dir(&data).expect("the data directory");
        std::fs::write(data.join("postmaster.pid"), contents).expect("the pid file");
        data
    }

    #[test]
    fn a_pid_file_of_a_cluster_pg_ctl_reports_down_means_no_running_cluster() {
        let dir = tempfile::tempdir().expect("a directory");
        let data = data_with_pid_file(dir.path(), "1\n/data\n0\n5432\n");
        let found = running_port(&fake_bin(dir.path(), "/bin/false"), &data).expect("no error");
        assert_eq!(found, None);
    }

    #[test]
    fn the_port_comes_from_the_fourth_line_of_the_pid_file() {
        let dir = tempfile::tempdir().expect("a directory");
        let data = data_with_pid_file(dir.path(), "1\n/data\n0\n54321\n");
        let found = running_port(&fake_bin(dir.path(), "/bin/true"), &data).expect("no error");
        assert_eq!(found, Some(54321));
    }

    #[test]
    fn a_pid_file_without_a_port_is_reported() {
        let dir = tempfile::tempdir().expect("a directory");
        let data = data_with_pid_file(dir.path(), "1\n/data\n");
        let found = running_port(&fake_bin(dir.path(), "/bin/true"), &data);
        assert!(
            matches!(&found, Err(TestDbError::Output { output, .. }) if output == "1\n/data\n"),
            "{found:?}"
        );
    }

    #[test]
    fn an_unreadable_pid_file_is_reported() {
        let dir = tempfile::tempdir().expect("a directory");
        let data = dir.path().join("data");
        std::fs::create_dir_all(data.join("postmaster.pid")).expect("a directory as pid file");
        let found = running_port(&fake_bin(dir.path(), "/bin/true"), &data);
        assert!(
            matches!(
                found,
                Err(TestDbError::Io {
                    action: "reading",
                    ..
                })
            ),
            "{found:?}"
        );
    }

    /// The native source of a bin directory under `dir` whose `pg_ctl` reports
    /// every cluster down and whose `pg_basebackup` succeeds without writing.
    fn native_backing_up_nothing(dir: &Path) -> ClusterSource {
        let bin = fake_bin(dir, "/bin/false");
        std::os::unix::fs::symlink("/bin/true", bin.join("pg_basebackup"))
            .expect("the fake pg_basebackup");
        ClusterSource::Native { bin }
    }

    #[test]
    fn data_that_cannot_be_removed_is_reported_on_discard() {
        let dir = tempfile::tempdir().expect("a directory");
        let slot = dir.path().join("slot-0");
        std::fs::create_dir(&slot).expect("the slot");
        std::fs::write(slot.join("data"), "").expect("a file as data directory");
        let discarded = discard(&native_backing_up_nothing(dir.path()), dir.path(), 0);
        assert!(
            matches!(
                discarded,
                Err(TestDbError::Io {
                    action: "removing",
                    ..
                })
            ),
            "{discarded:?}"
        );
    }

    #[test]
    fn a_backup_without_server_settings_is_reported() {
        let dir = tempfile::tempdir().expect("a directory");
        let source = native_backing_up_nothing(dir.path());
        let started = start_clone(&source, dir.path(), 0, 1, 1, Duration::MAX);
        assert!(
            matches!(
                &started,
                Err(TestDbError::Io { action: "appending to", path, .. })
                    if path.ends_with("postgresql.auto.conf")
            ),
            "{started:?}"
        );
    }

    #[test]
    fn a_recovery_signal_that_cannot_be_created_is_reported() {
        let dir = tempfile::tempdir().expect("a directory");
        let source = native_backing_up_nothing(dir.path());
        let data = dir.path().join("slot-0").join("data");
        std::fs::create_dir_all(data.join("recovery.signal")).expect("a directory as signal");
        std::fs::write(data.join("postgresql.auto.conf"), "").expect("the server settings");
        let started = start_clone(&source, dir.path(), 0, 1, 1, Duration::MAX);
        assert!(
            matches!(
                &started,
                Err(TestDbError::Io { action: "creating", path, .. })
                    if path.ends_with("recovery.signal")
            ),
            "{started:?}"
        );
    }

    #[test]
    fn a_missing_pg_ctl_is_reported() {
        let dir = tempfile::tempdir().expect("a directory");
        let data = data_with_pid_file(dir.path(), "1\n/data\n0\n5432\n");
        let found = running_port(&dir.path().join("missing"), &data);
        assert!(matches!(found, Err(TestDbError::Spawn { .. })), "{found:?}");
    }

    #[test]
    fn descriptors_above_standard_error_are_marked_close_on_exec() {
        // SAFETY: duplicating standard error yields a descriptor without close-on-exec.
        let descriptor = unsafe { libc::dup(2) };
        assert!(descriptor > 2, "the duplicate: {descriptor}");
        close_on_exec_beyond_standard().expect("the marking");
        // SAFETY: `descriptor` is open and owned by this test.
        let flags = unsafe { libc::fcntl(descriptor, libc::F_GETFD) };
        // SAFETY: as above, and closed exactly once.
        unsafe { libc::close(descriptor) };
        assert_eq!(flags & libc::FD_CLOEXEC, libc::FD_CLOEXEC);
    }
}
