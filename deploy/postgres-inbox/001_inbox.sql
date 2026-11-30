-- SPDX-License-Identifier: AGPL-3.0-only
-- Install once, in a database using UTF8. Call admit inside the business transaction.
BEGIN;
CREATE SCHEMA parrot_inbox;

CREATE TABLE parrot_inbox.mailbox (
    id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    receiver bytea NOT NULL CHECK (octet_length(receiver) BETWEEN 1 AND 1024),
    path bytea NOT NULL CHECK (octet_length(path) BETWEEN 1 AND 4096),
    epoch bigint NOT NULL DEFAULT 1 CHECK (epoch > 0)
);
-- Fixed-width uniqueness keys also accommodate incompressible 4 KiB paths.
CREATE UNIQUE INDEX mailbox_address ON parrot_inbox.mailbox (sha256(receiver), sha256(path));

CREATE TABLE parrot_inbox.stream (
    mailbox bigint NOT NULL REFERENCES parrot_inbox.mailbox(id),
    source text COLLATE "C" NOT NULL CHECK (octet_length(source) BETWEEN 1 AND 1024),
    session text COLLATE "C" NOT NULL CHECK (octet_length(session) BETWEEN 1 AND 1024),
    through numeric NOT NULL CHECK (through = trunc(through) AND through BETWEEN 0 AND 18446744073709551615),
    PRIMARY KEY (mailbox, source, session)
);

-- Compare-and-swap: a retry using a stale expected generation cannot promote itself.
CREATE FUNCTION parrot_inbox.promote(target bigint, expected_epoch bigint)
RETURNS bigint LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    new_epoch bigint;
BEGIN
    UPDATE parrot_inbox.mailbox SET epoch = epoch + 1
        WHERE id = target AND epoch = expected_epoch RETURNING epoch INTO new_epoch;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'unknown mailbox or stale epoch' USING ERRCODE = '55000';
    END IF;
    RETURN new_epoch;
END;
$$;

-- TRUE: execute the business write. FALSE: already committed. Send a receipt
-- only after COMMIT succeeds. On an uncertain commit, retry the same envelope.
CREATE FUNCTION parrot_inbox.admit(target bigint, expected_epoch bigint,
    receiver_node text, actor_path text, source_node text, session_id text, seq numeric)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
DECLARE
    previous numeric;
BEGIN
    IF seq IS NULL OR seq <> trunc(seq) OR seq NOT BETWEEN 1 AND 18446744073709551615
        OR source_node IS NULL OR octet_length(source_node) NOT BETWEEN 1 AND 1024
        OR session_id IS NULL OR octet_length(session_id) NOT BETWEEN 1 AND 1024 THEN
        RAISE EXCEPTION 'invalid stream identity or sequence' USING ERRCODE = '22023';
    END IF;
    -- Hold this lock until the caller's transaction ends. A promotion cannot
    -- finish while the outgoing owner still has an uncommitted business write.
    PERFORM 1 FROM parrot_inbox.mailbox
        WHERE id = target AND epoch = expected_epoch
          AND receiver = convert_to(receiver_node, 'UTF8') AND path = convert_to(actor_path, 'UTF8')
        FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'mailbox binding or epoch mismatch' USING ERRCODE = '55000';
    END IF;
    INSERT INTO parrot_inbox.stream VALUES (target, source_node, session_id, 0)
        ON CONFLICT DO NOTHING;
    SELECT through INTO STRICT previous FROM parrot_inbox.stream
        WHERE mailbox = target AND source = source_node AND session = session_id FOR UPDATE;
    IF seq <= previous THEN
        RETURN false;
    END IF;
    IF seq <> previous + 1 THEN
        RAISE EXCEPTION 'sequence gap: expected %, received %', previous + 1, seq USING ERRCODE = '22023';
    END IF;
    UPDATE parrot_inbox.stream SET through = seq
        WHERE mailbox = target AND source = source_node AND session = session_id;
    RETURN true;
END;
$$;
REVOKE ALL ON FUNCTION parrot_inbox.admit(bigint, bigint, text, text, text, text, numeric) FROM PUBLIC;
REVOKE ALL ON FUNCTION parrot_inbox.promote(bigint, bigint) FROM PUBLIC;
COMMIT;
