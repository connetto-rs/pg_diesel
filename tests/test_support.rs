//! Contracts of the `test-support` cluster pool, on the clusters
//! `ClusterSource::from_env` selects.
#![cfg(feature = "test-support")]

use core::num::NonZeroUsize;
use core::time::Duration;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use diesel::connection::SimpleConnection;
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
}

/// A `PostgreSQL` 17 image, which the pool must refuse.
const POSTGRES_17_IMAGE: &str =
    "postgres:17-alpine@sha256:84962f84a57fd2e6333de040999ad81cb6497e10bbf428579955fec06c5db325";

/// The variable naming the pool directory of the killed holder.
const KILLED_HOLDER_DIR: &str = "PG_DIESEL_TESTDB_KILLED_HOLDER_DIR";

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
