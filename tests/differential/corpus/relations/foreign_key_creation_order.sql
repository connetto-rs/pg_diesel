-- Foreign keys created in another order than the names of their tables, one
-- written in the constraint list between two written on columns, and keys
-- created again by a type change of the column on either side.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;
CREATE TABLE app.items (id int PRIMARY KEY, code int UNIQUE);
CREATE TABLE app.zebra (id int PRIMARY KEY, item int REFERENCES app.items);
CREATE TABLE app.mixed (
    first int CONSTRAINT mixed_z REFERENCES app.items,
    second int,
    CONSTRAINT mixed_a FOREIGN KEY (second) REFERENCES app.items,
    third int CONSTRAINT mixed_m REFERENCES app.items (code)
);
CREATE TABLE app.apple (id int PRIMARY KEY, item int REFERENCES app.items);
CREATE TABLE app.retyped (item int REFERENCES app.items);
CREATE TABLE app.last (item int REFERENCES app.items);
ALTER TABLE app.zebra ADD CONSTRAINT zebra_again FOREIGN KEY (id) REFERENCES app.items;
ALTER TABLE app.retyped ALTER COLUMN item TYPE bigint;
ALTER TABLE app.items ALTER COLUMN code TYPE bigint;
ALTER TABLE app.mixed RENAME CONSTRAINT mixed_z TO mixed_b;
