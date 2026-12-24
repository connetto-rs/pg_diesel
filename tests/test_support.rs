//! Contracts of the `test-support` cluster pool, on the clusters
//! `ClusterSource::from_env` selects.
#![cfg(feature = "test-support")]

use core::num::NonZeroUsize;
use core::time::Duration;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;

use diesel::connection::SimpleConnection;
use diesel::pg::data_types::{PgLsn, PgTimestamp};
use diesel::prelude::*;
use diesel::sql_types::Text;
use pg_diesel::sql_traits::traits::{DatabaseLike, TableLike};
use pg_diesel::test_support::{ClusterSource, Lease, Pool, TestDbError};
use pg_diesel::v18::schema::pg_catalog::{
    pg_class::pg_class, pg_database::pg_database, pg_db_role_setting::pg_db_role_setting,
    pg_replication_slots::pg_replication_slots, pg_roles::pg_roles,
    pg_subscription::pg_subscription,
};

#[diesel::declare_sql_function]
extern "SQL" {
    /// The current value of the setting `name`.
    fn current_setting(name: Text) -> Text;

    /// The name of the connected database.
    fn current_database() -> Text;

    /// The control file's version, catalog version, system identifier and
    /// time of last change.
    fn pg_control_system() -> diesel::sql_types::Record<(
        diesel::sql_types::Integer,
        diesel::sql_types::Integer,
        diesel::sql_types::BigInt,
        diesel::sql_types::Timestamptz,
    )>;

    /// The control file's record of the latest checkpoint, its transaction
    /// ids typed as the 32-bit `oid` they share a wire format with.
    fn pg_control_checkpoint() -> diesel::sql_types::Record<(
        diesel::sql_types::PgLsn,
        diesel::sql_types::PgLsn,
        diesel::sql_types::Text,
        diesel::sql_types::Integer,
        diesel::sql_types::Integer,
        diesel::sql_types::Bool,
        diesel::sql_types::Text,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Oid,
        diesel::sql_types::Timestamptz,
    )>;
}

diesel::table! {
    /// The table the promoted clone test copies.
    item (id) {
        /// The row's identifier.
        id -> Integer,
    }
}

/// A row of `pg_control_checkpoint`.
type Checkpoint = (
    PgLsn,
    PgLsn,
    String,
    i32,
    i32,
    bool,
    String,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    u32,
    PgTimestamp,
);

/// A `PostgreSQL` 17 image, which the pool must refuse.
const POSTGRES_17_IMAGE: &str =
    "postgres:17-alpine@sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325";

/// The variable naming the pool directory of the killed holder.
const KILLED_HOLDER_DIR: &str = "PG_DIESEL_TESTDB_KILLED_HOLDER_DIR";

const SHORT_IDLE_TIMEOUT: Duration = Duration::from_secs(1);

/// Bounds the wait for a cluster to stop, so a missing stop fails the test.
const STOP_BOUND: Duration = Duration::from_mins(2);

/// A pool of `size` clusters of its own for the test `name`.
fn own_pool(name: &str, size: usize) -> Pool {
    Pool::new(
        ClusterSource::from_env(),
        pool_dir(name),
        NonZeroUsize::new(size).expect("a positive pool size"),
    )
}

/// The directory of the pool of the test `name`.
fn pool_dir(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(name)
}

/// Waits until the cluster of slot `index` of the pool in `dir` has stopped,
/// which its container's exit or its server log since the latest start
/// reports.
fn wait_until_stopped(dir: &Path, index: usize) {
    let mut command = match ClusterSource::from_env() {
        ClusterSource::Native { .. } => {
            let log = std::fs::read_dir(dir)
                .expect("the pool directory")
                .map(|entry| entry.expect("a pool root entry").path())
                .map(|root| root.join(format!("slot-{index}")).join("postgres.log"))
                .find(|log| log.exists())
                .expect("the server log");
            let latest_start = std::fs::read_to_string(&log)
                .expect("the server log's text")
                .lines()
                .zip(1_usize..)
                .filter(|(line, _)| line.contains("starting PostgreSQL"))
                .last()
                .expect("a server start in the log")
                .1;
            let mut command = Command::new("tail");
            command
                .args(["--follow", &format!("--lines=+{latest_start}")])
                .arg(log);
            command
        }
        ClusterSource::Image { .. } => {
            let containers = Command::new("docker")
                .args(["ps", "--all", "--filter"])
                .arg(format!("name=_{index}$"))
                .args(["--format", "{{.ID}} {{.Label \"pg_diesel.testdb\"}}"])
                .output()
                .expect("docker ps");
            let containers = String::from_utf8(containers.stdout).expect("the containers");
            let container = containers
                .lines()
                .filter_map(|line| line.split_once(' '))
                .find(|(_, root)| Path::new(root).starts_with(dir))
                .expect("the slot's container")
                .0;
            let mut command = Command::new("docker");
            command.args(["wait", container]);
            command
        }
    };
    let mut events = command
        .stdout(Stdio::piped())
        .spawn()
        .expect("the stop events");
    let lines = BufReader::new(events.stdout.take().expect("the piped events")).lines();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let reports_stop = |line: String| {
            line.parse::<i32>().is_ok() || line.contains("database system is shut down")
        };
        if lines.map_while(Result::ok).any(reports_stop) {
            let _ = sender.send(());
        }
    });
    let stopped = receiver.recv_timeout(STOP_BOUND);
    let _ = events.kill();
    let _ = events.wait();
    stopped.expect("the cluster stops within the bound");
}

/// How many relations named `name` the database behind `connection` holds.
fn relations_named(connection: &mut PgConnection, name: &str) -> i64 {
    pg_class::table
        .filter(pg_class::relname.eq(name))
        .count()
        .get_result(connection)
        .expect("the relation count")
}

/// The value of the setting `name` on `connection`.
fn setting(connection: &mut PgConnection, name: &str) -> String {
    diesel::select(current_setting(name))
        .get_result(connection)
        .expect("the setting")
}

/// Leaves a role, a database, role and system settings, a logical slot and an
/// object in `postgres` and in `template1` on the leased cluster.
fn leave_leftovers(lease: &Lease) {
    let mut admin = lease.admin().expect("the admin connection");
    admin
        .batch_execute(
            "CREATE ROLE leftover_role;
             GRANT CONNECT ON DATABASE postgres TO leftover_role;
             ALTER ROLE ALL SET search_path = \"$user\", public, postgis;
             ALTER ROLE postgres SET work_mem = '8MB';
             ALTER ROLE ALL IN DATABASE postgres SET work_mem = '7MB';
             ALTER ROLE postgres IN DATABASE postgres SET work_mem = '6MB';
             CREATE TABLE leftover_table (id integer);",
        )
        .expect("the cluster-wide leftovers");
    admin
        .batch_execute("ALTER SYSTEM SET work_mem = '9MB'")
        .expect("the system setting");
    admin
        .batch_execute("CREATE DATABASE leftover_template IS_TEMPLATE true")
        .expect("the template database");
    let database = lease.create_database().expect("a database");
    database
        .apply("CREATE TABLE owned (id integer); ALTER TABLE owned OWNER TO leftover_role;")
        .expect("the database leftovers");
    // A logical slot refuses a transaction that already wrote.
    database
        .apply("SELECT pg_create_logical_replication_slot('leftover_slot', 'pgoutput')")
        .expect("the replication slot");
    database
        .apply(
            "CREATE SUBSCRIPTION leftover_subscription
             CONNECTION 'host=127.0.0.1 dbname=nowhere' PUBLICATION nothing
             WITH (connect = false)",
        )
        .expect("the subscription");
    let mut template1 = PgConnection::establish(&lease.url("template1")).expect("template1");
    template1
        .batch_execute("CREATE TABLE leftover_in_template (id integer)")
        .expect("the template1 leftover");
}

/// The system identifier of the cluster behind `connection` and the
/// timeline of its latest checkpoint.
fn identity(connection: &mut PgConnection) -> (i64, i32) {
    let (_, _, system_identifier, _): (i32, i32, i64, PgTimestamp) =
        diesel::select(pg_control_system())
            .get_result(connection)
            .expect("the control system");
    let checkpoint: Checkpoint = diesel::select(pg_control_checkpoint())
        .get_result(connection)
        .expect("the control checkpoint");
    (system_identifier, checkpoint.3)
}

/// The identifiers in `item` on `connection`, in order.
fn items(connection: &mut PgConnection) -> Vec<i32> {
    item::table
        .select(item::id)
        .order(item::id)
        .load(connection)
        .expect("the items")
}

/// Asserts the two clusters of `pool` have system identifiers of their own.
fn assert_independent_clusters(pool: &Pool) {
    let first = pool.lease().expect("the first lease");
    let second = pool.lease().expect("the second lease");
    let (first_system, _) = identity(&mut first.admin().expect("the first admin"));
    let (second_system, _) = identity(&mut second.admin().expect("the second admin"));
    assert_ne!(first_system, second_system, "two leases share a cluster");
}

/// Asserts the leased cluster holds only what `initdb` made.
fn assert_pristine(lease: &Lease) {
    let mut admin = lease.admin().expect("the admin connection");
    let databases: Vec<String> = pg_database::table
        .select(pg_database::datname)
        .order(pg_database::datname)
        .load(&mut admin)
        .expect("the databases");
    assert_eq!(databases, ["postgres", "template0", "template1"]);
    let roles: Vec<Option<String>> = pg_roles::table
        .filter(pg_roles::oid.ne(10))
        .filter(pg_roles::rolname.not_like("pg\\_%"))
        .select(pg_roles::rolname)
        .load(&mut admin)
        .expect("the roles");
    assert_eq!(roles, Vec::<Option<String>>::new());
    let role_settings: i64 = pg_db_role_setting::table
        .count()
        .get_result(&mut admin)
        .expect("the role settings");
    assert_eq!(role_settings, 0, "role settings left behind");
    let subscriptions: i64 = pg_subscription::table
        .count()
        .get_result(&mut admin)
        .expect("the subscriptions");
    assert_eq!(subscriptions, 0, "subscriptions left behind");
    let slots: i64 = pg_replication_slots::table
        .count()
        .get_result(&mut admin)
        .expect("the replication slots");
    assert_eq!(slots, 0, "replication slots left behind");
    assert_eq!(relations_named(&mut admin, "leftover_table"), 0);
    assert_eq!(setting(&mut admin, "work_mem"), "4MB");
    let mut template1 = PgConnection::establish(&lease.url("template1")).expect("template1");
    assert_eq!(relations_named(&mut template1, "leftover_in_template"), 0);
}

#[test]
fn a_lease_leaves_nothing_for_the_next_holder() {
    let pool = own_pool("a_lease_leaves_nothing_for_the_next_holder", 1);
    let lease = pool.lease().expect("a lease");
    leave_leftovers(&lease);
    lease.close().expect("the release");
    assert_pristine(&pool.lease().expect("the next lease"));
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn a_cluster_missing_a_database_initdb_made_serves_the_next_lease() {
    let pool = own_pool(
        "a_cluster_missing_a_database_initdb_made_serves_the_next_lease",
        1,
    );
    for (missing, connected) in [("postgres", "template1"), ("template1", "postgres")] {
        let lease = pool.lease().expect("a lease");
        let mut connection =
            PgConnection::establish(&lease.url(connected)).expect("the other database");
        // `DROP DATABASE` refuses to share a query string with another statement.
        for statement in [
            format!("ALTER DATABASE {missing} IS_TEMPLATE false"),
            format!("DROP DATABASE {missing} WITH (FORCE)"),
        ] {
            connection
                .batch_execute(&statement)
                .unwrap_or_else(|error| panic!("{statement}: {error}"));
        }
        drop(connection);
        drop(lease);
        let lease = pool
            .lease()
            .unwrap_or_else(|error| panic!("the lease without {missing}: {error}"));
        assert_pristine(&lease);
    }
    pool.stop_idle().expect("the clusters stop");
}

/// The holder the test below kills, running only when that test sets
/// [`KILLED_HOLDER_DIR`].
#[test]
#[ignore = "run as a child process by the_next_holder_drops_a_killed_holders_leftovers"]
fn killed_holder() {
    let Some(dir) = std::env::var_os(KILLED_HOLDER_DIR) else {
        return;
    };
    let pool = Pool::new(
        ClusterSource::from_env(),
        PathBuf::from(dir),
        NonZeroUsize::MIN,
    );
    let lease = pool.lease().expect("a lease");
    leave_leftovers(&lease);
    std::process::abort();
}

#[test]
fn the_next_holder_drops_a_killed_holders_leftovers() {
    let name = "the_next_holder_drops_a_killed_holders_leftovers";
    let status = Command::new(std::env::current_exe().expect("the test binary"))
        .args(["killed_holder", "--exact", "--ignored", "--nocapture"])
        .env(KILLED_HOLDER_DIR, pool_dir(name))
        .status()
        .expect("the killed holder runs");
    assert!(!status.success(), "the holder was not killed: {status}");
    let pool = own_pool(name, 1);
    assert_pristine(&pool.lease().expect("the next lease"));
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn clusters_stop_once_no_client_connected_for_the_idle_timeout() {
    let name = "clusters_stop_once_no_client_connected_for_the_idle_timeout";
    let pool = own_pool(name, 2).with_idle_timeout(SHORT_IDLE_TIMEOUT);
    let leases = [(); 2].map(|()| pool.lease().expect("a lease"));
    let urls = leases.each_ref().map(|lease| lease.url("postgres"));
    drop(leases);
    for index in 0..2 {
        wait_until_stopped(&pool_dir(name), index);
    }
    // The first lease may hold either slot, so both stop before any URL is tried.
    for url in urls {
        assert!(
            PgConnection::establish(&url).is_err(),
            "the cluster at {url} still runs"
        );
    }
    drop(pool.lease().expect("a lease on a stopped cluster"));
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn a_connected_client_keeps_its_cluster_up() {
    let pool = own_pool("a_connected_client_keeps_its_cluster_up", 1)
        .with_idle_timeout(SHORT_IDLE_TIMEOUT);
    let lease = pool.lease().expect("a lease");
    let mut client = lease.admin().expect("a client");
    // Asserts that nothing happens while the timeout passes, so the wait is time itself.
    std::thread::sleep(SHORT_IDLE_TIMEOUT * 5);
    assert_eq!(setting(&mut client, "wal_level"), "logical");
    drop(client);
    drop(lease);
    pool.stop_idle().expect("the clusters stop");
}

/// The holder the test below kills, running only when that test sets
/// [`KILLED_HOLDER_DIR`].
#[test]
#[ignore = "run as a child process by the_cluster_of_a_killed_holder_stops"]
fn killed_idle_holder() {
    let Some(dir) = std::env::var_os(KILLED_HOLDER_DIR) else {
        return;
    };
    let pool = Pool::new(
        ClusterSource::from_env(),
        PathBuf::from(dir),
        NonZeroUsize::MIN,
    )
    .with_idle_timeout(SHORT_IDLE_TIMEOUT);
    let _lease = pool.lease().expect("a lease");
    std::process::abort();
}

#[test]
fn the_cluster_of_a_killed_holder_stops() {
    let name = "the_cluster_of_a_killed_holder_stops";
    let status = Command::new(std::env::current_exe().expect("the test binary"))
        .args(["killed_idle_holder", "--exact", "--ignored", "--nocapture"])
        .env(KILLED_HOLDER_DIR, pool_dir(name))
        .status()
        .expect("the killed holder runs");
    assert!(!status.success(), "the holder was not killed: {status}");
    wait_until_stopped(&pool_dir(name), 0);
    own_pool(name, 1).stop_idle().expect("the clusters stop");
}

#[test]
fn a_promoted_clone_copies_the_cluster_onto_a_later_timeline_until_released() {
    let pool = own_pool(
        "a_promoted_clone_copies_the_cluster_onto_a_later_timeline_until_released",
        2,
    );
    let primary = pool.lease().expect("the primary lease");
    let database = primary.create_database().expect("a database");
    database
        .apply("CREATE TABLE item (id integer PRIMARY KEY); INSERT INTO item VALUES (1);")
        .expect("the copied row");
    let clone = primary.promoted_clone().expect("the clone");
    let mut on_primary = database.connect().expect("the primary database");
    let mut on_clone =
        PgConnection::establish(&clone.url(database.name())).expect("the database on the clone");
    let (primary_system, primary_timeline) = identity(&mut on_primary);
    let (clone_system, clone_timeline) = identity(&mut on_clone);
    assert_eq!(clone_system, primary_system);
    assert!(
        clone_timeline > primary_timeline,
        "timeline {clone_timeline} of the clone against {primary_timeline} of the primary"
    );
    diesel::insert_into(item::table)
        .values(item::id.eq(2))
        .execute(&mut on_clone)
        .expect("a write on the clone");
    assert_eq!(items(&mut on_primary), [1]);
    assert_eq!(items(&mut on_clone), [1, 2]);
    clone
        .create_database()
        .expect("a database beside the copied ones");
    drop(on_clone);
    clone.close().expect("the clone's release");
    drop(on_primary);
    drop(primary);
    assert_independent_clusters(&pool);
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn a_clone_marker_that_cannot_be_written_or_removed_is_reported() {
    let name = "a_clone_marker_that_cannot_be_written_or_removed_is_reported";
    let pool = own_pool(name, 2);
    let primary = pool.lease().expect("the primary lease");
    let root = std::fs::read_dir(pool_dir(name))
        .expect("the pool directory")
        .map(|entry| entry.expect("a pool root entry").path())
        .find(|root| (0..2).any(|index| is_locked(&root.join(format!("slot-{index}.lock")))))
        .expect("the pool root whose slot the primary holds");
    let free = (0..2)
        .find(|index| !is_locked(&root.join(format!("slot-{index}.lock"))))
        .expect("a slot the primary does not hold");
    let marker = root.join(format!("slot-{free}.clone"));
    std::fs::create_dir(&marker).expect("a directory as clone marker");
    let refused = primary.promoted_clone();
    assert!(
        matches!(
            refused,
            Err(TestDbError::Io {
                action: "creating",
                ..
            })
        ),
        "{refused:?}"
    );
    let refused = pool.lease();
    assert!(
        matches!(
            refused,
            Err(TestDbError::Io {
                action: "removing",
                ..
            })
        ),
        "{refused:?}"
    );
    std::fs::remove_dir(&marker).expect("the directory as clone marker");
    drop(primary);
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn a_promoted_clone_needs_a_second_cluster() {
    let pool = own_pool("a_promoted_clone_needs_a_second_cluster", 1);
    let lease = pool.lease().expect("a lease");
    let refused = lease.promoted_clone();
    assert!(
        matches!(&refused, Err(TestDbError::TooFewClusters { size }) if size.get() == 1),
        "{refused:?}"
    );
    drop(lease);
    pool.stop_idle().expect("the clusters stop");
}

/// The clone holder the test below kills, running only when that test sets
/// [`KILLED_HOLDER_DIR`].
#[test]
#[ignore = "run as a child process by the_next_holder_discards_a_killed_holders_clone"]
fn killed_clone_holder() {
    let Some(dir) = std::env::var_os(KILLED_HOLDER_DIR) else {
        return;
    };
    let pool = Pool::new(
        ClusterSource::from_env(),
        PathBuf::from(dir),
        NonZeroUsize::new(2).expect("two clusters"),
    );
    let lease = pool.lease().expect("a lease");
    let _clone = lease.promoted_clone().expect("the clone");
    std::process::abort();
}

#[test]
fn the_next_holder_discards_a_killed_holders_clone() {
    let name = "the_next_holder_discards_a_killed_holders_clone";
    let status = Command::new(std::env::current_exe().expect("the test binary"))
        .args(["killed_clone_holder", "--exact", "--ignored", "--nocapture"])
        .env(KILLED_HOLDER_DIR, pool_dir(name))
        .status()
        .expect("the killed holder runs");
    assert!(!status.success(), "the holder was not killed: {status}");
    let pool = own_pool(name, 2);
    assert_independent_clusters(&pool);
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn concurrent_leases_hold_distinct_clusters_until_one_is_released() {
    let name = "concurrent_leases_hold_distinct_clusters_until_one_is_released";
    let pool = own_pool(name, 2);
    let first = pool.lease().expect("the first lease");
    let second = pool.lease().expect("the second lease");
    assert_ne!(first.url("postgres"), second.url("postgres"));
    // Nothing releases a cluster during this wait, so its bound is the assertion.
    let full = own_pool(name, 2)
        .with_lease_timeout(Duration::from_millis(200))
        .lease();
    assert!(
        matches!(full, Err(TestDbError::Timeout { .. })),
        "a third lease on a full pool: {full:?}"
    );
    pool.stop_idle().expect("held clusters stay up");
    PgConnection::establish(&second.url("postgres")).expect("a held cluster still answers");
    let released = first.url("postgres");
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| own_pool(name, 2).lease().map(|lease| lease.url("postgres")));
        drop(first);
        assert_eq!(
            waiting.join().expect("the waiting lease").expect("a lease"),
            released
        );
    });
    drop(second);
    pool.stop_idle().expect("the clusters stop");
}

/// The number of threads of this process.
#[cfg(target_os = "linux")]
fn thread_count() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("the threads of this process")
        .count()
}

/// The variable giving how many leases each process of the waiting test takes.
#[cfg(target_os = "linux")]
const WAITING_LEASES: &str = "PG_DIESEL_TESTDB_WAITING_LEASES";

/// One process of the test below, alone so that its threads can be counted,
/// running only when that test sets [`KILLED_HOLDER_DIR`]. It waits on a pool
/// of two clusters its parent holds.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "run as a child process by waiting_leases_share_a_bounded_number_of_threads"]
fn waiting_leases() {
    let Some(dir) = std::env::var_os(KILLED_HOLDER_DIR) else {
        return;
    };
    let waiting: usize = std::env::var(WAITING_LEASES)
        .expect("the number of leases")
        .parse()
        .expect("a number of leases");
    let pool = Pool::new(
        ClusterSource::from_env(),
        PathBuf::from(dir),
        NonZeroUsize::new(2).expect("a positive pool size"),
    );
    let before = thread_count();
    let hurried = pool.clone().with_lease_timeout(Duration::from_millis(20));
    for _ in 0..waiting {
        let refused = hurried.lease();
        assert!(
            matches!(refused, Err(TestDbError::Timeout { .. })),
            "a lease on a full pool: {refused:?}"
        );
    }
    let left = thread_count() - before;
    assert!(left <= 1, "{left} threads left by leases that timed out");
    println!("\nwaiting");
    std::thread::scope(|scope| {
        for _ in 0..waiting {
            scope.spawn(|| {
                let lease = pool.lease().expect("a lease in turn");
                let threads = thread_count() - before;
                lease.close().expect("the release");
                assert!(
                    threads <= waiting + 1,
                    "{threads} threads for {waiting} waiting leases"
                );
            });
        }
    });
}

#[cfg(target_os = "linux")]
#[test]
fn waiting_leases_share_a_bounded_number_of_threads() {
    let name = "waiting_leases_share_a_bounded_number_of_threads";
    let pool = own_pool(name, 2);
    let held = [(); 2].map(|()| pool.lease().expect("a held lease"));
    let mut processes = ["8", "1", "1", "1", "1"].map(|leases| {
        Command::new(std::env::current_exe().expect("the test binary"))
            .args(["waiting_leases", "--exact", "--ignored", "--nocapture"])
            .env(KILLED_HOLDER_DIR, pool_dir(name))
            .env(WAITING_LEASES, leases)
            .stdout(Stdio::piped())
            .spawn()
            .expect("a waiting process")
    });
    let mut outputs = processes
        .each_mut()
        .map(|process| BufReader::new(process.stdout.take().expect("the piped output")).lines());
    let waited = outputs
        .each_mut()
        .map(|lines| lines.any(|line| line.is_ok_and(|line| line == "waiting")));
    drop(held);
    let ended =
        processes.map(|mut process| process.wait().expect("the waiting process ends").success());
    pool.stop_idle().expect("the clusters stop");
    assert_eq!(waited, [true; 5], "the processes that waited");
    assert_eq!(ended, [true; 5], "the processes granted every lease");
}

#[test]
fn a_copied_database_carries_its_template_and_reads_back() {
    let pool = own_pool("a_copied_database_carries_its_template_and_reads_back", 1);
    let lease = pool.lease().expect("a lease");
    let template = lease.create_database().expect("the template database");
    template
        .apply("CREATE TABLE item (id integer PRIMARY KEY)")
        .expect("the table");
    let copy = lease.create_database_from(&template).expect("the copy");
    let mut connection = PgConnection::establish(&copy.url()).expect("the copy's URL");
    assert_eq!(
        diesel::select(current_database())
            .get_result::<String>(&mut connection)
            .expect("the database name"),
        copy.name()
    );
    drop(connection);
    let database = copy.read(["public"]).expect("the read");
    let tables: Vec<&str> = database.tables().map(TableLike::table_name).collect();
    assert_eq!(tables, ["item"]);
    drop(lease);
    pool.stop_idle().expect("the clusters stop");
}

#[test]
fn a_cluster_of_another_major_is_refused() {
    let pool = Pool::new(
        ClusterSource::Image {
            reference: POSTGRES_17_IMAGE.to_owned(),
        },
        pool_dir("a_cluster_of_another_major_is_refused"),
        NonZeroUsize::MIN,
    );
    let refused = pool.lease();
    assert!(
        matches!(refused, Err(TestDbError::UnsupportedMajor { found: 17 })),
        "{refused:?}"
    );
    pool.stop_idle().expect("the clusters stop");
}

/// Stops the cluster of the pool in `dir` whose only slot a lease holds, behind the pool's back.
fn stop_behind_the_pool(dir: &Path) {
    let root = std::fs::read_dir(dir)
        .expect("the pool directory")
        .map(|entry| entry.expect("a pool root entry").path())
        .find(|root| is_locked(&root.join("slot-0.lock")))
        .expect("the pool root whose slot the lease holds");
    let mut command = match ClusterSource::from_env() {
        ClusterSource::Native { bin } => {
            let mut command = Command::new(bin.join("pg_ctl"));
            command
                .args(["stop", "-m", "fast", "-w", "-D"])
                .arg(root.join("slot-0").join("data"));
            command
        }
        ClusterSource::Image { .. } => {
            let container = Command::new("docker")
                .args(["ps", "--quiet", "--filter"])
                .arg(format!("label=pg_diesel.testdb={}", root.display()))
                .output()
                .expect("docker ps");
            let container = String::from_utf8(container.stdout).expect("a container id");
            let mut command = Command::new("docker");
            command.args(["stop", container.trim()]);
            command
        }
    };
    let stopped = command
        .stdout(Stdio::null())
        .status()
        .expect("the stop command");
    assert!(stopped.success(), "the stop: {stopped}");
}

/// Whether another open file holds the lock on `path`.
fn is_locked(path: &Path) -> bool {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .is_ok_and(|file| matches!(file.try_lock(), Err(std::fs::TryLockError::WouldBlock)))
}

#[test]
fn a_cluster_stopped_under_a_lease_restarts_on_the_next_lease() {
    let name = "a_cluster_stopped_under_a_lease_restarts_on_the_next_lease";
    let pool = own_pool(name, 1);
    let lease = pool.lease().expect("the first lease");
    stop_behind_the_pool(&pool_dir(name));
    drop(lease);
    let lease = pool.lease().expect("the lease after the stop");
    lease
        .create_database()
        .expect("a database on the restarted cluster");
    drop(lease);
    pool.stop_idle().expect("the clusters stop");
}

/// The name the container of the only slot of the pool in `dir` shares with
/// its volume.
fn container_name(dir: &Path) -> String {
    let root = std::fs::read_dir(dir)
        .expect("the pool directory")
        .map(|entry| entry.expect("a pool root entry").path())
        .next()
        .expect("the pool root");
    let containers = Command::new("docker")
        .args(["ps", "--all", "--format", "{{.Names}}", "--filter"])
        .arg(format!("label=pg_diesel.testdb={}", root.display()))
        .output()
        .expect("docker ps");
    let name = String::from_utf8(containers.stdout).expect("a container name");
    assert!(
        !name.trim().is_empty(),
        "no container of {}",
        root.display()
    );
    name.trim().to_owned()
}

/// Waits until docker has reported every volume of `volumes` removed since
/// `since`, whichever process removed it.
fn wait_until_removed(volumes: &[String], since: Duration) {
    let mut command = Command::new("docker");
    command
        .args(["events", "--filter", "event=destroy"])
        .args(["--format", "{{.Actor.ID}}", "--since"])
        .arg(since.as_secs().to_string());
    for volume in volumes {
        command.args(["--filter", &format!("volume={volume}")]);
    }
    let mut events = command
        .stdout(Stdio::piped())
        .spawn()
        .expect("the removal events");
    let lines = BufReader::new(events.stdout.take().expect("the piped events")).lines();
    let (sender, receiver) = mpsc::channel();
    let mut left = volumes.to_vec();
    std::thread::spawn(move || {
        for line in lines.map_while(Result::ok) {
            left.retain(|volume| *volume != line);
            if left.is_empty() {
                let _ = sender.send(());
                return;
            }
        }
    });
    let removed = receiver.recv_timeout(STOP_BOUND);
    let _ = events.kill();
    let _ = events.wait();
    removed.expect("the volumes are removed within the bound");
}

#[test]
fn a_new_container_removes_what_pools_of_deleted_directories_left() {
    if matches!(ClusterSource::from_env(), ClusterSource::Native { .. }) {
        return;
    }
    let [volume_left, container_left, kept] =
        ["orphan_volume", "orphan_container", "kept_volume"].map(pool_dir);
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("a time after the epoch");
    let [volume, container, kept_volume] = [
        ("orphan_volume", &volume_left),
        ("orphan_container", &container_left),
        ("kept_volume", &kept),
    ]
    .map(|(name, dir)| {
        let pool = own_pool(name, 1);
        let lease = pool.lease().expect("a lease");
        let volume = container_name(dir);
        if dir == &container_left {
            stop_behind_the_pool(dir);
            drop(lease);
        } else {
            drop(lease);
            pool.stop_idle().expect("the clusters stop");
        }
        volume
    });
    for dir in [&volume_left, &container_left] {
        std::fs::remove_dir_all(dir).expect("the pool directory is deleted");
    }
    let pool = own_pool(
        "a_new_container_removes_what_pools_of_deleted_directories_left",
        1,
    );
    drop(pool.lease().expect("a lease in a new container"));
    pool.stop_idle().expect("the clusters stop");
    wait_until_removed(&[volume, container], since);
    let inspected = Command::new("docker")
        .args(["volume", "inspect", &kept_volume])
        .stdout(Stdio::null())
        .status()
        .expect("docker volume inspect");
    assert!(inspected.success(), "the volume of a pool still there");
}

#[test]
fn an_unusable_directory_or_program_is_reported() {
    let file = pool_dir("an_unusable_directory_or_program_is_reported");
    std::fs::create_dir_all(file.parent().expect("a parent")).expect("the target directory");
    std::fs::write(&file, "").expect("a file where the pool directory goes");
    let under_file = Pool::new(ClusterSource::from_env(), &file, NonZeroUsize::MIN);
    assert!(
        matches!(
            under_file.lease(),
            Err(TestDbError::Io {
                action: "creating",
                ..
            })
        ),
        "a pool under a file"
    );
    under_file
        .stop_idle()
        .expect("a pool never created stops nothing");
    let missing = Pool::new(
        ClusterSource::Native {
            bin: file.join("bin"),
        },
        PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("missing_programs"),
        NonZeroUsize::MIN,
    );
    assert!(
        matches!(missing.lease(), Err(TestDbError::Spawn { .. })),
        "a bin directory without initdb"
    );
}

#[test]
fn the_cluster_offers_the_planned_extensions_and_logical_wal() {
    let pool = own_pool(
        "the_cluster_offers_the_planned_extensions_and_logical_wal",
        1,
    );
    let lease = pool.lease().expect("a lease");
    let database = lease.create_database().expect("a database");
    database
        .apply("CREATE EXTENSION vector; CREATE EXTENSION postgis; CREATE EXTENSION \"uuid-ossp\";")
        .expect("the extensions");
    assert_eq!(
        setting(&mut database.connect().expect("a connection"), "wal_level"),
        "logical"
    );
    drop(lease);
    pool.stop_idle().expect("the clusters stop");
}
