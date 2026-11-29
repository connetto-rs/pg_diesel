//! Sequences a column default draws from, read where `ParserDB` cannot
//! follow the DDL.

use pg_diesel::sql_traits::traits::{ColumnLike, SequenceLike, TableLike};

use super::{
    COMPILED_MAJORS, DatabaseLike, PgConnection, PgDieselDatabase, PgDieselDatabaseBuilder,
    SimpleConnection, establish_connection, reference_docker,
};

#[tokio::test]
async fn a_renamed_sequence_stays_drawn_after_a_new_one_takes_its_name() {
    for &major in COMPILED_MAJORS {
        let docker = reference_docker(major, "drawn_sequences").await.unwrap();
        let mut connection: PgConnection =
            establish_connection(docker.port, "drawn_sequences").unwrap();
        connection
            .batch_execute(
                "CREATE SCHEMA app;
                 CREATE SEQUENCE app.s;
                 CREATE TABLE app.t (id int8 DEFAULT nextval('app.s'));
                 ALTER SEQUENCE app.s RENAME TO s_now;
                 CREATE SEQUENCE app.s;",
            )
            .unwrap();
        let database: PgDieselDatabase = PgDieselDatabaseBuilder::default()
            .connection(&mut connection)
            .catalog("drawn_sequences")
            .schema("app")
            .try_into()
            .unwrap();
        let id = database
            .tables()
            .flat_map(|table| table.columns(&database).unwrap())
            .find(|column| column.column_name() == "id")
            .unwrap();
        let renamed = database
            .sequences()
            .find(|sequence| sequence.sequence_name() == "s_now")
            .unwrap();
        let drawn: Vec<_> = id.drawn_sequences(&database).collect();
        assert!(
            matches!(drawn.as_slice(), [only] if std::ptr::eq(*only, renamed)),
            "the default draws from the renamed sequence alone, not {:?}",
            drawn
                .iter()
                .map(|sequence| sequence.sequence_name())
                .collect::<Vec<_>>()
        );
    }
}
