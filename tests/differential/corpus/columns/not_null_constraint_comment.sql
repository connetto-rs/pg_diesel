-- minimum server: 18
-- A comment set with COMMENT ON CONSTRAINT on the NOT NULL constraint of a
-- column, which PostgreSQL 18 records under a name, beside a NOT NULL column
-- whose constraint has none and whose column comment documents the column
-- alone.
CREATE SCHEMA roster;
CREATE TABLE roster.members (
    email text NOT NULL,
    nickname text NOT NULL
);
COMMENT ON CONSTRAINT members_email_not_null ON roster.members IS 'Mail is how they are reached.';
COMMENT ON COLUMN roster.members.nickname IS 'Shown in lists.';
