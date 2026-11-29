-- Defaults drawing from several sequences, repeatedly, beside calls and
-- constants that draw from none.
CREATE SEQUENCE t_drawn_a;
CREATE SEQUENCE t_drawn_b;
CREATE TABLE t_drawn (
    repeated int8 DEFAULT nextval('t_drawn_b') + nextval('t_drawn_a') + nextval('t_drawn_b'),
    qualified int8 DEFAULT pg_catalog.nextval('public.t_drawn_a'::regclass),
    current int8 DEFAULT currval('t_drawn_a'),
    reset int8 DEFAULT setval('t_drawn_b', 1),
    constant regclass DEFAULT 't_drawn_a'::regclass,
    late_bound int8 DEFAULT nextval('t_drawn_a'::text),
    computed int8 DEFAULT nextval(to_regclass('t_drawn_a')),
    numbered serial,
    identity int8 GENERATED ALWAYS AS IDENTITY,
    plain int8
);
