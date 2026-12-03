// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.netty.channel.{ChannelHandlerContext, ChannelOutboundHandlerAdapter, ChannelPromise}
import io.netty.channel.embedded.EmbeddedChannel
import java.util.concurrent.{CompletableFuture, ExecutionException, TimeUnit}
import org.scalatest.funsuite.AnyFunSuite

class RegisteredDeliverySpec extends AnyFunSuite {
  import WireFrame.{ErrCode, Frame, FrameType}
  private def sender(channel: EmbeddedChannel, count: Int): RegisteredDelivery = {
    channel.attr(WireFrame.PeerFrameLimit).set(1024L)
    new RegisteredDelivery(channel, GatewayAskLimits(connectionRequests = count))
  }
  private def rejected(f: CompletableFuture[Void], code: Int): Unit = {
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
}
