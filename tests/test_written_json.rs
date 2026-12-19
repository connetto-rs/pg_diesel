//! A written `json` resolved as the server it was read from resolves it.

mod test_utils;

use diesel::{PgConnection, RunQueryDsl, connection::SimpleConnection, dsl::sql, sql_types::Bool};
use pg_diesel::{PgDieselDatabase, database::PgDieselDatabaseBuilder};
use sql_traits::traits::{DataTypeLike, DatabaseLike};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};
use test_utils::{COMPILED_MAJORS, establish_connection, reference_docker};

#[tokio::test]
async fn written_json_follows_the_search_path_where_the_server_does() {
    let json = Parser::new(&PostgreSqlDialect {})
        .try_with_sql("json")
        .and_then(|mut parser| parser.parse_data_type())
        .expect("a PostgreSQL type");
    let path = [("app", false), ("pg_catalog", false)];
    for &major in COMPILED_MAJORS {
        let database_name = "written_json";
        let docker = reference_docker(major, database_name)
            .await
            .expect("the database starts");
        let mut connection: PgConnection =
            establish_connection(docker.port, database_name).expect("the connection opens");
        connection
            .batch_execute("CREATE SCHEMA app; CREATE DOMAIN app.json AS integer;")
            .expect("the fixture applies");
        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog(database_name)
            .schema("app")
            .tables(std::iter::empty::<(&str, &str)>())
            .try_into()
            .expect("the catalog reads");

        connection
            .batch_execute("SET search_path = app, pg_catalog")
            .expect("the path applies");
        let server_shadows = diesel::select(sql::<Bool>("pg_typeof(NULL::json)::oid >= 16384"))
            .get_result::<bool>(&mut connection)
            .expect("the server resolves json");
        assert_eq!(server_shadows, major < 17, "PostgreSQL {major}");

        let written = database.written_data_type(&json, &path);
        assert_eq!(
            written.base_type(&database).is_some(),
            server_shadows,
            "PostgreSQL {major}"
        );

        #[cfg(feature = "serde")]
        {
            let rows = PgDieselDatabaseBuilder::default()
                .connection(&mut connection)
                .catalog(database_name)
                .schema("app")
                .tables(std::iter::empty::<(&str, &str)>())
                .fetch()
                .expect("the catalog reads");
            let serialized = serde_json::to_string(&rows).expect("the rows serialize");
            let reassembled: PgDieselDatabase =
                serde_json::from_str::<pg_diesel::database::PgCatalogRows>(&serialized)
                    .expect("the rows deserialize")
                    .try_into()
                    .expect("the rows assemble");
            let written = reassembled.written_data_type(&json, &path);
            assert_eq!(
                written.base_type(&reassembled).is_some(),
                server_shadows,
                "PostgreSQL {major}, reassembled"
            );
        }
    }
}
