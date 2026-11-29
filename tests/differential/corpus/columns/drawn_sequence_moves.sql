-- Defaults stay bound to the sequences they draw from after the sequence
-- moves to another schema, even once a new sequence takes its old name, and
-- after the schema holding the sequence is renamed.
CREATE SCHEMA t_drawn_old;
CREATE SCHEMA t_drawn_moved;
CREATE SEQUENCE t_drawn_movable;
CREATE SEQUENCE t_drawn_old.s;
CREATE TABLE t_drawn_rebound (
    moved int8 DEFAULT nextval('t_drawn_movable'),
    schema_renamed int8 DEFAULT nextval('t_drawn_old.s')
);
ALTER TABLE t_drawn_movable SET SCHEMA t_drawn_moved;
CREATE SEQUENCE t_drawn_movable;
ALTER SCHEMA t_drawn_old RENAME TO t_drawn_new;
