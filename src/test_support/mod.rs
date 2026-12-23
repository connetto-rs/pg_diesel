//! A pool of `PostgreSQL` 18 clusters for tests, each held by one lease at a
//! time through a lock file and reset when a lease starts and ends.
//!
//! [`Pool::from_env`] reads `PG_DIESEL_TESTDB_BIN`, `PG_DIESEL_TESTDB_IMAGE`,
//! `PG_DIESEL_TESTDB_DIR` and `PG_DIESEL_TESTDB_CLUSTERS`.

mod cluster;
mod reset;
mod waiting;

use core::cell::Cell;
use core::num::NonZeroUsize;
use core::time::Duration;
use std::ffi::OsString;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::Arc;

use diesel::connection::SimpleConnection;
use diesel::sql_types::{Bool, Integer};
use diesel::{Connection, ConnectionError, PgConnection, RunQueryDsl};

use crate::database::{PgDatabaseBuildError, PgDieselDatabase, PgDieselDatabaseBuilder};
use pg_diesel_core::database::ServerVersion;

/// The image [`ClusterSource::from_env`] runs when no variable names another.
pub const DEFAULT_IMAGE: &str = "ghcr.io/connetto-rs/pg_diesel-testdb:pg18-db9965e1524a@sha256:8edd8e2491728bab50a87b73c04bcc103b5a814caf04a1e87e110671fa65fc8d";

/// The `PostgreSQL` major version every pooled cluster must run.
pub const MAJOR: u32 = 18;

/// The environment variable naming a native `PostgreSQL` 18 bin directory.
pub const BIN_VARIABLE: &str = "PG_DIESEL_TESTDB_BIN";
/// The environment variable naming the image when no bin directory is set.
pub const IMAGE_VARIABLE: &str = "PG_DIESEL_TESTDB_IMAGE";
/// The environment variable naming the directory holding the pool.
pub const DIR_VARIABLE: &str = "PG_DIESEL_TESTDB_DIR";
/// The environment variable naming how many clusters the pool holds.
pub const CLUSTERS_VARIABLE: &str = "PG_DIESEL_TESTDB_CLUSTERS";

/// How long [`Pool::lease`] waits for a cluster unless told otherwise.
const DEFAULT_LEASE_TIMEOUT: Duration = Duration::from_mins(10);

/// How long a cluster stays up without a client unless told otherwise.
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_mins(15);

/// How long [`Lease::promoted_clone`] waits for the copy to finish promoting.
const PROMOTION_WAIT_SECONDS: i32 = 120;

#[diesel::declare_sql_function]
extern "SQL" {
    /// Promotes the standby, waiting up to `wait_seconds` for the promotion
    /// to finish and answering whether it did.
    fn pg_promote(wait: Bool, wait_seconds: Integer) -> Bool;
}

/// Where the clusters of a pool come from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClusterSource {
    /// Clusters made by `initdb` and run by `pg_ctl` from this bin directory.
    Native {
        /// The directory holding `initdb`, `pg_ctl`, `postgres`,
        /// `pg_basebackup` and `psql`.
        bin: PathBuf,
    },
    /// Containers of this image, run through the `docker` command.
    Image {
        /// The image reference, pinned by digest.
        reference: String,
    },
}

impl ClusterSource {
    /// Native clusters when [`BIN_VARIABLE`] is set, containers of
    /// [`IMAGE_VARIABLE`] or else [`DEFAULT_IMAGE`] otherwise.
    #[must_use]
    pub fn from_env() -> Self {
        Self::from_lookup(|name| std::env::var_os(name))
    }

    /// As [`ClusterSource::from_env`], with `lookup` reading the variables.
    fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> Self {
        if let Some(bin) = lookup(BIN_VARIABLE) {
            return Self::Native { bin: bin.into() };
        }
        Self::Image {
            reference: lookup(IMAGE_VARIABLE).map_or_else(
                || DEFAULT_IMAGE.to_owned(),
                |reference| reference.to_string_lossy().into_owned(),
            ),
        }
    }

    /// Names the pool directory of this source, so pools of different
    /// sources sharing a directory never share a lock.
    fn key(&self) -> String {
        match self {
            Self::Native { bin } => {
                format!("native-{:016x}", fnv1a(bin.as_os_str().as_encoded_bytes()))
            }
            Self::Image { reference } => format!("image-{:016x}", fnv1a(reference.as_bytes())),
        }
    }
}

/// A fixed set of clusters that [`Pool::lease`] hands out one test at a
/// time, shared by every process using the same directory and source.
#[derive(Debug, Clone)]
pub struct Pool {
    /// Where the clusters come from.
    source: Arc<ClusterSource>,
    /// The directory holding the lock files and native data directories.
    root: Arc<Path>,
    /// How many clusters the pool holds.
    size: NonZeroUsize,
    /// How long a lease waits for a free cluster.
    lease_timeout: Duration,
    /// How long a cluster stays up without a client.
    idle_timeout: Duration,
}

impl Pool {
    /// A pool of `size` clusters from `source`, its lock files under `dir`.
    #[must_use]
    pub fn new(source: ClusterSource, dir: impl AsRef<Path>, size: NonZeroUsize) -> Self {
        let root = dir
            .as_ref()
            .join(format!("pg_diesel-testdb-{}", source.key()));
        Self {
            source: source.into(),
            root: root.into(),
            size,
            lease_timeout: DEFAULT_LEASE_TIMEOUT,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
        }
    }

    /// A pool configured by the environment, under `default_dir` unless
    /// [`DIR_VARIABLE`] names another directory, holding as many clusters as
    /// [`CLUSTERS_VARIABLE`] says or else the available parallelism.
    ///
    /// # Errors
    ///
    /// Returns [`TestDbError::InvalidClusterCount`] when
    /// [`CLUSTERS_VARIABLE`] is no positive integer.
    pub fn from_env(default_dir: impl AsRef<Path>) -> Result<Self, TestDbError> {
        Self::from_lookup(|name| std::env::var_os(name), default_dir)
    }

    /// As [`Pool::from_env`], with `lookup` reading the variables.
    fn from_lookup(
        lookup: impl Fn(&str) -> Option<OsString>,
        default_dir: impl AsRef<Path>,
    ) -> Result<Self, TestDbError> {
        let size = match lookup(CLUSTERS_VARIABLE) {
            Some(value) => {
                let value = value.to_string_lossy();
                value
                    .parse()
                    .map_err(|_| TestDbError::InvalidClusterCount {
                        value: value.into_owned(),
                    })?
            }
            None => std::thread::available_parallelism().unwrap_or(NonZeroUsize::MIN),
        };
        let source = ClusterSource::from_lookup(&lookup);
        Ok(match lookup(DIR_VARIABLE) {
            Some(dir) => Self::new(source, PathBuf::from(dir), size),
            None => Self::new(source, default_dir, size),
        })
    }

    /// Bounds how long [`Pool::lease`] waits for a free cluster.
    #[must_use]
    pub fn with_lease_timeout(mut self, lease_timeout: Duration) -> Self {
        self.lease_timeout = lease_timeout;
        self
    }

    /// Sets how long a cluster runs without a client before it stops itself,
    /// 15 minutes by default and rounded up to whole seconds. It stops one to
    /// two such periods after its last client disconnected, even under a
    /// lease or after the leasing process was killed, and the next lease
    /// starts it again. A running cluster keeps the period it started with,
    /// and a container the one it was created with.
    #[must_use]
    pub fn with_idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Takes a cluster no other lease holds, starting it when it is down and
    /// dropping whatever an earlier holder left on it. A cluster that cannot
    /// be started, reached or reset is discarded for a new one.
    ///
    /// # Errors
    ///
    /// Returns [`TestDbError::Timeout`] when no cluster comes free within the
    /// lease timeout, [`TestDbError::UnsupportedMajor`] when the cluster runs
    /// another major than [`MAJOR`], and the error of a failed discard or of
    /// a new cluster's failed start or reset.
    pub fn lease(&self) -> Result<Lease, TestDbError> {
        std::fs::create_dir_all(&self.root).map_err(|source| TestDbError::Io {
            action: "creating",
            path: self.root.to_path_buf(),
            source,
        })?;
        let (index, lock) = self.lock_slot()?;
        self.discard_clone(index)?;
        let kept = self
            .connect_running(index)
            .or_else(|_| {
                // The idle cluster may be stopping itself. The second start reports what else fails.
                let _ = cluster::stop(&self.source, &self.root, index);
                self.connect_running(index)
            })
            .and_then(Self::reset_supported);
        let endpoint = match kept {
            Ok(endpoint) => endpoint,
            Err(error @ TestDbError::UnsupportedMajor { .. }) => return Err(error),
            Err(_) => {
                cluster::discard(&self.source, &self.root, index)?;
                self.connect_running(index)
                    .and_then(Self::reset_supported)?
            }
        };
        Ok(Lease {
            pool: self.clone(),
            index,
            endpoint,
            promoted_clone: false,
            databases: Cell::new(0),
            closed: false,
            _lock: lock,
        })
    }

    /// Starts the cluster of slot `index` unless it runs and connects to it,
    /// failing when it is stopping itself. The connection holds the lock that
    /// keeps the cluster from judging itself idle meanwhile.
    fn connect_running(&self, index: usize) -> Result<(Endpoint, PgConnection), TestDbError> {
        let port = cluster::start(&self.source, &self.root, index, self.idle_timeout)?;
        let endpoint = Endpoint { port };
        let mut admin = endpoint.connect(ADMIN_DATABASE)?;
        admin.batch_execute(&format!(
            "SELECT pg_advisory_lock_shared({})",
            cluster::RUNNING_LOCK
        ))?;
        Ok((endpoint, admin))
    }

    /// Resets the cluster at `endpoint` through `admin`, refusing one of
    /// another major than [`MAJOR`].
    fn reset_supported(
        (endpoint, mut admin): (Endpoint, PgConnection),
    ) -> Result<Endpoint, TestDbError> {
        let found = ServerVersion::load(&mut admin)?.major();
        if found != MAJOR {
            return Err(TestDbError::UnsupportedMajor { found });
        }
        reset::run(endpoint, admin)?;
        Ok(endpoint)
    }

    /// The file marking slot `index` as holding a promoted clone, which
    /// shares another cluster's system identifier and so never serves a
    /// later lease.
    fn clone_marker(&self, index: usize) -> PathBuf {
        self.root.join(format!("slot-{index}.clone"))
    }

    /// Discards the cluster of slot `index` when it is a promoted clone, so
    /// the slot's next start makes a cluster of its own.
    fn discard_clone(&self, index: usize) -> Result<(), TestDbError> {
        let marker = self.clone_marker(index);
        if !marker.exists() {
            return Ok(());
        }
        cluster::discard(&self.source, &self.root, index)?;
        std::fs::remove_file(&marker).map_err(|source| TestDbError::Io {
            action: "removing",
            path: marker,
            source,
        })
    }

    /// Stops every cluster of the pool that no lease holds.
    ///
    /// # Errors
    ///
    /// Returns the error of a lock file that cannot be opened or of a failed
    /// stop.
    pub fn stop_idle(&self) -> Result<(), TestDbError> {
        if !self.root.exists() {
            return Ok(());
        }
        for index in 0..self.size.get() {
            // The lock is held until the cluster has stopped.
            if let Some(_lock) = self.try_lock(&Self::slot_file(index))? {
                cluster::stop(&self.source, &self.root, index)?;
            }
        }
        Ok(())
    }

    /// Locks a free slot, waiting for one behind the leases already waiting
    /// when every slot is held.
    fn lock_slot(&self) -> Result<(usize, File), TestDbError> {
        if !self.has_waiting()
            && let Some(_turn) = self.try_lock(&self.turn_file())?
        {
            let size = self.size.get();
            let first = usize::try_from(std::process::id()).unwrap_or_default() % size;
            for index in (first..size).chain(0..first) {
                if let Some(lock) = self.try_lock(&Self::slot_file(index))? {
                    return Ok((index, lock));
                }
            }
        }
        self.wait_for_slot()
    }

    /// The name of the lock file of slot `index`.
    fn slot_file(index: usize) -> String {
        format!("slot-{index}.lock")
    }

    /// Locks the file `name` of the pool directory unless another holds it.
    fn try_lock(&self, name: &str) -> Result<Option<File>, TestDbError> {
        let lock = self.open_lock(name)?;
        self.locked(name, lock.try_lock())
            .map(|locked| locked.then_some(lock))
    }

    /// Whether `tried` locked the file `name`, or the error that kept it from
    /// being tried.
    fn locked(&self, name: &str, tried: Result<(), TryLockError>) -> Result<bool, TestDbError> {
        match tried {
            Ok(()) => Ok(true),
            Err(TryLockError::WouldBlock) => Ok(false),
            Err(TryLockError::Error(source)) => Err(TestDbError::Io {
                action: "locking",
                path: self.root.join(name),
                source,
            }),
        }
    }

    /// Opens the lock file `name` of the pool directory.
    fn open_lock(&self, name: &str) -> Result<File, TestDbError> {
        let path = self.root.join(name);
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| TestDbError::Io {
                action: "opening",
                path,
                source,
            })
    }
}

/// The database every cluster keeps, which administrative connections use.
const ADMIN_DATABASE: &str = "postgres";

/// The address of a running cluster, reached as its bootstrap superuser.
#[derive(Debug, Clone, Copy)]
struct Endpoint {
    /// The port the cluster listens on at `127.0.0.1`.
    port: u16,
}

impl Endpoint {
    /// The URL of `database` on this cluster.
    fn url(self, database: &str) -> String {
        format!("postgres://postgres@127.0.0.1:{}/{database}", self.port)
    }

    /// Connects to `database` on this cluster.
    fn connect(self, database: &str) -> Result<PgConnection, TestDbError> {
        let url = self.url(database);
        PgConnection::establish(&url).map_err(|source| TestDbError::Connect { url, source })
    }

    /// Promotes this cluster, paused at its recovery target, and checkpoints
    /// so `pg_control_checkpoint` reports the new timeline.
    fn promote(self) -> Result<(), TestDbError> {
        let mut admin = self.connect(ADMIN_DATABASE)?;
        let promoted: bool =
            diesel::select(pg_promote(true, PROMOTION_WAIT_SECONDS)).get_result(&mut admin)?;
        if !promoted {
            return Err(TestDbError::NotPromoted {
                url: self.url(ADMIN_DATABASE),
                waited_seconds: PROMOTION_WAIT_SECONDS,
            });
        }
        admin.batch_execute("CHECKPOINT")?;
        Ok(())
    }
}

/// One cluster held exclusively until the lease drops, when its databases,
/// roles and settings are dropped and its lock released.
#[derive(Debug)]
pub struct Lease {
    /// The pool the cluster belongs to.
    pool: Pool,
    /// The pool slot of the cluster.
    index: usize,
    /// The cluster this lease holds.
    endpoint: Endpoint,
    /// Whether the cluster is a promoted clone, discarded instead of reset.
    promoted_clone: bool,
    /// How many databases this lease created, which numbers the next one.
    databases: Cell<u32>,
    /// Whether [`Lease::close`] already released the cluster.
    closed: bool,
    /// The slot's lock file, released when it closes after the release.
    _lock: File,
}

impl Lease {
    /// The URL of `database` on the held cluster, as its bootstrap superuser.
    #[must_use]
    pub fn url(&self, database: &str) -> String {
        self.endpoint.url(database)
    }

    /// Connects to the `postgres` database as the bootstrap superuser, the
    /// place for cluster-wide statements such as `CREATE ROLE`.
    ///
    /// # Errors
    ///
    /// Returns [`TestDbError::Connect`] when the cluster refuses.
    pub fn admin(&self) -> Result<PgConnection, TestDbError> {
        self.endpoint.connect(ADMIN_DATABASE)
    }

    /// Creates an empty database from `template0`.
    ///
    /// # Errors
    ///
    /// Returns the error of connecting or of `CREATE DATABASE`.
    pub fn create_database(&self) -> Result<TestDatabase<'_>, TestDbError> {
        self.create_database_with_template("template0")
    }

    /// Creates a database copied from `template`, which nobody may be
    /// connected to.
    ///
    /// # Errors
    ///
    /// Returns the error of connecting or of `CREATE DATABASE`.
    pub fn create_database_from(
        &self,
        template: &TestDatabase<'_>,
    ) -> Result<TestDatabase<'_>, TestDbError> {
        self.create_database_with_template(&template.name)
    }

    /// Copies the held cluster with `pg_basebackup` into another cluster of
    /// the pool, recovers the copy to the backup's consistency point and
    /// promotes it, so it shares the held cluster's system identifier on a
    /// later timeline. The copy keeps every database, table and row the held
    /// cluster had, but no replication slot, and is discarded when its lease
    /// ends.
    ///
    /// # Errors
    ///
    /// Returns [`TestDbError::TooFewClusters`] when the pool holds a single
    /// cluster, [`TestDbError::Timeout`] when no other cluster comes free
    /// within the lease timeout, [`TestDbError::NotPromoted`] when the copy
    /// does not finish promoting, and the error of a failed backup or start.
    pub fn promoted_clone(&self) -> Result<Self, TestDbError> {
        let pool = &self.pool;
        if pool.size.get() < 2 {
            return Err(TestDbError::TooFewClusters { size: pool.size });
        }
        let (index, lock) = pool.lock_slot()?;
        let marker = pool.clone_marker(index);
        File::create(&marker).map_err(|source| TestDbError::Io {
            action: "creating",
            path: marker,
            source,
        })?;
        cluster::discard(&pool.source, &pool.root, index)?;
        let port = cluster::start_clone(
            &pool.source,
            &pool.root,
            index,
            self.index,
            self.endpoint.port,
            pool.idle_timeout,
        )?;
        let endpoint = Endpoint { port };
        endpoint.promote()?;
        Ok(Self {
            pool: pool.clone(),
            index,
            endpoint,
            promoted_clone: true,
            databases: Cell::new(self.databases.get()),
            closed: false,
            _lock: lock,
        })
    }

    /// Resets the cluster, or discards it when it is a promoted clone, and
    /// releases it, reporting what [`Drop`] could only print.
    ///
    /// # Errors
    ///
    /// Returns the error of the reset or discard, which the next lease
    /// retries.
    pub fn close(mut self) -> Result<(), TestDbError> {
        self.closed = true;
        self.release()
    }

    /// Discards a promoted clone, or drops the databases, roles and settings
    /// left on any other cluster.
    fn release(&self) -> Result<(), TestDbError> {
        if self.promoted_clone {
            return self.pool.discard_clone(self.index);
        }
        self.endpoint
            .connect(ADMIN_DATABASE)
            .and_then(|admin| reset::run(self.endpoint, admin))
    }

    /// Creates the next numbered database from `template`.
    fn create_database_with_template(
        &self,
        template: &str,
    ) -> Result<TestDatabase<'_>, TestDbError> {
        let number = self.databases.get();
        self.databases.set(number.wrapping_add(1));
        let name = format!("test_{number}");
        self.admin()?.batch_execute(&format!(
            "CREATE DATABASE {name} TEMPLATE {}",
            quote_identifier(template)
        ))?;
        Ok(TestDatabase { lease: self, name })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        if let Err(error) = self.release() {
            let _ = writeln!(
                std::io::stderr(),
                "releasing the cluster on port {} failed, the next lease retries: {error}",
                self.endpoint.port
            );
        }
    }
}

/// A database on a leased cluster, dropped when the lease ends.
#[derive(Debug)]
pub struct TestDatabase<'lease> {
    /// The lease whose cluster holds the database.
    lease: &'lease Lease,
    /// The database's name.
    name: String,
}

impl TestDatabase<'_> {
    /// The database's name.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The URL of the database, as the bootstrap superuser.
    #[must_use]
    pub fn url(&self) -> String {
        self.lease.url(&self.name)
    }

    /// Connects to the database as the bootstrap superuser.
    ///
    /// # Errors
    ///
    /// Returns [`TestDbError::Connect`] when the cluster refuses.
    pub fn connect(&self) -> Result<PgConnection, TestDbError> {
        self.lease.endpoint.connect(&self.name)
    }

    /// Runs `sql` on a connection of its own through the simple query
    /// protocol.
    ///
    /// # Errors
    ///
    /// Returns the error of connecting or of the first failing statement.
    pub fn apply(&self, sql: &str) -> Result<(), TestDbError> {
        Ok(self.connect()?.batch_execute(sql)?)
    }

    /// Reads `schemas` into a [`PgDieselDatabase`] inside one
    /// `REPEATABLE READ READ ONLY` transaction.
    ///
    /// # Errors
    ///
    /// Returns the error of connecting or of the read.
    pub fn read<I, S>(&self, schemas: I) -> Result<PgDieselDatabase, TestDbError>
    where
        I: IntoIterator<Item = S>,
        S: ToString + AsRef<str>,
    {
        let mut connection = self.connect()?;
        Ok(connection
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(|connection| {
                PgDieselDatabase::try_from(
                    PgDieselDatabaseBuilder::default()
                        .connection(connection)
                        .catalog(&self.name)
                        .schemas(schemas),
                )
            })?)
    }
}

/// The errors of leasing a cluster and working on it.
#[derive(Debug, thiserror::Error)]
pub enum TestDbError {
    /// A file system operation failed.
    #[error("{action} {}: {source}", .path.display())]
    Io {
        /// What was being done to the path.
        action: &'static str,
        /// The path acted on.
        path: PathBuf,
        /// The failure.
        #[source]
        source: std::io::Error,
    },
    /// No free port on `127.0.0.1` could be found.
    #[error("finding a free port on 127.0.0.1: {source}")]
    FreePort {
        /// The failure.
        #[source]
        source: std::io::Error,
    },
    /// A command could not start.
    #[error("starting `{command}`: {source}")]
    Spawn {
        /// The command line.
        command: String,
        /// The failure.
        #[source]
        source: std::io::Error,
    },
    /// A command exited unsuccessfully.
    #[error("`{command}` exited with {status}: {stderr}")]
    Command {
        /// The command line.
        command: String,
        /// The exit status.
        status: ExitStatus,
        /// What the command wrote to standard error.
        stderr: String,
    },
    /// A command printed something this module cannot read.
    #[error("`{command}` printed `{output}`")]
    Output {
        /// The command line.
        command: String,
        /// What the command printed.
        output: String,
    },
    /// A container stopped or stayed silent before accepting connections.
    #[error("the container {name} was not ready within {waited:?}")]
    NotReady {
        /// The container's name.
        name: String,
        /// How long the readiness wait lasted.
        waited: Duration,
    },
    /// Every cluster stayed held for the whole lease timeout.
    #[error("no cluster in {} came free within {waited:?}", .directory.display())]
    Timeout {
        /// The pool directory.
        directory: Arc<Path>,
        /// How long the lease waited.
        waited: Duration,
    },
    /// Every lock file of the pool failed to lock.
    #[error("no lock file in {} could be locked", .directory.display())]
    Unlockable {
        /// The pool directory.
        directory: Arc<Path>,
    },
    /// [`CLUSTERS_VARIABLE`] holds no positive integer.
    #[error("{CLUSTERS_VARIABLE}={value} is no positive cluster count")]
    InvalidClusterCount {
        /// The variable's value.
        value: String,
    },
    /// [`Lease::promoted_clone`] needs a second cluster in the pool.
    #[error("a promoted clone needs a pool of two clusters or more, this one holds {size}")]
    TooFewClusters {
        /// How many clusters the pool holds.
        size: NonZeroUsize,
    },
    /// A promoted clone did not finish promoting.
    #[error("{url} did not finish promoting within {waited_seconds} seconds")]
    NotPromoted {
        /// The URL of the clone's `postgres` database.
        url: String,
        /// How long the promotion wait lasted.
        waited_seconds: i32,
    },
    /// The cluster runs a major version other than [`MAJOR`].
    #[error("the cluster runs PostgreSQL {found}, the pool needs {MAJOR}")]
    UnsupportedMajor {
        /// The major version the cluster runs.
        found: u32,
    },
    /// Connecting to a database failed.
    #[error("connecting to {url}: {source}")]
    Connect {
        /// The database URL.
        url: String,
        /// The failure.
        #[source]
        source: ConnectionError,
    },
    /// A statement failed.
    #[error(transparent)]
    Query(#[from] diesel::result::Error),
    /// Reading the catalog failed.
    #[error(transparent)]
    Read(#[from] PgDatabaseBuildError),
}

/// Quotes `identifier` for SQL.
fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

/// The 64-bit FNV-1a hash of `bytes`, stable across Rust releases.
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::{
        ADMIN_DATABASE, BIN_VARIABLE, CLUSTERS_VARIABLE, ClusterSource, DEFAULT_IMAGE,
        DIR_VARIABLE, IMAGE_VARIABLE, Pool, TestDbError, TryLockError, cluster,
    };
    use core::num::NonZeroUsize;
    use diesel::connection::SimpleConnection;
    use std::ffi::OsString;
    use std::path::Path;

    /// A lookup answering `variables` and nothing else.
    fn variables<'a>(variables: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            variables
                .iter()
                .find(|(variable, _)| *variable == name)
                .map(|(_, value)| OsString::from(value))
        }
    }

    #[test]
    fn the_default_image_serves_when_no_variable_names_a_source() {
        assert_eq!(
            ClusterSource::from_lookup(variables(&[])),
            ClusterSource::Image {
                reference: DEFAULT_IMAGE.to_owned()
            }
        );
    }

    #[test]
    fn a_bin_directory_selects_native_clusters_over_an_image() {
        let pool = Pool::from_lookup(
            variables(&[
                (BIN_VARIABLE, "/opt/pg18/bin"),
                (IMAGE_VARIABLE, "elsewhere:18"),
                (CLUSTERS_VARIABLE, "3"),
                (DIR_VARIABLE, "/pool"),
            ]),
            "/unused",
        )
        .expect("a pool");
        assert_eq!(
            *pool.source,
            ClusterSource::Native {
                bin: "/opt/pg18/bin".into()
            }
        );
        assert_eq!(pool.size.get(), 3);
        assert_eq!(pool.root.parent(), Some(Path::new("/pool")));
    }

    #[test]
    fn a_named_image_and_the_default_directory_serve_when_unset_otherwise() {
        let pool = Pool::from_lookup(variables(&[(IMAGE_VARIABLE, "elsewhere:18")]), "/target")
            .expect("a pool");
        assert_eq!(
            *pool.source,
            ClusterSource::Image {
                reference: "elsewhere:18".to_owned()
            }
        );
        assert_eq!(pool.root.parent(), Some(Path::new("/target")));
    }

    #[test]
    fn a_lease_restarts_a_cluster_that_stops_as_it_connects() {
        let dir = tempfile::tempdir().expect("a directory");
        let pool = Pool::new(ClusterSource::from_env(), dir.path(), NonZeroUsize::MIN);
        let lease = pool.lease().expect("the first lease");
        let stopped = lease.endpoint;
        lease.close().expect("the release");
        let mut watcher = stopped.connect(ADMIN_DATABASE).expect("the watcher");
        watcher
            .batch_execute(&format!(
                "SET statement_timeout = '2min'; SELECT pg_advisory_lock({})",
                cluster::RUNNING_LOCK
            ))
            .expect("the watcher's lock");
        // PostgreSQL reports no event when a session starts waiting for a lock.
        let stopping = std::thread::spawn(move || {
            watcher.batch_execute(
                "DO $$ BEGIN
                   WHILE NOT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory' AND NOT granted) LOOP
                     PERFORM pg_sleep(0.01);
                   END LOOP;
                 END $$;
                 COPY (SELECT) TO PROGRAM 'kill -INT $(head -n 1 postmaster.pid)';
                 SELECT pg_sleep(60);",
            )
        });
        let lease = pool.lease().expect("a lease on the restarted cluster");
        stopping
            .join()
            .expect("the watcher's thread")
            .expect_err("the shutdown ends the watcher's session");
        assert!(
            stopped.connect(ADMIN_DATABASE).is_err(),
            "the first cluster still runs"
        );
        lease.close().expect("the release");
        cluster::discard(&pool.source, &pool.root, 0).expect("the cluster is discarded");
    }

    #[test]
    fn an_unopenable_lock_file_is_reported_before_any_cluster_starts() {
        let dir = tempfile::tempdir().expect("a directory");
        let pool = Pool::new(
            ClusterSource::Native {
                bin: dir.path().join("missing"),
            },
            dir.path(),
            NonZeroUsize::MIN,
        );
        std::fs::create_dir_all(pool.root.join("slot-0.lock")).expect("a directory as lock file");
        let refused = pool.lease();
        assert!(
            matches!(
                refused,
                Err(TestDbError::Io {
                    action: "opening",
                    ..
                })
            ),
            "{refused:?}"
        );
    }

    #[test]
    fn a_lock_that_fails_outright_is_reported_with_its_file() {
        let pool = Pool::from_lookup(variables(&[]), "/target").expect("a pool");
        let failed = pool.locked(
            "slot-3.lock",
            Err(TryLockError::Error(std::io::ErrorKind::Unsupported.into())),
        );
        assert!(
            matches!(
                &failed,
                Err(TestDbError::Io { action: "locking", path, .. }) if path.ends_with("slot-3.lock")
            ),
            "{failed:?}"
        );
    }

    #[test]
    fn a_cluster_count_other_than_a_positive_integer_is_refused() {
        for value in ["0", "two"] {
            let refused = Pool::from_lookup(variables(&[(CLUSTERS_VARIABLE, value)]), "/target");
            assert!(
                matches!(&refused, Err(TestDbError::InvalidClusterCount { value: found }) if found == value),
                "{value}: {refused:?}"
            );
        }
    }
}
