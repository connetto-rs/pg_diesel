-- Comments set with COMMENT ON SEQUENCE, one replaced, one removed by a later
-- IS NULL and one by an empty comment, beside a comment that a move to
-- another schema keeps, the sequences a serial and an identity column create,
-- one of them commented, and a sequence that has none.
DROP SCHEMA IF EXISTS app CASCADE;
DROP SCHEMA IF EXISTS archive CASCADE;
CREATE SCHEMA app;
CREATE SCHEMA archive;

CREATE SEQUENCE app.tickets;
COMMENT ON SEQUENCE app.tickets IS 'Ticket numbers.';

CREATE SEQUENCE app.reworded;
COMMENT ON SEQUENCE app.reworded IS 'First wording.';
COMMENT ON SEQUENCE app.reworded IS 'Second wording.';

CREATE SEQUENCE app.nulled;
COMMENT ON SEQUENCE app.nulled IS 'Dropped below.';
COMMENT ON SEQUENCE app.nulled IS NULL;

CREATE SEQUENCE app.emptied;
COMMENT ON SEQUENCE app.emptied IS 'Emptied below.';
COMMENT ON SEQUENCE app.emptied IS '';

CREATE SEQUENCE app.moved;
COMMENT ON SEQUENCE app.moved IS 'Survives the move.';
ALTER TABLE app.moved SET SCHEMA archive;

CREATE TABLE app.orders (
    line_no serial,
    order_id bigint GENERATED ALWAYS AS IDENTITY
);
COMMENT ON SEQUENCE app.orders_order_id_seq IS 'Order identities.';

CREATE SEQUENCE app.bare;
