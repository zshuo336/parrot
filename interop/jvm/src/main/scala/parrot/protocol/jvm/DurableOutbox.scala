// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.sun.jna.{Library, Native, NativeLibrary, NativeLong, Pointer}
import com.sun.jna.ptr.{LongByReference, PointerByReference}
import java.nio.file.Path
import java.util.concurrent.TimeoutException
import java.util.concurrent.locks.ReentrantReadWriteLock

/** Blocking POSIX sender. Each directory has one live owner. */
final class DurableOutbox private (api: DurableOutbox.Api, private var handle: Pointer, supportsTrace: Boolean) extends AutoCloseable {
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
      val size = new NativeLong(payload.length, true)
      val result = CausalTrace.current match {
        case Some(parent) if supportsTrace =>
          val encoded = parent.encode
          api.pl_outbox_submit_traced_v1(sender, id, key, payload, size,
            encoded, new NativeLong(encoded.length, true), sequence)
        case _ => api.pl_outbox_submit(sender, id, key, payload, size, sequence)
      }
      check("submit", result)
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
    def pl_outbox_submit_traced_v1(sender: Pointer, id: Array[Byte], key: Array[Byte], payload: Array[Byte],
                                  size: NativeLong, parent: Array[Byte], parentSize: NativeLong, sequence: LongByReference): Int
    def pl_outbox_wait(sender: Pointer, sequence: Long, timeoutMillis: Int): Int
    def pl_outbox_status(sender: Pointer, accepted: LongByReference, acknowledged: LongByReference): Int
    def pl_outbox_close(sender: Pointer): Int
  }

  private def check(operation: String, code: Int): Unit = code match {
    case 0 => ()
    case -3 => throw new TimeoutException("outbox commit receipt deadline elapsed")
    case other => throw new Failure(operation, other)
  }

  private[jvm] def terminated(value: String): Array[Byte] = {
    require(value != null && value.nonEmpty && !value.contains('\u0000'), "invalid identifier or path")
    val bytes = WireFrame.utf8Bytes(value)
    java.util.Arrays.copyOf(bytes, bytes.length + 1)
  }

  def open(library: Path, directory: Path, source: String, peer: String, actorPath: String,
           session: String, tlsDir: Path): DurableOutbox = {
    val file = library.toRealPath().toString
    val api = Native.load(file, classOf[Api])
    val supportsTrace = try { NativeLibrary.getInstance(file).getFunction("pl_outbox_submit_traced_v1"); true }
                        catch { case _: UnsatisfiedLinkError => false }
    val out = new PointerByReference
    check("open", api.pl_outbox_open(terminated(directory.toString), terminated(source), terminated(peer),
      terminated(actorPath), terminated(session), terminated(tlsDir.toString), out))
    new DurableOutbox(api, out.getValue, supportsTrace)
  }
}
