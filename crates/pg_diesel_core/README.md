# `pg_diesel_core`

The shared catalog reader for [`pg_diesel`](https://github.com/connetto-rs/pg_diesel) loads `DatabaseLike` metadata across supported `PostgreSQL` versions. Catalog provenance follows system object identities, and stored checks, domain expressions, defaults and generated columns retain their bound operation identities. Depend on `pg_diesel` for the version-specific catalogs.
