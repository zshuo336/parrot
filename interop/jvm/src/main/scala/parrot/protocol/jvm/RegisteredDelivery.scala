// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.netty.channel.{Channel, ChannelFuture}
import java.util.concurrent.{CompletableFuture, TimeUnit}
import scala.collection.mutable
import scala.util.control.NonFatal

final class DeliveryException(val code: Int, detail: String) extends RuntimeException(detail)

/** The payload of one outbound ASK reply on a registered Parrot connection. */
final class OutboundReply(val typeKey: String, val payload: Array[Byte])

/** Callback IDs and queued writes belong to exactly one registered socket. */
private[jvm] final class RegisteredDelivery(channel: Channel, limits: GatewayAskLimits,
                                             receiptByteLimit: Long = Long.MaxValue) {
  import WireFrame.{ErrCode, Frame, FrameType}

  private final class Pending(val future: CompletableFuture[OutboundReply], val weight: Long,
                              val expectsReply: Boolean)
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

  /** TELL with a delivery completion receipt. */
  def send(path: String, key: String, payload: Array[Byte], timeoutMillis: Long): CompletableFuture[Void] =
    completionView(request(FrameType.TELL, path, key, payload, timeoutMillis, CausalTrace.current))

  /** TELL with an explicitly captured causal parent. */
  def tell(path: String, key: String, payload: Array[Byte], timeoutMillis: Long,
           traceParent: Option[CausalTrace.Parent]): CompletableFuture[Void] =
    completionView(request(FrameType.TELL, path, key, payload, timeoutMillis, traceParent))

  /** ASK whose completion is the remote REPLY payload. */
  def ask(path: String, key: String, payload: Array[Byte], timeoutMillis: Long,
          traceParent: Option[CausalTrace.Parent]): CompletableFuture[OutboundReply] =
    request(FrameType.ASK, path, key, payload, timeoutMillis, traceParent)

  /** A TELL caller owns the returned future; cancellation must also release
    * the underlying request and its correlation. */
  private def completionView(source: CompletableFuture[OutboundReply]): CompletableFuture[Void] = {
    val result = new CompletableFuture[Void]()
    source.whenComplete { (_, error) =>
      if (error == null) result.complete(null)
      else result.completeExceptionally(error)
    }
    result.whenComplete { (_, _) =>
      if (result.isCancelled) source.cancel(false)
    }
    result
  }

  private def request(kind: Byte, path: String, key: String, payload: Array[Byte], timeoutMillis: Long,
                      capturedParent: Option[CausalTrace.Parent]): CompletableFuture[OutboundReply] = {
    require(path != null && path.nonEmpty && key != null && key.nonEmpty && payload != null, "missing delivery data")
    require(timeoutMillis > 0, "delivery timeout must be positive")
    val asking = kind == FrameType.ASK
    val framed = if (asking) WireFrame.withReplyToPrefix("/reply", payload) else payload
    require(path.length.toLong + key.length + framed.length <= WireFrame.MAX_FRAME_LEN, "delivery too large")
    val parent = if (channel.attr(WireFrame.TraceContextNegotiated).get() == java.lang.Boolean.TRUE)
      capturedParent else None
    val body = WireFrame.BODY_FIXED_OVERHEAD.toLong + WireFrame.utf8Bytes(path).length +
      WireFrame.utf8Bytes(key).length + framed.length + parent.fold(0)(_ => 25)
    // Netty owns a frame until its write promise completes. A cancelled future
    // does not free that memory early, so writes have their own byte ledger.
    val weight = body + 4
    val result = new CompletableFuture[OutboundReply]()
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
      pending.update(lastId, new Pending(result, weight, asking))
      receiptBytes += weight
      writes += 1
      writeBytes += weight
      lastId
    }
    result.whenComplete { (_: OutboundReply, _: Throwable) => synchronized { releaseReceipt(cid); () } }
    result.orTimeout(timeoutMillis, TimeUnit.MILLISECONDS)
    def writeFinished(): Unit = synchronized { writes -= 1; writeBytes -= weight }
    try {
      val bytes = parent.fold(framed.clone())(p => p.encode ++ framed)
      val flags = (if (asking) 0 else WireFrame.FLAG_TELL_ACK) | parent.fold(0)(_ => WireFrame.FLAG_TRACE_CONTEXT)
      val frame = Frame(1, kind, flags, cid, 0, 8, path, key, bytes)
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
      "invalid reply or completion receipt")
    val error = if (frame.frameType == FrameType.REPLY_ERR) {
      val (code, detail) = WireFrame.decodeErrPayload(frame.payload)
      Some(new DeliveryException(code, detail))
    } else None
    val call = synchronized {
      require(frame.correlationId <= lastId, "unknown delivery correlation")
      releaseReceipt(frame.correlationId)
    }
    call.foreach { p =>
      val invalid = error match {
        case Some(_) => None
        case None if p.expectsReply &&
            (frame.typeKey.isEmpty || frame.typeKey == WireFrame.CompletionKey) =>
          Some("ASK correlation requires a business reply")
        case None if !p.expectsReply &&
            (frame.typeKey != WireFrame.CompletionKey || frame.payloadLength != 0) =>
          Some("TELL completion has a business reply payload")
        case None => None
      }
      invalid match {
        case Some(detail) => p.future.completeExceptionally(
          new DeliveryException(ErrCode.ProtocolViolation, detail))
        case None => error match {
          case Some(value) => p.future.completeExceptionally(value)
          case None => p.future.complete(new OutboundReply(frame.typeKey, frame.payload))
        }
      }
    }
  }
}
