-- SPDX-License-Identifier: AGPL-3.0-only
-- Install in a dedicated application database after 001_inbox.sql.
-- parrot_credit_logic is a NOLOGIN owner. The host connects as parrot_credit_worker.
BEGIN;
CREATE SCHEMA parrot_business;
CREATE TABLE parrot_business.balance (
    mailbox bigint PRIMARY KEY REFERENCES parrot_inbox.mailbox(id),
    total numeric NOT NULL,
    commits bigint NOT NULL
);
GRANT USAGE ON SCHEMA parrot_inbox, parrot_business TO parrot_credit_logic;
GRANT EXECUTE ON FUNCTION parrot_inbox.admit(bigint,bigint,text,text,text,text,numeric) TO parrot_credit_logic;
GRANT INSERT, SELECT, UPDATE ON parrot_business.balance TO parrot_credit_logic;
CREATE FUNCTION parrot_business.apply_envelope(target bigint, generation bigint,
    receiver_node text, actor_path text, source_node text, session_id text,
    seq numeric, type_key text, payload bytea)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    delta text;
BEGIN
    IF NOT parrot_inbox.admit(target, generation, receiver_node, actor_path, source_node, session_id, seq) THEN
        RETURN false;
    END IF;
    IF type_key IS DISTINCT FROM 'example.credit.v1' OR payload IS NULL
        OR octet_length(payload) NOT BETWEEN 1 AND 20 THEN
        RAISE EXCEPTION 'invalid credit envelope' USING ERRCODE = '22023';
    END IF;
    delta := convert_from(payload, 'UTF8');
    IF delta !~ '^[0-9]+$' THEN
        RAISE EXCEPTION 'invalid credit amount' USING ERRCODE = '22023';
    END IF;
    INSERT INTO parrot_business.balance AS balances VALUES (target, delta::numeric, 1)
        ON CONFLICT (mailbox) DO UPDATE
        SET total = balances.total + EXCLUDED.total, commits = balances.commits + 1;
    RETURN true;
END;
$$;
ALTER FUNCTION parrot_business.apply_envelope(bigint,bigint,text,text,text,text,numeric,text,bytea)
    OWNER TO parrot_credit_logic;
REVOKE ALL ON FUNCTION parrot_business.apply_envelope(bigint,bigint,text,text,text,text,numeric,text,bytea) FROM PUBLIC;
GRANT USAGE ON SCHEMA parrot_business TO parrot_credit_worker;
GRANT EXECUTE ON FUNCTION parrot_business.apply_envelope(bigint,bigint,text,text,text,text,numeric,text,bytea)
    TO parrot_credit_worker;
COMMIT;
