//! Implementation of [`UserDefinedTypeLike`] for [`PgUserDefinedType`].

use sql_traits::{
    errors::{LookupError, ObjectKind},
    traits::{
        DataTypeLike, Enumeration, EnumerationKind, EnumerationMember, Metadata, StructuredField,
        UserDefinedTypeKind, UserDefinedTypeLike,
    },
};

use super::extension_like::owning_extension;
use crate::{
    PgDieselDatabase,
    model_metadata::{PgDataType, PgExtensionEntry, PgUserDefinedType, UserDefinedTypeMetadata},
};

impl Metadata for PgUserDefinedType {
    type Meta = UserDefinedTypeMetadata;
}

/// Returns the metadata `database` holds for `user_defined_type`.
fn metadata<'db>(
    user_defined_type: &PgUserDefinedType,
    database: &'db PgDieselDatabase,
) -> Result<&'db UserDefinedTypeMetadata, LookupError> {
    database
        .user_defined_type_metadata(user_defined_type)
        .ok_or_else(|| ObjectKind::Type.not_in_database(user_defined_type.name()))
}

impl UserDefinedTypeLike for PgUserDefinedType {
    type DB = PgDieselDatabase;

    fn type_doc<'db>(&self, database: &'db Self::DB) -> Result<Option<&'db str>, LookupError> {
        Ok(metadata(self, database)?.description())
    }

    fn extension<'db>(
        &self,
        database: &'db Self::DB,
    ) -> Result<Option<&'db PgExtensionEntry>, LookupError> {
        owning_extension(metadata(self, database)?.extension(), database)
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
