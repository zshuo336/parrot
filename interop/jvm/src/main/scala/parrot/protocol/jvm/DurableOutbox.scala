// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.sun.jna.{Library, Native, NativeLong, Pointer}
import com.sun.jna.ptr.{LongByReference, PointerByReference}
import java.nio.file.Path
import java.util.concurrent.TimeoutException
import java.util.concurrent.locks.ReentrantReadWriteLock

/** Blocking POSIX sender. Each directory has one live owner. */
final class DurableOutbox private (api: DurableOutbox.Api, private var handle: Pointer) extends AutoCloseable {
  import DurableOutbox._

  private val lifecycle = new ReentrantReadWriteLock(true)

  private def use[A](operation: Pointer => A): A = {
    val lock = lifecycle.readLock()
    lock.lock()
    try {
      if (handle == null) throw new Failure("use", -2)
      operation(handle)
    } finally lock.unlock()
  }

  /** Returns the sequence once the submission has been accepted into the local WAL. */
  def submit(requestId: String, typeKey: String, payload: Array[Byte]): Long = {
    require(payload != null && payload.length <= WireFrame.MAX_FRAME_LEN, "invalid outbox payload")
    val id = terminated(requestId)
    val key = terminated(typeKey)
    use { sender =>
      val sequence = new LongByReference
      check("submit", api.pl_outbox_submit(sender, id, key, payload, new NativeLong(payload.length, true), sequence))
      sequence.getValue
    }
  }

  @throws[TimeoutException]
  def waitForCommit(sequence: Long, timeoutMillis: Long): Unit = {
    require(sequence != 0 && timeoutMillis > 0 && timeoutMillis <= 0xffffffffL, "invalid sequence or timeout")
    use(sender => check("wait", api.pl_outbox_wait(sender, sequence, timeoutMillis.toInt)))
  }

  def status(): Status = use { sender =>
    val accepted = new LongByReference
    val acknowledged = new LongByReference
    check("status", api.pl_outbox_status(sender, accepted, acknowledged))
    Status(accepted.getValue, acknowledged.getValue)
  }

  override def close(): Unit = {
    val lock = lifecycle.writeLock()
    lock.lock()
    try {
      val sender = handle
      handle = null
      if (sender != null) check("close", api.pl_outbox_close(sender))
    } finally lock.unlock()
  }
}

object DurableOutbox {
  final case class Status(accepted: Long, acknowledged: Long)
  final class Failure(val operation: String, val code: Int)
      extends RuntimeException(s"outbox $operation failed ($code)")

  private[jvm] trait Api extends Library {
    def pl_outbox_open(directory: Array[Byte], source: Array[Byte], peer: Array[Byte], actorPath: Array[Byte],
                       session: Array[Byte], tlsDir: Array[Byte], out: PointerByReference): Int
    def pl_outbox_submit(sender: Pointer, id: Array[Byte], key: Array[Byte], payload: Array[Byte],
                         size: NativeLong, sequence: LongByReference): Int
    def pl_outbox_wait(sender: Pointer, sequence: Long, timeoutMillis: Int): Int
    def pl_outbox_status(sender: Pointer, accepted: LongByReference, acknowledged: LongByReference): Int
    def pl_outbox_close(sender: Pointer): Int
  }

  private def check(operation: String, code: Int): Unit = code match {
    case 0 => ()
    case -3 => throw new TimeoutException("outbox commit receipt deadline elapsed")
    case other => throw new Failure(operation, other)
  }

  private def terminated(value: String): Array[Byte] = {
    require(value != null && value.nonEmpty && !value.contains('\u0000'), "invalid outbox identifier or path")
    val bytes = WireFrame.utf8Bytes(value)
    java.util.Arrays.copyOf(bytes, bytes.length + 1)
  }

  def open(library: Path, directory: Path, source: String, peer: String, actorPath: String,
           session: String, tlsDir: Path): DurableOutbox = {
    val api = Native.load(library.toRealPath().toString, classOf[Api])
    val out = new PointerByReference
    check("open", api.pl_outbox_open(terminated(directory.toString), terminated(source), terminated(peer),
      terminated(actorPath), terminated(session), terminated(tlsDir.toString), out))
    new DurableOutbox(api, out.getValue)
  }
}
