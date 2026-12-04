// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.sun.jna.{Native, NativeLibrary, NativeLong, Pointer, StringArray}
import io.opentelemetry.api.trace.Tracer
import com.sun.jna.ptr.{LongByReference, NativeLongByReference, PointerByReference, ShortByReference}
import java.nio.charset.StandardCharsets.UTF_8
import java.nio.file.Path
import java.util.concurrent.ConcurrentHashMap

/** Blocking POSIX transactional receiver. Close when the actor is retired. */
final class DurableInbox private (api: InboxNative, private var handle: Pointer, val port: Int,
                                  maxStateBytes: Int, callback: InboxNative.Transition) extends AutoCloseable {
  import DurableInbox._
  private val access = new Object
  private val closing = new Object

  def snapshot(): Snapshot = access.synchronized {
    if (handle == null) throw new Failure("snapshot", -2)
    val buffer = new Array[Byte](maxStateBytes)
    val size = new NativeLongByReference
    val revision = new LongByReference
    check("snapshot", api.pl_inbox_snapshot(handle, buffer, new NativeLong(buffer.length), size, revision))
    Snapshot(java.util.Arrays.copyOf(buffer, Math.toIntExact(size.getValue.longValue())), revision.getValue)
  }

  override def close(): Unit = {
    if (inTransition.get() != null) throw new IllegalStateException("cannot close an inbox from a transition")
    closing.synchronized {
      val receiver = access.synchronized {
        val old = handle
        handle = null
        old
      }
      if (receiver != null) {
        // Native close joins the worker. Allow its last callback to leave snapshot().
        val rc = api.pl_inbox_close(receiver)
        live.remove(callback)
        check("close", rc)
      }
    }
  }
}

object DurableInbox {
  final case class Message(source: String, session: String, typeKey: String, payload: Array[Byte], sequence: Long)
  final case class Snapshot(state: Array[Byte], revision: Long)
  final class Failure(val operation: String, val code: Int)
      extends RuntimeException(s"inbox $operation failed ($code)")

  // The native worker still owns a raw function pointer if a client drops its handle.
  private val live = ConcurrentHashMap.newKeySet[InboxNative.Transition]()
  private val inTransition = new ThreadLocal[java.lang.Boolean]
  private def check(operation: String, rc: Int): Unit = if (rc != 0) throw new Failure(operation, rc)

  def open(library: Path, directory: Path, node: String, bind: String, actorPath: String, tlsDir: Path,
           allowedPeers: Seq[String], initial: Array[Byte], maxStateBytes: Int = 1024 * 1024)
          (transition: (Array[Byte], Message) => Array[Byte]): DurableInbox =
    openImpl(library, directory, node, bind, actorPath, tlsDir, allowedPeers, initial, maxStateBytes, None)(transition)

  /** Records the JVM transition callback; durable state and ACK settle outside that callback. */
  def openTraced(library: Path, directory: Path, node: String, bind: String, actorPath: String, tlsDir: Path,
                 allowedPeers: Seq[String], initial: Array[Byte], tracer: Tracer, maxStateBytes: Int = 1024 * 1024)
                (transition: (Array[Byte], Message) => Array[Byte]): DurableInbox = {
    require(tracer != null, "null inbox tracer")
    openImpl(library, directory, node, bind, actorPath, tlsDir, allowedPeers, initial, maxStateBytes, Some(tracer))(transition)
  }

  private def openImpl(library: Path, directory: Path, node: String, bind: String, actorPath: String, tlsDir: Path,
                       allowedPeers: Seq[String], initial: Array[Byte], maxStateBytes: Int, tracer: Option[Tracer])
                      (transition: (Array[Byte], Message) => Array[Byte]): DurableInbox = {
    require(maxStateBytes >= 1 && maxStateBytes <= 1024 * 1024, "invalid state limit")
    require(initial != null && initial.length <= maxStateBytes && transition != null, "invalid initial state or transition")
    require(allowedPeers != null && allowedPeers.nonEmpty && allowedPeers.size <= 4096, "invalid grants")
    val peers = allowedPeers.toArray
    peers.foreach(DurableOutbox.terminated)
    val grants = new StringArray(peers, UTF_8.name())
    val file = library.toRealPath().toString
    val api = Native.load(file, classOf[InboxNative])
    val hasTrace = try {
      NativeLibrary.getInstance(file).getFunction("pl_inbox_transition_trace_v1")
      true
    } catch { case _: UnsatisfiedLinkError if tracer.isEmpty => false }
    val callback: InboxNative.Transition = (state, m, update, _) => {
      try {
        inTransition.set(true)
        val message = Message(new String(m.source.copy(), UTF_8), new String(m.session.copy(), UTF_8),
          new String(m.typeKey.copy(), UTF_8), m.payload.copy(), m.sequence)
        val identity = if (hasTrace) {
          val bytes = new Array[Byte](32)
          check("transition trace", api.pl_inbox_transition_trace_v1(update, bytes))
          if (bytes.forall(_ == 0)) None else {
            val hex = java.util.HexFormat.of()
            Some((CausalTrace.Parent(hex.formatHex(bytes, 0, 16), hex.formatHex(bytes, 16, 24)),
              hex.formatHex(bytes, 24, 32)))
          }
        } else None
        CausalTrace.inboxTransition(identity, tracer, actorPath) {
          val next = transition(state.copy(), message)
          if (next == null || next.length > maxStateBytes) -1
          else api.pl_inbox_set_state(update, InboxNative.Bytes.view(next))
        }
      } catch {
        // No JVM throwable may unwind through the C worker.
        case _: Throwable => -1
      } finally inTransition.remove()
    }
    val out = new PointerByReference
    val port = new ShortByReference
    import DurableOutbox.terminated
    live.add(callback)
    try {
      check("open", api.pl_inbox_open(terminated(directory.toString), terminated(node), terminated(bind),
        terminated(actorPath), terminated(tlsDir.toString), grants, new NativeLong(peers.length),
        InboxNative.Bytes.view(initial), new NativeLong(maxStateBytes), callback, null, out, port))
      new DurableInbox(api, out.getValue, port.getValue & 0xffff, maxStateBytes, callback)
    } finally {
      if (out.getValue == null) live.remove(callback)
    }
  }
}
