//! Returning a cluster to the state `initdb` left, apart from the objects of
//! the bootstrap superuser outside `postgres` and `template1`.

use diesel::connection::SimpleConnection;
use diesel::dsl::exists;
use diesel::prelude::*;
use diesel::sql_types::{BigInt, Integer, Nullable, Text};

use super::{ADMIN_DATABASE, Endpoint, TestDbError, quote_identifier};
use crate::v18::schema::pg_catalog::{
    pg_cast::pg_cast, pg_class::pg_class, pg_collation::pg_collation, pg_database::pg_database,
    pg_db_role_setting::pg_db_role_setting, pg_default_acl::pg_default_acl,
    pg_event_trigger::pg_event_trigger, pg_extension::pg_extension,
    pg_foreign_data_wrapper::pg_foreign_data_wrapper, pg_foreign_server::pg_foreign_server,
    pg_namespace::pg_namespace, pg_operator::pg_operator, pg_proc::pg_proc,
    pg_publication::pg_publication, pg_replication_slots::pg_replication_slots, pg_roles::pg_roles,
    pg_stat_activity::pg_stat_activity, pg_subscription::pg_subscription, pg_type::pg_type,
};

/// The OID of the bootstrap superuser, which `initdb` creates.
const BOOTSTRAP_SUPERUSER: u32 = 10;

/// The first OID `PostgreSQL` hands an object created after `initdb`.
const FIRST_NORMAL_OBJECT_ID: u32 = 16384;

/// The databases `initdb` creates, which every reset keeps.
const KEPT_DATABASES: [&str; 3] = [ADMIN_DATABASE, "template0", "template1"];

/// How long a terminated backend may take to exit, in milliseconds.
const TERMINATION_TIMEOUT_MILLISECONDS: i64 = 10_000;

#[diesel::declare_sql_function]
extern "SQL" {
    /// The process id of the current backend.
    fn pg_backend_pid() -> Integer;

    /// Terminates the backend `pid`, waiting up to `timeout` milliseconds for
    /// it to exit.
    fn pg_terminate_backend(
        pid: Nullable<Integer>,
        timeout: BigInt,
    ) -> Nullable<diesel::sql_types::Bool>;
}

/// Drops every subscription, replication slot, database, role, role setting
/// and server setting a lease may have left, through `admin` on `endpoint`.
pub(super) fn run(endpoint: Endpoint, mut admin: PgConnection) -> Result<(), TestDbError> {
    terminate_backends(&mut admin)?;
    drop_subscriptions(endpoint, &mut admin)?;
    drop_replication_slots(&mut admin)?;
    drop_databases(&mut admin)?;
    drop_roles(endpoint, &mut admin)?;
    reset_settings(&mut admin)?;
    recreate_used_databases(endpoint, admin)
}

/// Terminates every other client backend and WAL sender.
fn terminate_backends(admin: &mut PgConnection) -> Result<(), TestDbError> {
    pg_stat_activity::table
        .filter(pg_stat_activity::pid.ne(pg_backend_pid().nullable()))
        .filter(pg_stat_activity::backend_type.eq_any(["client backend", "walsender"]))
        .select(pg_terminate_backend(
            pg_stat_activity::pid,
            TERMINATION_TIMEOUT_MILLISECONDS,
        ))
        .load::<Option<bool>>(admin)?;
    Ok(())
}

/// Drops every subscription from within its database, detaching its slot
/// first so the drop never contacts the publisher.
fn drop_subscriptions(endpoint: Endpoint, admin: &mut PgConnection) -> Result<(), TestDbError> {
    let subscriptions: Vec<(u32, String)> = pg_subscription::table
        .select((pg_subscription::subdbid, pg_subscription::subname))
        .load(admin)?;
    for (database, subscription) in subscriptions {
        let database: String = pg_database::table
            .filter(pg_database::oid.eq(database))
            .select(pg_database::datname)
            .get_result(admin)?;
        let subscription = quote_identifier(&subscription);
        endpoint.connect(&database)?.batch_execute(&format!(
            "ALTER SUBSCRIPTION {subscription} DISABLE;
             ALTER SUBSCRIPTION {subscription} SET (slot_name = NONE);
             DROP SUBSCRIPTION {subscription};"
        ))?;
    }
    Ok(())
}

/// Drops every replication slot, whose WAL sender is already terminated.
fn drop_replication_slots(admin: &mut PgConnection) -> Result<(), TestDbError> {
    let slots: Vec<Option<String>> = pg_replication_slots::table
        .select(pg_replication_slots::slot_name)
        .load(admin)?;
    for slot in slots.into_iter().flatten() {
        // `pg_drop_replication_slot` returns `void`, which no diesel SQL type
        // spells, so only this call stays a raw statement.
        diesel::sql_query("SELECT pg_drop_replication_slot($1)")
            .bind::<Text, _>(slot)
            .execute(admin)?;
    }
    Ok(())
}

/// Drops every database `initdb` did not create.
fn drop_databases(admin: &mut PgConnection) -> Result<(), TestDbError> {
    let databases: Vec<(String, bool)> = pg_database::table
        .filter(pg_database::datname.ne_all(KEPT_DATABASES))
        .select((pg_database::datname, pg_database::datistemplate))
        .load(admin)?;
    for (database, template) in databases {
        let database = quote_identifier(&database);
        if template {
            admin.batch_execute(&format!("ALTER DATABASE {database} IS_TEMPLATE false"))?;
        }
        admin.batch_execute(&format!("DROP DATABASE {database} WITH (FORCE)"))?;
    }
    Ok(())
}

/// Drops every role but the bootstrap superuser and the predefined roles,
/// after dropping what they own and hold in the kept databases.
fn drop_roles(endpoint: Endpoint, admin: &mut PgConnection) -> Result<(), TestDbError> {
    let roles: Vec<Option<String>> = pg_roles::table
        .filter(pg_roles::oid.ne(BOOTSTRAP_SUPERUSER))
        .filter(pg_roles::rolname.not_like("pg\\_%"))
        .select(pg_roles::rolname)
        .load(admin)?;
    let roles = roles
        .iter()
        .flatten()
        .map(|role| quote_identifier(role))
        .collect::<Vec<_>>()
        .join(", ");
    if roles.is_empty() {
        return Ok(());
    }
    let drop_owned = format!("DROP OWNED BY {roles} CASCADE");
    admin.batch_execute(&drop_owned)?;
    endpoint.connect("template1")?.batch_execute(&drop_owned)?;
    admin.batch_execute(&format!("DROP ROLE {roles}"))?;
    Ok(())
}

/// Resets every setting `ALTER ROLE`, `ALTER DATABASE` and `ALTER SYSTEM`
/// left behind.
fn reset_settings(admin: &mut PgConnection) -> Result<(), TestDbError> {
    let settings: Vec<(u32, u32)> = pg_db_role_setting::table
        .select((pg_db_role_setting::setdatabase, pg_db_role_setting::setrole))
        .load(admin)?;
    for (database, role) in settings {
        let database = name_of_database(admin, database)?;
        let role = name_of_role(admin, role)?;
        let statement = match (database, role) {
            (Some(database), Some(role)) => {
                format!("ALTER ROLE {role} IN DATABASE {database} RESET ALL")
            }
            (None, Some(role)) => format!("ALTER ROLE {role} RESET ALL"),
            (Some(database), None) => format!("ALTER ROLE ALL IN DATABASE {database} RESET ALL"),
            (None, None) => "ALTER ROLE ALL RESET ALL".to_owned(),
        };
        admin.batch_execute(&statement)?;
    }
    // `ALTER SYSTEM` refuses to share a query string with another statement.
    admin.batch_execute("ALTER SYSTEM RESET ALL")?;
    admin.batch_execute("SELECT pg_reload_conf()")?;
    Ok(())
}

/// The quoted name of the database `oid`, or `None` for every database.
fn name_of_database(admin: &mut PgConnection, oid: u32) -> Result<Option<String>, TestDbError> {
    if oid == 0 {
        return Ok(None);
    }
    let name: String = pg_database::table
        .filter(pg_database::oid.eq(oid))
        .select(pg_database::datname)
        .get_result(admin)?;
    Ok(Some(quote_identifier(&name)))
}

/// The quoted name of the role `oid`, or `None` for every role.
fn name_of_role(admin: &mut PgConnection, oid: u32) -> Result<Option<String>, TestDbError> {
    if oid == 0 {
        return Ok(None);
    }
    let name: Option<String> = pg_roles::table
        .filter(pg_roles::oid.eq(oid))
        .select(pg_roles::rolname)
        .get_result(admin)?;
    Ok(name.as_deref().map(quote_identifier))
}

/// Recreates `template1` and `postgres` from `template0` when a lease created
/// objects in them, which dropping roles leaves when the superuser owns them.
fn recreate_used_databases(endpoint: Endpoint, mut admin: PgConnection) -> Result<(), TestDbError> {
    let postgres_used = holds_created_objects(&mut admin)?;
    if holds_created_objects(&mut endpoint.connect("template1")?)? {
        admin.batch_execute("ALTER DATABASE template1 IS_TEMPLATE false")?;
        admin.batch_execute("DROP DATABASE template1 WITH (FORCE)")?;
        admin.batch_execute("CREATE DATABASE template1 TEMPLATE template0 IS_TEMPLATE true")?;
    }
    if postgres_used {
        drop(admin);
        let mut template1 = endpoint.connect("template1")?;
        template1.batch_execute(&format!("DROP DATABASE {ADMIN_DATABASE} WITH (FORCE)"))?;
        template1.batch_execute(&format!(
            "CREATE DATABASE {ADMIN_DATABASE} TEMPLATE template0"
        ))?;
    }
    Ok(())
}

/// Whether the database behind `connection` holds an object created after
/// `initdb`, other than a temporary schema.
fn holds_created_objects(connection: &mut PgConnection) -> Result<bool, TestDbError> {
    let created = FIRST_NORMAL_OBJECT_ID;
    Ok(diesel::select(
        exists(pg_class::table.filter(pg_class::oid.ge(created)))
            .or(exists(pg_proc::table.filter(pg_proc::oid.ge(created))))
            .or(exists(pg_type::table.filter(pg_type::oid.ge(created))))
            .or(exists(
                pg_namespace::table
                    .filter(pg_namespace::oid.ge(created))
                    .filter(pg_namespace::nspname.not_like("pg\\_temp\\_%"))
                    .filter(pg_namespace::nspname.not_like("pg\\_toast\\_temp\\_%")),
            ))
            .or(exists(
                pg_extension::table.filter(pg_extension::oid.ge(created)),
            ))
            .or(exists(
                pg_operator::table.filter(pg_operator::oid.ge(created)),
            ))
            .or(exists(pg_cast::table.filter(pg_cast::oid.ge(created))))
            .or(exists(
                pg_collation::table.filter(pg_collation::oid.ge(created)),
            ))
            .or(exists(pg_default_acl::table.select(pg_default_acl::oid)))
            .or(exists(
                pg_event_trigger::table.select(pg_event_trigger::oid),
            ))
            .or(exists(pg_publication::table.select(pg_publication::oid)))
            .or(exists(
                pg_foreign_data_wrapper::table.select(pg_foreign_data_wrapper::oid),
            ))
            .or(exists(
                pg_foreign_server::table.select(pg_foreign_server::oid),
            )),
    )
    .get_result(connection)?)
}
