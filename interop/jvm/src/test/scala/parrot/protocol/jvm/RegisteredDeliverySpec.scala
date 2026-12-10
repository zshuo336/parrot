// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.netty.channel.{ChannelHandlerContext, ChannelOutboundHandlerAdapter, ChannelPromise}
import io.netty.channel.embedded.EmbeddedChannel
import java.util.concurrent.{CompletableFuture, ExecutionException, TimeUnit, TimeoutException}
import org.scalatest.funsuite.AnyFunSuite

class RegisteredDeliverySpec extends AnyFunSuite {
  import WireFrame.{ErrCode, Frame, FrameType}
  private def sender(channel: EmbeddedChannel, count: Int): RegisteredDelivery = {
    channel.attr(WireFrame.PeerFrameLimit).set(1024L)
    new RegisteredDelivery(channel, GatewayAskLimits(connectionRequests = count))
  }
  private def rejected(f: CompletableFuture[_], code: Int): Unit = {
    val error = intercept[ExecutionException](f.get(2, TimeUnit.SECONDS)).getCause
    assert(error.isInstanceOf[DeliveryException] && error.asInstanceOf[DeliveryException].code == code)
  }

  test("unnegotiated sends, reversed receipts and pending calls at disconnect") {
    val channel = new EmbeddedChannel()
    try {
      val client = sender(channel, 2)
      def send() = client.send("/one", "bin:m", Array[Byte](7), 5000)
      rejected(send(), ErrCode.ConnectionLost)
      assert(channel.readOutbound[AnyRef]() == null)
      client.activate()
      val first = send()
      val second = send()
      val id1 = channel.readOutbound[Frame]().correlationId
      val id2 = channel.readOutbound[Frame]().correlationId
      assert(id1 != id2)
      client.receive(Frame(1, FrameType.REPLY, 0, id2, 0, 8, "", WireFrame.CompletionKey, Array.emptyByteArray))
      second.get(2, TimeUnit.SECONDS)
      assert(!first.isDone)
      client.receive(Frame(1, FrameType.REPLY_ERR, 0, id1, 0, 8, "", "", WireFrame.encodeErrPayload(ErrCode.Forbidden, "denied")))
      rejected(first, ErrCode.Forbidden)
      val remaining = Vector(send(), send())
      channel.close().sync()
      remaining.foreach(rejected(_, ErrCode.ConnectionLost))
      rejected(send(), ErrCode.ConnectionLost)
    } finally channel.finishAndReleaseAll()
  }

  test("a cancelled request still owns its queued write until transport completion") {
    var queuedWrite: ChannelPromise = null
    var sent: Frame = null
    val channel = new EmbeddedChannel(new ChannelOutboundHandlerAdapter {
      override def write(ctx: ChannelHandlerContext, message: Any, promise: ChannelPromise): Unit = {
        sent = message.asInstanceOf[Frame]
        queuedWrite = promise
      }
    })
    try {
      val client = sender(channel, 1)
      client.activate()
      val bytes = Array[Byte](7)
      val first = client.send("/one", "bin:m", bytes, 5000)
      bytes(0) = 42
      assert(sent.payload.toVector == Vector[Byte](7))
      assert(first.cancel(false))
      rejected(client.send("/one", "bin:m", bytes, 5000), ErrCode.Overloaded)
      queuedWrite.setSuccess()
      val next = client.send("/one", "bin:m", bytes, 5000)
      assert(!next.isDone && sent.payload.toVector == Vector[Byte](42))
      queuedWrite.setSuccess()
    } finally channel.finishAndReleaseAll()
  }

  test("complete wire bytes stay reserved after flush and are reusable after each terminal outcome") {
    val channel = new EmbeddedChannel()
    try {
      channel.attr(WireFrame.PeerFrameLimit).set(1024L)
      channel.attr(WireFrame.TraceContextNegotiated).set(true)
      // Prefix 4, fixed header 28, UTF-8 path 4, key 5, trace 25, payload 1.
      val client = new RegisteredDelivery(channel, GatewayAskLimits(connectionRequests = 3), 67L)
      client.activate()
      val parent = CausalTrace.Parent("11" * 16, "22" * 8)
      def send(size: Int = 1, timeout: Long = 5000) = CausalTrace.withParent(Some(parent)) {
        client.send("/单", "bin:m", new Array[Byte](size), timeout)
      }
      def receipt(id: Long) =
        Frame(1, FrameType.REPLY, 0, id, 0, 8, "", WireFrame.CompletionKey, Array.emptyByteArray)
      rejected(send(2), ErrCode.Overloaded)
      assert(channel.readOutbound[Frame]() == null)
      val first = send()
      val id = channel.readOutbound[Frame]().correlationId
      rejected(send(), ErrCode.Overloaded)
      assert(channel.readOutbound[Frame]() == null)
      client.receive(receipt(id))
      first.get(2, TimeUnit.SECONDS)
      val failed = send()
      val failedId = channel.readOutbound[Frame]().correlationId
      client.receive(Frame(1, FrameType.REPLY_ERR, 0, failedId, 0, 8, "", "",
        WireFrame.encodeErrPayload(ErrCode.Forbidden, "denied")))
      rejected(failed, ErrCode.Forbidden)
      val cancelled = send()
      val cancelledId = channel.readOutbound[Frame]().correlationId
      assert(cancelled.cancel(false))
      val timed = send(timeout = 100)
      val timedId = channel.readOutbound[Frame]().correlationId
      assert(intercept[ExecutionException](timed.get(2, TimeUnit.SECONDS)).getCause.isInstanceOf[TimeoutException])
      val pending = send()
      assert(channel.readOutbound[Frame]() != null)
      client.receive(receipt(cancelledId))
      client.receive(receipt(timedId))
      rejected(send(), ErrCode.Overloaded)
      channel.close().sync()
      rejected(pending, ErrCode.ConnectionLost)
    } finally channel.finishAndReleaseAll()
  }

  test("a TELL does not accept a business reply and an ASK does not accept a completion receipt") {
    val channel = new EmbeddedChannel()
    try {
      val client = sender(channel, 2)
      client.activate()
      val tell = client.send("/tell", "in.tell", Array[Byte](1), 5000)
      val tellId = channel.readOutbound[Frame]().correlationId
      client.receive(Frame(1, FrameType.REPLY, 0, tellId, 0, 8, "/reply", "out.value", Array[Byte](2)))
      rejected(tell, ErrCode.ProtocolViolation)

      val ask = client.ask("/ask", "in.ask", Array[Byte](3), 5000, None)
      val askId = channel.readOutbound[Frame]().correlationId
      client.receive(Frame(1, FrameType.REPLY, 0, askId, 0, 8, "/reply",
        WireFrame.CompletionKey, Array.emptyByteArray))
      rejected(ask, ErrCode.ProtocolViolation)
    } finally channel.finishAndReleaseAll()
  }
}
