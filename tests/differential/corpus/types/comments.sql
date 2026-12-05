-- Comments set with COMMENT ON TYPE and COMMENT ON DOMAIN, and with COMMENT
-- ON CONSTRAINT ... ON DOMAIN on the checks of a domain, one replaced, one
-- removed by a later IS NULL and one by an empty comment, beside comments
-- that a rename keeps, and types, domains and checks that have none.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;

CREATE TYPE app.mood AS ENUM ('happy', 'sad');
COMMENT ON TYPE app.mood IS 'How one feels.';

CREATE TYPE app.pair AS (a int, b int);
COMMENT ON TYPE app.pair IS 'First wording.';
COMMENT ON TYPE app.pair IS 'Second wording.';

CREATE TYPE app.span AS RANGE (subtype = int4);
COMMENT ON TYPE app.span IS 'Dropped below.';
COMMENT ON TYPE app.span IS NULL;

CREATE TYPE app.before_rename AS ENUM ('a');
COMMENT ON TYPE app.before_rename IS 'Survives the rename.';
ALTER TYPE app.before_rename RENAME TO after_rename;

CREATE TYPE app.bare AS ENUM ('a');

CREATE DOMAIN app.positive AS int
    CONSTRAINT positive_nonzero CHECK (VALUE <> 0)
    CONSTRAINT positive_sign CHECK (VALUE > 0);
COMMENT ON DOMAIN app.positive IS 'A count.';
COMMENT ON CONSTRAINT positive_sign ON DOMAIN app.positive IS 'Above zero.';

CREATE DOMAIN app.emptied AS int CHECK (VALUE > 0);
COMMENT ON DOMAIN app.emptied IS 'Emptied below.';
COMMENT ON DOMAIN app.emptied IS '';
COMMENT ON CONSTRAINT emptied_check ON DOMAIN app.emptied IS 'Emptied below.';
COMMENT ON CONSTRAINT emptied_check ON DOMAIN app.emptied IS '';

CREATE DOMAIN app.typed AS text;
COMMENT ON TYPE app.typed IS 'Set through COMMENT ON TYPE.';

CREATE DOMAIN app.before_domain_rename AS int CONSTRAINT kept CHECK (VALUE > 0);
COMMENT ON DOMAIN app.before_domain_rename IS 'Survives the rename.';
COMMENT ON CONSTRAINT kept ON DOMAIN app.before_domain_rename IS 'Survives the rename too.';
ALTER TYPE app.before_domain_rename RENAME TO after_domain_rename;

CREATE DOMAIN app.bare_domain AS int CHECK (VALUE > 0);
