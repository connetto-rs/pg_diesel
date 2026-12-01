-- Foreign keys added `NOT VALID`, one left unvalidated, one validated
-- afterwards, beside one checked on arrival.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;
CREATE TABLE app.parents (
    id text,
    label text,
    PRIMARY KEY (id, label)
);
CREATE TABLE app.children (
    parent_id text NOT NULL,
    label text NOT NULL,
    checked_id text,
    checked_label text,
    later_id text,
    later_label text,
    CONSTRAINT children_checked FOREIGN KEY (checked_id, checked_label)
        REFERENCES app.parents (id, label)
);
ALTER TABLE app.children
    ADD CONSTRAINT children_unchecked FOREIGN KEY (parent_id, label)
    REFERENCES app.parents (id, label) NOT VALID;
ALTER TABLE app.children
    ADD CONSTRAINT children_later FOREIGN KEY (later_id, later_label)
    REFERENCES app.parents (id, label) NOT VALID;
ALTER TABLE app.children VALIDATE CONSTRAINT children_later;
