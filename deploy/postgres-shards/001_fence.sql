-- SPDX-License-Identifier: AGPL-3.0-only
BEGIN;
CREATE SCHEMA parrot_shard;
CREATE TABLE parrot_shard.authority (
    directory_group text COLLATE "C" NOT NULL CHECK (octet_length(directory_group) BETWEEN 1 AND 1011),
    resource text COLLATE "C" NOT NULL CHECK (octet_length(resource) BETWEEN 1 AND 512),
    generation numeric NOT NULL CHECK (generation = trunc(generation) AND generation BETWEEN 1 AND 18446744073709551615),
    holder text COLLATE "C" NOT NULL CHECK (octet_length(holder) BETWEEN 1 AND 1024),
    ticket uuid,
    PRIMARY KEY (directory_group, resource)
);

-- A NULL proposal retires this generation. A delayed activation at the same
-- generation cannot resurrect it, even if retirement was the first arrival.
CREATE FUNCTION parrot_shard.install(g text, r text, epoch numeric, node text, proposed uuid)
RETURNS uuid LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
DECLARE result uuid;
BEGIN
    IF current_setting('fsync') <> 'on' THEN
        RAISE EXCEPTION 'shard fencing requires durable storage';
    END IF;
    INSERT INTO parrot_shard.authority AS a VALUES (g, r, epoch, node, proposed)
    ON CONFLICT (directory_group, resource) DO UPDATE
        SET generation = excluded.generation, holder = excluded.holder,
            ticket = CASE WHEN proposed IS NULL OR a.generation < epoch THEN proposed ELSE a.ticket END
        WHERE a.generation < epoch OR (a.generation = epoch AND a.holder = node)
    RETURNING ticket INTO result;
    IF proposed IS NOT NULL AND result IS NULL THEN
        RAISE EXCEPTION 'superseded shard generation' USING ERRCODE = '55000';
    END IF;
    RETURN result;
END;
$$;

-- Hold this row through the business commit. A new epoch waits for earlier
-- authorized transactions; a transaction arriving later sees the new ticket.
CREATE FUNCTION parrot_shard.require_current(g text, r text, presented uuid)
RETURNS void LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    PERFORM 1 FROM parrot_shard.authority
        WHERE directory_group = g AND resource = r AND ticket = presented FOR SHARE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'stale shard effect' USING ERRCODE = '55000';
    END IF;
END;
$$;
REVOKE ALL ON SCHEMA parrot_shard FROM PUBLIC;
REVOKE ALL ON ALL TABLES IN SCHEMA parrot_shard FROM PUBLIC;
REVOKE ALL ON ALL FUNCTIONS IN SCHEMA parrot_shard FROM PUBLIC;
COMMIT;
