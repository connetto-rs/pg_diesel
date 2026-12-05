//! Implementation of [`UserDefinedTypeLike`] for [`PgUserDefinedType`].

use sql_traits::{
    errors::{LookupError, ObjectKind},
    traits::{
        DataTypeLike, Enumeration, EnumerationKind, EnumerationMember, Metadata, StructuredField,
        UserDefinedTypeKind, UserDefinedTypeLike,
    },
};

use crate::{
    PgDieselDatabase,
    model_metadata::{PgDataType, PgUserDefinedType},
};

/// The `COMMENT ON TYPE` text is what the database keeps for a type.
impl Metadata for PgUserDefinedType {
    type Meta = Option<String>;
}

impl UserDefinedTypeLike for PgUserDefinedType {
    type DB = PgDieselDatabase;

    fn type_doc<'db>(&self, database: &'db Self::DB) -> Result<Option<&'db str>, LookupError> {
        database
            .user_defined_type_metadata(self)
            .map(Option::as_deref)
            .ok_or_else(|| ObjectKind::Type.not_in_database(PgUserDefinedType::name(self)))
    }

    fn name(&self) -> &str {
        PgUserDefinedType::name(self)
    }

    fn name_is_quoted(&self) -> bool {
        // Catalog names are stored names: folding again would rename them.
        true
    }

    fn schema(&self) -> Option<&str> {
        Some(PgUserDefinedType::schema(self))
    }

    fn schema_is_quoted(&self) -> bool {
        true
    }

    fn kind(&self) -> UserDefinedTypeKind {
        PgUserDefinedType::kind(self)
    }

    fn enumeration(&self) -> Option<Enumeration<impl Iterator<Item = EnumerationMember<'_>>>> {
        self.enum_labels().map(|labels| {
            Enumeration::new(
                EnumerationKind::Enum,
                None,
                labels
                    .iter()
                    .map(|label| EnumerationMember::new(label, None)),
            )
        })
    }

    fn attributes<'db>(
        &'db self,
        database: &'db PgDieselDatabase,
    ) -> Option<impl Iterator<Item = StructuredField<'db, PgDataType>>> {
        self.composite()?.structured_fields(database)
    }
}
