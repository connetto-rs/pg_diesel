# `PostgreSQL` Diesel Models and Schemas

[![CI](https://github.com/connetto-rs/pg_diesel/workflows/Rust%20CI/badge.svg)](https://github.com/connetto-rs/pg_diesel/actions)
[![Security Audit](https://github.com/connetto-rs/pg_diesel/workflows/Security%20Audit/badge.svg)](https://github.com/connetto-rs/pg_diesel/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Codecov](https://codecov.io/gh/connetto-rs/pg_diesel/branch/main/graph/badge.svg)](https://codecov.io/gh/connetto-rs/pg_diesel)

Diesel schemas and models for 216 `PostgreSQL` metadata relations across `pg_catalog`, `information_schema` and `PostGIS`, so a program can read a live schema the way it reads its own tables. `PgDieselDatabaseBuilder` builds a `PgDieselDatabase` catalog for code generation, with lookup errors for unloaded inheritance parents and partition roots. The `sql_traits` crate is re-exported so a consumer speaks the version this crate was built against.

Not published on `crates.io` yet, so the registry and docs.rs badges are still missing.

## Reading a schema

The example leases a `PostgreSQL` 18 cluster from the `test-support` pool, and a program reading its own server passes its own connection to the same builder.

```rust
#[cfg(feature = "test-support")]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use pg_diesel::sql_traits::traits::{ColumnLike, DatabaseLike, ForeignKeyLike, TableLike};
    use pg_diesel::{PgDieselDatabase, database::PgDieselDatabaseBuilder, test_support::Pool};

    let pool = Pool::from_env(std::env::temp_dir())?;
    let lease = pool.lease()?;
    let database = lease.create_database()?;
    database.apply(
        "CREATE TABLE authors (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE books (id INTEGER PRIMARY KEY, author_id INTEGER NOT NULL REFERENCES authors (id));",
    )?;

    let mut connection = database.connect()?;
    let catalog = connection
        .build_transaction()
        .repeatable_read()
        .read_only()
        .run(|connection| {
            PgDieselDatabase::try_from(
                PgDieselDatabaseBuilder::default()
                    .connection(connection)
                    .catalog(database.name())
                    .schema("public"),
            )
        })?;

    let books = catalog
        .tables()
        .find(|table| table.table_name() == "books")
        .expect("the read holds books");
    let columns: Vec<&str> = books.columns(&catalog)?.map(ColumnLike::column_name).collect();
    assert_eq!(columns, ["id", "author_id"]);
    let reference = books.foreign_keys(&catalog)?.next().expect("books references authors");
    assert_eq!(reference.referenced_table(&catalog)?.table_name(), "authors");
    Ok(())
}

#[cfg(not(feature = "test-support"))]
fn main() {}
```

## Features

`serde` derives `Serialize`/`Deserialize` on the models. `routines` adds the 88-column `routines` table, which needs Diesel's `128-column-tables` and roughly triples compile time. Each of `postgres-14` to `postgres-18` compiles the catalog of that server version, and all five are on by default. `PgDieselDatabaseBuilder` reads the server's version when it connects and loads it through the matching catalog, so one build reads servers of different versions and refuses a version no feature compiled in. `pg_diesel::v14` to `pg_diesel::v18` hold the full catalog of each version, while `pg_diesel::schema` and `pg_diesel::models` hold the tables and models every version shares. A build that only meets some versions can leave the others out.

```toml
[dependencies]
pg_diesel = { version = "*", default-features = false, features = ["serde", "postgres-16", "postgres-17"] }
```

`test-support` adds `pg_diesel::test_support`, a pool of `PostgreSQL` 18 clusters that tests lease one at a time, natively when `PG_DIESEL_TESTDB_BIN` names a bin directory and in containers of the image under `testdb/` otherwise. A cluster stops itself once no client connected to it for 15 minutes, or for the period `Pool::with_idle_timeout` sets.

## Known limitations

Columns of types Diesel cannot read are absent from the schemas: `anyarray`, the internal statistics types (`pg_ndistinct`, `pg_dependencies`, `pg_mcv_list`, `_pg_statistic`), and `aclitem`, which the server has no binary output function for. The last one removes every ACL column, `relacl` and `initprivs` among them.

Two tables only appear in one query when `allow_tables_to_appear_in_same_query!` names them together. The common pairs are declared; send a pull request for the one you need.
