-- Comments set with COMMENT ON CONSTRAINT on a primary key, a unique key, an
-- exclusion constraint, checks and foreign keys, one replaced and one removed
-- by a later COMMENT ON CONSTRAINT ... IS NULL, beside comments set with
-- COMMENT ON INDEX on the index a unique key builds and on a plain index,
-- which document the index alone, and constraints that have none.
CREATE SCHEMA ledger;
CREATE TABLE ledger.accounts (
    id int PRIMARY KEY,
    email text UNIQUE,
    handle text UNIQUE,
    balance int CHECK (balance >= 0),
    period int4range,
    EXCLUDE USING gist (period WITH &&)
);
CREATE TABLE ledger.transfers (
    source int REFERENCES ledger.accounts,
    target int REFERENCES ledger.accounts,
    amount int CHECK (amount > 0),
    CONSTRAINT transfers_distinct CHECK (source <> target)
);
CREATE INDEX transfers_amount_idx ON ledger.transfers (amount);
COMMENT ON CONSTRAINT accounts_pkey ON ledger.accounts IS 'One row per account.';
COMMENT ON CONSTRAINT accounts_email_key ON ledger.accounts IS 'One account per mail.';
COMMENT ON INDEX ledger.accounts_handle_key IS 'The index behind the handle key.';
COMMENT ON INDEX ledger.transfers_amount_idx IS 'Speeds up amount lookups.';
COMMENT ON CONSTRAINT accounts_balance_check ON ledger.accounts IS 'Never overdrawn.';
COMMENT ON CONSTRAINT accounts_period_excl ON ledger.accounts IS 'No overlapping periods.';
COMMENT ON CONSTRAINT transfers_source_fkey ON ledger.transfers IS 'Money leaves here.';
COMMENT ON CONSTRAINT transfers_target_fkey ON ledger.transfers IS 'Dropped below.';
COMMENT ON CONSTRAINT transfers_target_fkey ON ledger.transfers IS NULL;
COMMENT ON CONSTRAINT transfers_amount_check ON ledger.transfers IS 'First wording.';
COMMENT ON CONSTRAINT transfers_amount_check ON ledger.transfers IS 'Never free.';
