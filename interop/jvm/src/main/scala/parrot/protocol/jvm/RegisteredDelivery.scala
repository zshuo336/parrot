// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.netty.channel.{Channel, ChannelFuture}
import java.util.concurrent.{CompletableFuture, TimeUnit}
import scala.collection.mutable
import scala.util.control.NonFatal

final class DeliveryException(val code: Int, detail: String) extends RuntimeException(detail)

/** Callback IDs and queued writes belong to exactly one registered socket. */
private[jvm] final class RegisteredDelivery(channel: Channel, limits: GatewayAskLimits,
                                             receiptByteLimit: Long = Long.MaxValue) {
  import WireFrame.{ErrCode, Frame, FrameType}

  private final class Pending(val future: CompletableFuture[Void], val weight: Long)
  private val pending = mutable.LongMap.empty[Pending]
  private var receiptBytes = 0L
  private def releaseReceipt(id: Long): Option[Pending] = {
    val call = pending.remove(id)
    call.foreach(p => receiptBytes -= p.weight)
    call
  }
  private var lastId = 0L
  private var writes = 0
  private var writeBytes = 0L
  @volatile private var negotiated = false
  def activate(): Unit = { negotiated = true }
  def ready: Boolean = negotiated && !WireConnection.isTerminal(channel)

  channel.closeFuture().addListener { (_: ChannelFuture) =>
    val abandoned = synchronized {
      negotiated = false
      val calls = pending.valuesIterator.map(_.future).toVector
      pending.clear()
      receiptBytes = 0
      calls
    }
    abandoned.foreach(_.completeExceptionally(new DeliveryException(ErrCode.ConnectionLost, "registered connection closed")))
  }

  def send(path: String, key: String, payload: Array[Byte], timeoutMillis: Long): CompletableFuture[Void] = {
    require(path != null && path.nonEmpty && key != null && key.nonEmpty && payload != null, "missing delivery data")
    require(timeoutMillis > 0, "delivery timeout must be positive")
    require(path.length.toLong + key.length + payload.length <= WireFrame.MAX_FRAME_LEN, "delivery too large")
    val parent = if (channel.attr(WireFrame.TraceContextNegotiated).get() == java.lang.Boolean.TRUE)
      CausalTrace.current else None
    val body = WireFrame.BODY_FIXED_OVERHEAD.toLong + WireFrame.utf8Bytes(path).length +
      WireFrame.utf8Bytes(key).length + payload.length + parent.fold(0)(_ => 25)
    val weight = body + 4
    val result = new CompletableFuture[Void]()
    val cid = synchronized {
      if (!ready) return CompletableFuture.failedFuture(new DeliveryException(ErrCode.ConnectionLost, "registration not ready"))
      require(body <= channel.attr(WireFrame.PeerFrameLimit).get().longValue(), "delivery exceeds negotiated limit")
      // get() may observe a terminal future just before its cleanup callback runs.
      if (pending.size >= limits.connectionRequests || weight > receiptByteLimit - receiptBytes)
        pending.iterator.collect { case (id, p) if p.future.isDone => id }.toVector.foreach(releaseReceipt)
      if (weight > receiptByteLimit - receiptBytes)
        return CompletableFuture.failedFuture(new DeliveryException(ErrCode.Overloaded, "pending delivery byte limit"))
      if (pending.size >= limits.connectionRequests || writes >= limits.connectionRequests ||
          weight > limits.connectionBytes - writeBytes)
        return CompletableFuture.failedFuture(new DeliveryException(ErrCode.Overloaded, "outbound delivery capacity exhausted"))
      require(lastId < Long.MaxValue, "delivery correlation IDs exhausted")
      lastId += 1
      pending.update(lastId, new Pending(result, weight))
      receiptBytes += weight
      writes += 1
      writeBytes += weight
      lastId
    }
    result.whenComplete { (_: Void, _: Throwable) => synchronized { releaseReceipt(cid); () } }
    result.orTimeout(timeoutMillis, TimeUnit.MILLISECONDS)
    def writeFinished(): Unit = synchronized { writes -= 1; writeBytes -= weight }
    try {
      val bytes = parent.fold(payload.clone())(p => p.encode ++ payload)
      val flags = WireFrame.FLAG_TELL_ACK | parent.fold(0)(_ => WireFrame.FLAG_TRACE_CONTEXT)
      val frame = Frame(1, FrameType.TELL, flags, cid, 0, 8, path, key, bytes)
      channel.writeAndFlush(frame).addListener { (write: ChannelFuture) =>
        writeFinished()
        if (!write.isSuccess) result.completeExceptionally(write.cause())
        ()
      }
    } catch { case NonFatal(error) => writeFinished(); result.completeExceptionally(error) }
    result
  }

  def receive(frame: Frame): Unit = {
    require(ready && frame.correlationId > 0 && frame.sequence == 0 && frame.flags == 0,
      "invalid completion receipt")
    val error = if (frame.frameType == FrameType.REPLY_ERR) {
      val (code, detail) = WireFrame.decodeErrPayload(frame.payload)
      Some(new DeliveryException(code, detail))
    } else {
      require(frame.typeKey == WireFrame.CompletionKey && frame.payloadLength == 0, "invalid completion reply")
      None
    }
    val call = synchronized {
      require(frame.correlationId <= lastId, "unknown delivery correlation")
      releaseReceipt(frame.correlationId)
    }
    call.foreach { p => error.fold(p.future.complete(null))(p.future.completeExceptionally) }
  }
}
