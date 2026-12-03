// SPDX-License-Identifier: AGPL-3.0-only
import { DurableMessage, validateIdentity, MAX_FRAME_LEN } from "./wire.js";

export interface DurableInbox {
  readonly receiver: string;
  readonly path: string;
  /** Return only after the business state and its sequence are durably committed. */
  commit(message: DurableMessage): void | Promise<void>;
}

export interface SqliteInboxOptions {
  filename: string;
  receiver: string;
  path: string;
  initialState: Uint8Array;
  /** Pure synchronous transition. Only the returned bytes participate in the transaction. */
  transition(state: Uint8Array, message: DurableMessage): Uint8Array;
  maxStreams?: number;
  maxStateBytes?: number;
}

type Value = string | Uint8Array | number;
interface Database {
  exec(sql: string): void;
  prepare(sql: string): {
    get(...args: Value[]): Record<string, Value> | undefined;
    run(...args: Value[]): unknown;
  };
  close(): void;
}

/** One actor per database file. Multiple connections serialize through SQLite's writer lock. */
export class SqliteInbox implements DurableInbox {
  readonly receiver: string;
  readonly path: string;
  private constructor(private db: Database, options: SqliteInboxOptions,
                      private maxStreams: number, private maxStateBytes: number) {
    this.receiver = options.receiver;
    this.path = options.path;
    this.transition = options.transition;
  }
  private readonly transition: SqliteInboxOptions["transition"];
  static async open(options: SqliteInboxOptions): Promise<SqliteInbox> {
    const {filename, receiver, path, initialState, transition} = options;
    validateIdentity(receiver, true);
    validateIdentity(path, true);
    if (!filename || filename === ":memory:" || filename.startsWith("file:") || !path.startsWith("/") ||
        /[\p{White_Space}\p{Cc}/@?#]/u.test(receiver) ||
        new TextEncoder().encode(receiver).length > 1024 || new TextEncoder().encode(path).length > 4096 ||
        typeof transition !== "function") throw new Error("invalid SQLite inbox configuration");
    const maxStreams = options.maxStreams ?? 4096;
    const maxStateBytes = options.maxStateBytes ?? MAX_FRAME_LEN;
    if (![maxStreams, maxStateBytes].every(value => Number.isSafeInteger(value) && value > 0) ||
        !(initialState instanceof Uint8Array) || initialState.length > maxStateBytes)
      throw new Error("invalid SQLite inbox limits or initial state");
    const module = "node:sqlite";
    const {DatabaseSync} = await import(module) as {DatabaseSync: new(filename: string) => Database};
    const db = new DatabaseSync(filename);
    try {
      db.exec("PRAGMA busy_timeout=0; PRAGMA synchronous=FULL; PRAGMA fullfsync=ON");
      const journal = db.prepare("PRAGMA journal_mode").get()?.journal_mode;
      if (journal !== "delete" && journal !== "wal") throw new Error("unsupported inbox journal mode");
      db.exec("BEGIN IMMEDIATE");
      db.exec("CREATE TABLE IF NOT EXISTS parrot_inbox_v1(id INTEGER PRIMARY KEY CHECK(id=1), receiver TEXT NOT NULL, path TEXT NOT NULL, state BLOB NOT NULL); " +
              "CREATE TABLE IF NOT EXISTS parrot_stream_v1(source TEXT NOT NULL, session TEXT NOT NULL, seq TEXT NOT NULL, PRIMARY KEY(source,session)) WITHOUT ROWID");
      db.prepare("INSERT OR IGNORE INTO parrot_inbox_v1 VALUES(1,?,?,?)").run(receiver, path, initialState);
      const row = db.prepare("SELECT receiver,path,length(state) AS bytes FROM parrot_inbox_v1 WHERE id=1").get();
      if (row?.receiver !== receiver || row.path !== path || Number(row.bytes) > maxStateBytes)
        throw new Error("stored SQLite inbox binding or state exceeds configuration");
      if (Number(db.prepare("SELECT count(*) AS n FROM parrot_stream_v1").get()?.n) > maxStreams)
        throw new Error("stored SQLite inbox exceeds stream limit");
      db.exec("COMMIT");
      return new SqliteInbox(db, {...options}, maxStreams, maxStateBytes);
    } catch (error) { db.close(); throw error; }
  }
  snapshot(): Uint8Array {
    const state = this.db.prepare("SELECT state FROM parrot_inbox_v1 WHERE id=1").get()?.state;
    if (!(state instanceof Uint8Array) || state.length > this.maxStateBytes) throw new Error("invalid inbox state");
    return state;
  }
  commit(message: DurableMessage): void {
    const {source, session, sequence} = message;
    if (message.receiver !== this.receiver || message.path !== this.path ||
        typeof sequence !== "bigint" || sequence < 1n || sequence > 0xffffffffffffffffn)
      throw new Error("invalid inbox target or sequence");
    this.db.exec("BEGIN IMMEDIATE");
    try {
      const row = this.db.prepare("SELECT seq FROM parrot_stream_v1 WHERE source=? AND session=?").get(source, session);
      const through = row ? BigInt(String(row.seq)) : 0n;
      if (sequence > through) {
        if (sequence !== through + 1n) throw new Error("durable sequence gap");
        if (!row && Number(this.db.prepare("SELECT count(*) AS n FROM parrot_stream_v1").get()?.n) >= this.maxStreams)
          throw new Error("durable stream limit reached");
        const next = this.transition(this.snapshot(), message);
        if (!(next instanceof Uint8Array) || next.length > this.maxStateBytes) throw new Error("invalid next inbox state");
        this.db.prepare("UPDATE parrot_inbox_v1 SET state=? WHERE id=1").run(next);
        this.db.prepare("INSERT INTO parrot_stream_v1 VALUES(?,?,?) ON CONFLICT(source,session) DO UPDATE SET seq=excluded.seq")
          .run(source, session, sequence.toString());
      }
      this.db.exec("COMMIT");
    } catch (error) { this.db.exec("ROLLBACK"); throw error; }
  }
  close(): void { this.db.close(); }
}
