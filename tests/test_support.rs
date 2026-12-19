//! Contracts of the `test-support` cluster pool, on the clusters
//! `ClusterSource::from_env` selects.
#![cfg(feature = "test-support")]

use core::num::NonZeroUsize;
use core::time::Duration;
use std::path::PathBuf;
use std::process::Command;

use diesel::connection::SimpleConnection;
use diesel::prelude::*;
use diesel::sql_types::Text;
use pg_diesel::sql_traits::traits::{DatabaseLike, TableLike};
use pg_diesel::test_support::{ClusterSource, Lease, Pool, TestDbError};
use pg_diesel::v18::schema::pg_catalog::{
    pg_class::pg_class, pg_database::pg_database, pg_db_role_setting::pg_db_role_setting,
    pg_replication_slots::pg_replication_slots, pg_roles::pg_roles,
};

#[diesel::declare_sql_function]
extern "SQL" {
    /// The current value of the setting `name`.
    fn current_setting(name: Text) -> Text;
}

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
             CREATE TABLE leftover_table (id integer);",
        )
        .expect("the cluster-wide leftovers");
    admin
        .batch_execute("ALTER SYSTEM SET work_mem = '9MB'")
        .expect("the system setting");
    let database = lease.create_database().expect("a database");
    database
        .apply("CREATE TABLE owned (id integer); ALTER TABLE owned OWNER TO leftover_role;")
        .expect("the database leftovers");
    // A logical slot refuses a transaction that already wrote.
    database
        .apply("SELECT pg_create_logical_replication_slot('leftover_slot', 'pgoutput')")
        .expect("the replication slot");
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
    drop(lease);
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
    let database = copy.read(["public"]).expect("the read");
    let tables: Vec<&str> = database.tables().map(TableLike::table_name).collect();
    assert_eq!(tables, ["item"]);
    drop(lease);
    pool.stop_idle().expect("the clusters stop");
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
