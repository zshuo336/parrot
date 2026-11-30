-- SPDX-License-Identifier: AGPL-3.0-only
BEGIN;
CREATE TABLE parrot_shard.host_presence (
    directory_group text COLLATE "C" NOT NULL CHECK (octet_length(directory_group) BETWEEN 1 AND 1011),
    family text COLLATE "C" NOT NULL CHECK (octet_length(family) BETWEEN 1 AND 64),
    host text COLLATE "C" NOT NULL CHECK (octet_length(host) BETWEEN 1 AND 1024),
    pulse uuid NOT NULL,
    PRIMARY KEY (directory_group, family, host)
);
CREATE FUNCTION parrot_shard.heartbeat(g text, f text, n text)
RETURNS void LANGUAGE sql SECURITY DEFINER SET search_path = pg_catalog AS $$
    INSERT INTO parrot_shard.host_presence VALUES (g, f, n, gen_random_uuid())
    ON CONFLICT (directory_group, family, host) DO UPDATE SET pulse = excluded.pulse;
$$;
CREATE FUNCTION parrot_shard.host_pulse(g text, f text, n text)
RETURNS uuid LANGUAGE sql STABLE SECURITY DEFINER SET search_path = pg_catalog AS $$
    SELECT pulse FROM parrot_shard.host_presence WHERE directory_group = g AND family = f AND host = n;
$$;
REVOKE ALL ON parrot_shard.host_presence FROM PUBLIC;
REVOKE ALL ON FUNCTION parrot_shard.heartbeat(text,text,text), parrot_shard.host_pulse(text,text,text) FROM PUBLIC;
COMMIT;
