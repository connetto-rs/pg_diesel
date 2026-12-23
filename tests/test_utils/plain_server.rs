//! A `PostgreSQL` 18 server without extensions.

use diesel::{Connection, PgConnection};
use testcontainers::{
    ContainerAsync, GenericImage, ImageExt,
    core::{IntoContainerPort, WaitFor},
    runners::AsyncRunner,
};

/// Starts a server of its own and returns it beside a connection to its
/// `postgres` database. Dropping the container removes the server.
pub async fn server() -> (ContainerAsync<GenericImage>, PgConnection) {
    let container = GenericImage::new("postgres", "18.7")
        .with_exposed_port(5432.tcp())
        .with_wait_for(WaitFor::message_on_stderr(
            "database system is ready to accept connections",
        ))
        .with_env_var("POSTGRES_PASSWORD", "password")
        .start()
        .await
        .expect("PostgreSQL starts");
    let port = container
        .get_host_port_ipv4(5432)
        .await
        .expect("published port");
    let connection = PgConnection::establish(&format!(
        "postgres://postgres:password@localhost:{port}/postgres"
    ))
    .expect("connection");
    (container, connection)
}
