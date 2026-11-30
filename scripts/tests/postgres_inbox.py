# SPDX-License-Identifier: AGPL-3.0-only
"""Exercise the inbox schema using separate psql sessions in a disposable PostgreSQL 17."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import time
import uuid


SCHEMA = Path(__file__).resolve().parents[2] / "deploy/postgres-inbox/001_inbox.sql"
FIXTURE = """
CREATE ROLE app_logic;
CREATE ROLE inbox_worker;
GRANT USAGE ON SCHEMA parrot_inbox TO app_logic;
GRANT EXECUTE ON FUNCTION parrot_inbox.admit(bigint,bigint,text,text,text,text,numeric) TO app_logic;
INSERT INTO parrot_inbox.mailbox (receiver, path)
VALUES (convert_to('warehouse.test','UTF8'), convert_to('/orders','UTF8'));
CREATE TABLE public.counter (id integer PRIMARY KEY, total bigint NOT NULL CHECK (total >= 0));
INSERT INTO public.counter VALUES (1, 0);
GRANT SELECT,UPDATE ON public.counter TO app_logic;
CREATE FUNCTION public.apply_delta(owner_epoch bigint, seq numeric, delta bigint)
RETURNS boolean LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog, pg_temp AS $$
BEGIN
    IF parrot_inbox.admit(1, owner_epoch, 'warehouse.test', '/orders', 'sender.test', 'batch', seq) THEN
        UPDATE public.counter SET total = total + delta WHERE id = 1;
        RETURN true;
    END IF;
    RETURN false;
END;
$$;
ALTER FUNCTION public.apply_delta(bigint,numeric,bigint) OWNER TO app_logic;
REVOKE ALL ON FUNCTION public.apply_delta(bigint,numeric,bigint) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.apply_delta(bigint,numeric,bigint) TO inbox_worker;
"""


def run():
    name = "parrot-pg-inbox-" + uuid.uuid4().hex[:12]
    image = os.environ.get("PARROT_POSTGRES_IMAGE", "postgres:17")
    evidence = {}

    def command(*args):
        return subprocess.check_output(["docker", *args], text=True, timeout=90).strip()

    def client(session):
        return ["docker", "exec", "-i", "-e", "PGAPPNAME="+session, name, "psql", "-XqAt",
                "-v", "ON_ERROR_STOP=1", "-v", "VERBOSITY=verbose", "-U", "postgres"]

    def sql(query, *, error=None):
        result = subprocess.run(client("observer"), input=query, capture_output=True, text=True, timeout=20)
        if error:
            assert result.returncode != 0 and f"ERROR:  {error}:" in result.stderr, result
            return error
        result.check_returncode()
        return result.stdout.strip()

    def wait_for(check):
        deadline = time.monotonic() + 45
        while time.monotonic() < deadline:
            if check():
                return
            time.sleep(0.1)
        raise TimeoutError("PostgreSQL did not reach the expected state")

    def ready():
        # During initdb the image starts a transient postmaster. PID 1 is the final one.
        return subprocess.run(["docker","exec",name,"sh","-c",
                               "test \"$(cat /proc/1/comm)\" = postgres && pg_isready -U postgres"],
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=10).returncode == 0

    def state():
        row = sql("SELECT total, epoch, through FROM counter, parrot_inbox.mailbox, parrot_inbox.stream "
                  "WHERE session='batch';")
        return [int(n) for n in row.split("|")]

    def contested(first, second, expected, *, promote=False):
        with subprocess.Popen(client("first"), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.PIPE, text=True) as owner:
            try:
                owner.stdin.write("BEGIN; SET ROLE inbox_worker; "+first+";\n")
                owner.stdin.flush()
                wait_for(lambda: sql("SELECT count(*) FROM pg_stat_activity WHERE application_name='first' "
                                     "AND state='idle in transaction' AND query LIKE '%apply_delta%';") == "1")
                with subprocess.Popen(client("second"), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE, text=True) as waiter:
                    try:
                        role = "" if promote else "SET ROLE inbox_worker; "
                        waiter.stdin.write(role+second+";\n")
                        waiter.stdin.flush()
                        wait_for(lambda: sql("SELECT count(*) FROM pg_stat_activity a, pg_stat_activity b "
                                             "WHERE a.application_name='first' AND b.application_name='second' "
                                             "AND a.pid=ANY(pg_blocking_pids(b.pid));") == "1")
                        value, err = owner.communicate("COMMIT;\n", timeout=10)
                        assert owner.returncode == 0 and value.strip() == "t", (value, err)
                        value, err = waiter.communicate(timeout=10)
                        assert waiter.returncode == 0 and value.strip() == expected, (value, err)
                        return dict(observed_blocker=True, second_result=value.strip(), state=state())
                    finally:
                        if waiter.poll() is None:
                            waiter.kill()
            finally:
                if owner.poll() is None:
                    owner.kill()

    # Use a private Unix socket in an isolated container and its own anonymous data volume.
    command("run","--detach","--pull=never","--network","none","--name",name,
            "-e","POSTGRES_HOST_AUTH_METHOD=trust",image,"postgres","-c","listen_addresses=")
    try:
        wait_for(ready)
        evidence["server_version"] = sql("SHOW server_version;")
        assert int(sql("SHOW server_version_num;")) // 10000 == 17
        assert sql("SHOW fsync; SHOW synchronous_commit; SHOW server_encoding;") == "on\non\nUTF8"
        evidence["image"] = command("inspect","-f","{{.Image}}",name)
        evidence["schema_sha256"] = hashlib.sha256(SCHEMA.read_bytes()).hexdigest()
        sql(SCHEMA.read_text())
        sql(FIXTURE)
        evidence["duplicate"] = contested("SELECT apply_delta(1,1,7)", "SELECT apply_delta(1,1,7)", "f")
        assert state() == [7,1,1]
        evidence["rollback"] = sql("SET ROLE inbox_worker; SELECT apply_delta(1,2,-100);", error="23514")
        assert state() == [7,1,1]
        evidence["gap"] = sql("SET ROLE inbox_worker; SELECT apply_delta(1,3,10);", error="22023")
        evidence["promotion"] = contested("SELECT apply_delta(1,2,10)", "SELECT parrot_inbox.promote(1,1)", "2", promote=True)
        assert state() == [17,2,2]
        evidence["stale_write"] = sql("SET ROLE inbox_worker; SELECT apply_delta(1,3,99);", error="55000")
        evidence["stale_duplicate"] = sql("SET ROLE inbox_worker; SELECT apply_delta(1,1,7);", error="55000")
        evidence["stale_promotion"] = sql("SELECT parrot_inbox.promote(1,1);", error="55000")
        evidence["worker_promotion"] = sql("SET ROLE inbox_worker; SELECT parrot_inbox.promote(1,2);", error="42501")
        evidence["bare_admission"] = sql("SET ROLE inbox_worker; SELECT parrot_inbox.admit(1,2,'warehouse.test',"
                                         "'/orders','sender.test','batch',3);", error="42501")
        evidence["direct_business_write"] = sql("SET ROLE inbox_worker; UPDATE public.counter SET total=99;", error="42501")
        evidence["wrong_path"] = sql("SET ROLE app_logic; SELECT parrot_inbox.admit(1,2,'warehouse.test',"
                                     "'/elsewhere','sender.test','batch',3);", error="55000")
        boundary = "SELECT parrot_inbox.admit(1,2,'warehouse.test','/orders','sender.test','boundary',"
        sql("INSERT INTO parrot_inbox.stream VALUES (1,'sender.test','boundary',18446744073709551614);")
        assert sql(boundary+"18446744073709551615);") == "t"
        assert sql(boundary+"18446744073709551615);") == "f"
        evidence["sequence_overflow"] = sql(boundary+"18446744073709551616);", error="22023")
        evidence["fractional_sequence"] = sql(boundary+"1.5);", error="22023")
        assert sql("SET ROLE inbox_worker; SELECT apply_delta(2,3,5);") == "t"
        command("kill","--signal=KILL",name)
        command("start",name)
        wait_for(ready)
        assert sql("SET ROLE inbox_worker; SELECT apply_delta(2,3,5);") == "f"
        evidence["post_restart"] = state()
        assert evidence["post_restart"] == [22,2,3]
        return evidence
    finally:
        command("rm","-fv",name)


if __name__ == "__main__":
    print(json.dumps(run(), indent=2))
