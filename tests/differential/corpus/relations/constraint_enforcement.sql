-- minimum server: 18
-- Foreign keys and checks written `NOT ENFORCED`, which PostgreSQL 18 never
-- checks rows against and records unvalidated, beside enforced ones.
DROP SCHEMA IF EXISTS app CASCADE;
CREATE SCHEMA app;
CREATE TABLE app.customers (id int PRIMARY KEY);
CREATE TABLE app.orders (
    buyer int REFERENCES app.customers (id) NOT ENFORCED,
    payer int REFERENCES app.customers (id),
    quantity int CONSTRAINT orders_quantity_positive CHECK (quantity > 0) NOT ENFORCED,
    price int CONSTRAINT orders_price_positive CHECK (price > 0)
);
