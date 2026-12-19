//! The type statement text writes, in a cast or a declaration, built from the
//! catalog a read keeps as a column's declared type is built.

use sql_traits::structs::TargetName;
use sqlparser::ast::{ArrayElemTypeDef, DataType, ObjectName, TimezoneInfo, TypeModifier};

use crate::{
    PgDieselDatabase,
    model_metadata::{PgDataType, vector_kind},
};

use super::{FIRST_NORMAL_OBJECT_ID, ServerVersion};

/// Returns the type `written` names in `database` along `search_path`, or a
/// type known by its written name alone when the catalog holds none.
pub(super) fn written_data_type<S: AsRef<str>>(
    database: &PgDieselDatabase,
    written: &DataType,
    search_path: &[(S, bool)],
) -> PgDataType {
    resolve(database, written, search_path)
        .unwrap_or_else(|| PgDataType::name_only(written.to_string()))
}

/// The type `written` names, or `None` when the catalog holds none.
fn resolve<S: AsRef<str>>(
    database: &PgDieselDatabase,
    written: &DataType,
    search_path: &[(S, bool)],
) -> Option<PgDataType> {
    let catalog = database.ingestion().as_deref()?;
    let (element, dimensions) = array_layers(written)?;
    let element_type = catalog
        .cache
        .pg_type(element_oid(catalog, element, search_path)?)?;
    let typmod = written_typmod(element, element_type.oid, &element_type.typname);
    let pg_type = if dimensions == 0 {
        element_type
    } else {
        catalog.cache.pg_type(element_type.typarray)?
    };
    let data_type = PgDataType::from_type(
        pg_type,
        typmod.unwrap_or(-1),
        &catalog.cache,
        i32::try_from(dimensions).ok()?,
    )?;
    Some(match typmod {
        Some(_) => data_type,
        None => data_type.with_unknown_typmod(),
    })
}

/// The element an array declaration holds and the bracket pairs it writes,
/// `written` itself with none for any other type, or `None` for an array
/// written without its element.
fn array_layers(mut written: &DataType) -> Option<(&DataType, u32)> {
    let mut dimensions = 0;
    while let DataType::Array(definition) = written {
        written = match definition {
            ArrayElemTypeDef::AngleBracket(element)
            | ArrayElemTypeDef::SquareBracket(element, _)
            | ArrayElemTypeDef::Parenthesis(element)
            | ArrayElemTypeDef::ParenthesisNotNull(element)
            | ArrayElemTypeDef::Qualified(element, _) => element,
            ArrayElemTypeDef::None => return None,
        };
        dimensions += 1;
    }
    Some((written, dimensions))
}

/// The OID of the type `element` names along `search_path`.
fn element_oid<S: AsRef<str>>(
    catalog: &super::PgCatalogMetadata,
    element: &DataType,
    search_path: &[(S, bool)],
) -> Option<u32> {
    if let DataType::Custom(name, _) = element {
        return catalog.types.oid_on_path(&target_name(name)?, search_path);
    }
    let builtin = sqlparser_expr_eval::builtin_type(element)?;
    if names_system_type(element, catalog.server) {
        return Some(builtin.oid());
    }
    catalog
        .types
        .oid_on_path(&TargetName::new(builtin.catalog_name(), true), search_path)
}

/// The name a custom type node writes, with its schema when qualified.
fn target_name(name: &ObjectName) -> Option<TargetName<'_>> {
    match name.0.as_slice() {
        [type_name] => {
            let type_name = type_name.as_ident()?;
            Some(TargetName::new(
                type_name.value.as_str(),
                type_name.quote_style.is_some(),
            ))
        }
        [schema, type_name] => {
            let (schema, type_name) = (schema.as_ident()?, type_name.as_ident()?);
            Some(
                TargetName::new(type_name.value.as_str(), type_name.quote_style.is_some())
                    .with_schema(schema.value.as_str(), schema.quote_style.is_some()),
            )
        }
        _ => None,
    }
}

/// Whether `element` is spelled with one of the SQL keywords `PostgreSQL`'s
/// grammar turns into a `pg_catalog` type whatever the search path says on
/// `server`, `JSON` among them from `PostgreSQL` 17.
fn names_system_type(element: &DataType, server: Option<ServerVersion>) -> bool {
    match element {
        DataType::Time(_, zone) | DataType::Timestamp(_, zone) => *zone != TimezoneInfo::Tz,
        DataType::Int(_)
        | DataType::Integer(_)
        | DataType::SmallInt(_)
        | DataType::BigInt(_)
        | DataType::Real
        | DataType::Float(_)
        | DataType::DoublePrecision
        | DataType::Decimal(_)
        | DataType::Dec(_)
        | DataType::Numeric(_)
        | DataType::Boolean
        | DataType::Bit(_)
        | DataType::BitVarying(_)
        | DataType::Char(_)
        | DataType::Character(_)
        | DataType::CharVarying(_)
        | DataType::CharacterVarying(_)
        | DataType::Varchar(_)
        | DataType::NationalCharacter(_)
        | DataType::NationalChar(_)
        | DataType::Nchar(_)
        | DataType::NationalCharacterVarying(_)
        | DataType::NationalCharVarying(_)
        | DataType::NcharVarying(_)
        | DataType::Interval { .. } => true,
        DataType::JSON => server.is_some_and(|server| server.major() >= 17),
        _ => false,
    }
}

/// The `typmod` the modifiers written on `element` give the type `oid` and
/// `typname` name, `-1` for none, or `None` when only the type's `typmodin`
/// on the server could work it out.
fn written_typmod(element: &DataType, oid: u32, typname: &str) -> Option<i32> {
    let builtin = sqlparser_expr_eval::builtin_type(element);
    if oid < FIRST_NORMAL_OBJECT_ID
        && let Some(builtin) = builtin
    {
        return Some(builtin.typmod());
    }
    let modifiers = match element {
        DataType::Custom(_, modifiers) => modifiers.as_slice(),
        _ => &[],
    };
    match modifiers {
        [] if builtin.is_none_or(|builtin| builtin.typmod() == -1) => Some(-1),
        [TypeModifier::Number(dimensions, false)] if vector_kind(typname).is_some() => {
            dimensions.parse().ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

    use super::*;

    /// The node `PostgreSQL` statement text writes as `sql`.
    fn written(sql: &str) -> DataType {
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql(sql)
            .and_then(|mut parser| parser.parse_data_type())
            .expect("a PostgreSQL type")
    }

    /// The `typmod` the modifiers written in `sql` give the built-in `typname`
    /// stored under `oid`.
    fn builtin_typmod(sql: &str, oid: u32, typname: &str) -> Option<i32> {
        written_typmod(&written(sql), oid, typname)
    }

    #[test]
    fn built_in_modifiers_become_the_catalog_typmod() {
        assert_eq!(
            builtin_typmod("numeric(5, 2)", 1700, "numeric"),
            Some(327_686)
        );
        assert_eq!(builtin_typmod("numeric", 1700, "numeric"), Some(-1));
        assert_eq!(builtin_typmod("varchar(10)", 1043, "varchar"), Some(14));
        assert_eq!(builtin_typmod("character", 1042, "bpchar"), Some(5));
        assert_eq!(builtin_typmod("bpchar", 1042, "bpchar"), Some(-1));
        assert_eq!(builtin_typmod("bit", 1560, "bit"), Some(1));
        assert_eq!(builtin_typmod("timestamp(3)", 1114, "timestamp"), Some(3));
        assert_eq!(
            builtin_typmod("interval day to second(3)", 1186, "interval"),
            Some(470_286_339)
        );
    }

    #[test]
    fn a_built_in_the_model_does_not_know_keeps_bare_and_loses_written_modifiers() {
        assert_eq!(builtin_typmod("pg_lsn", 3220, "pg_lsn"), Some(-1));
        assert_eq!(builtin_typmod("pg_lsn(3)", 3220, "pg_lsn"), None);
    }

    #[test]
    fn a_pgvector_dimension_becomes_the_typmod() {
        let user = FIRST_NORMAL_OBJECT_ID + 1;
        assert_eq!(builtin_typmod("vector(3)", user, "vector"), Some(3));
        assert_eq!(builtin_typmod("halfvec(16)", user, "halfvec"), Some(16));
        assert_eq!(builtin_typmod("sparsevec", user, "sparsevec"), Some(-1));
        assert_eq!(builtin_typmod("vector(3, 4)", user, "vector"), None);
        assert_eq!(builtin_typmod("vector('a')", user, "vector"), None);
    }

    #[test]
    fn other_types_know_no_written_modifier() {
        let user = FIRST_NORMAL_OBJECT_ID + 1;
        assert_eq!(
            builtin_typmod("geography(POINT, 4326)", user, "geography"),
            None
        );
        assert_eq!(builtin_typmod("app.score", user, "score"), Some(-1));
        // A user type shadowing a built-in name reads its modifiers its own way.
        assert_eq!(builtin_typmod("timestamptz(3)", user, "timestamptz"), None);
        assert_eq!(builtin_typmod("timestamptz", user, "timestamptz"), Some(-1));
    }

    #[test]
    fn keywords_name_catalog_types_and_names_follow_the_path() {
        let server = Some(ServerVersion::from_server_version_num(180_000));
        for keyword in [
            "integer",
            "numeric(5)",
            "character varying(3)",
            "char",
            "bit varying",
            "timestamp with time zone",
            "time",
            "interval",
            "boolean",
            "double precision",
            "json",
        ] {
            assert!(names_system_type(&written(keyword), server), "{keyword}");
        }
        for name in [
            "int4",
            "text",
            "timestamptz",
            "varbit",
            "bool",
            "float8",
            "uuid",
            "jsonb",
            "score",
        ] {
            assert!(!names_system_type(&written(name), server), "{name}");
        }
        let before_json_keyword = Some(ServerVersion::from_server_version_num(160_000));
        assert!(!names_system_type(&written("json"), before_json_keyword));
        assert!(names_system_type(&written("integer"), before_json_keyword));
    }

    #[test]
    fn array_layers_count_every_bracket_pair() {
        let nested = written("varchar(3)[][]");
        let (element, dimensions) = array_layers(&nested).expect("an element");
        assert_eq!((element, dimensions), (&written("varchar(3)"), 2));
        let scalar = written("text");
        assert_eq!(array_layers(&scalar), Some((&scalar, 0)));
        assert_eq!(array_layers(&DataType::Array(ArrayElemTypeDef::None)), None);
    }
}
