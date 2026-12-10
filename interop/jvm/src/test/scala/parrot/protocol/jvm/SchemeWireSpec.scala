package parrot.protocol.jvm

import akka.actor.typed.ActorSystem
import akka.actor.typed.scaladsl.Behaviors
import java.io.DataInputStream
import java.net.{ServerSocket, Socket}
import java.nio.{ByteBuffer, ByteOrder}
import java.util.concurrent.{CompletableFuture, TimeUnit}
import org.scalatest.funsuite.AnyFunSuite
import parrot.lang.scheme.akka.{SchemeMessage, TraceParent}
import scala.concurrent.Await
import scala.concurrent.duration._

/** Uses the real Netty transport and a hand-written Wire peer. The peer validates
  * what Scheme actually sends and answers with genuine completion frames.
  */
final class SchemeWireSpec extends AnyFunSuite {
  private class Session {
    val system = ActorSystem[Any](Behaviors.empty, "scheme-wire")
    val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
    val transport = new ParrotTransportExtension(system, bridge, "jvm", None,
      GatewayAskLimits(), traceContext = true)
    private val hub = new ServerSocket(0, 5, java.net.InetAddress.getLoopbackAddress)
    hub.setSoTimeout(5000)
    transport.registerTo("127.0.0.1", hub.getLocalPort)
    private val socket = hub.accept()
    socket.setSoTimeout(5000)
    private val input = new DataInputStream(socket.getInputStream)

    private def send(frame: WireFrame.Frame): Unit = {
      socket.getOutputStream.write(frame.encode())
      socket.getOutputStream.flush()
    }

    def read(): WireFrame.Frame = {
      val prefix = new Array[Byte](4)
      input.readFully(prefix)
      val size = ByteBuffer.wrap(prefix).order(ByteOrder.LITTLE_ENDIAN).getInt
      assert(size >= WireFrame.BODY_FIXED_OVERHEAD && size <= WireFrame.MAX_FRAME_LEN)
      val body = new Array[Byte](size)
      input.readFully(body)
      WireFrame.decode(prefix ++ body).get._1
    }

    assert(read().frameType == WireFrame.FrameType.HANDSHAKE)
    send(WireFrame.Frame(1, WireFrame.FrameType.HANDSHAKE_ACK, 0, 0, 0, 8, "", "",
      WireFrame.handshakeAckBody("hub", WireFrame.CAPS_BIN_ONLY | WireFrame.CAPS_TELL_COMPLETION |
        WireFrame.CAPS_TRACE_CONTEXT)))
    assert(eventually(transport.deliveryReady))

    def reply(cid: Long, path: String, key: String, payload: Array[Byte]): Unit =
      send(WireFrame.Frame(1, WireFrame.FrameType.REPLY, 0, cid, 0, 8, path, key, payload))

    def replyError(cid: Long, path: String, code: Int, detail: String): Unit =
      send(WireFrame.Frame(1, WireFrame.FrameType.REPLY_ERR, 0, cid, 0, 8, path, "",
        WireFrame.encodeErrPayload(code, detail)))

    def close(): Unit = {
      socket.close()
      hub.close()
      transport.shutdown().get(10, TimeUnit.SECONDS)
      system.terminate()
      Await.result(system.whenTerminated, 10.seconds)
    }
  }

  private def eventually(condition: => Boolean, waitFor: FiniteDuration = 5.seconds): Boolean = {
    val deadline = System.nanoTime() + waitFor.toNanos
    while (!condition && System.nanoTime() < deadline) Thread.sleep(2)
    condition
  }

  private def session(run: Session => Unit): Unit = {
    val value = new Session
    try run(value) finally value.close()
  }

  test("remote ASK preserves the reply correlation, payload and trace parent") {
    session { peer =>
      val port = new ParrotSchemePort(peer.system, peer.bridge, Some(peer.transport), "jvm")
      try {
        val parent = new TraceParent("11" * 16, "22" * 8)
        val pending = port.ask("parrot://other/jvm/user/echo",
          new SchemeMessage("in.echo", Array[Byte](1, 2, 3)), java.time.Duration.ofSeconds(4),
          java.util.Optional.of(parent)).toCompletableFuture
        val request = peer.read()
        assert(request.frameType == WireFrame.FrameType.ASK)
        assert(request.path == "/jvm/user/echo" && request.typeKey == "in.echo")
        assert((request.flags & WireFrame.FLAG_TRACE_CONTEXT) != 0)
        assert(CausalTrace.Parent.split(request.payload)._1 == CausalTrace.Parent(parent.traceId, parent.spanId))
        val (replyTo, payload) = WireFrame.splitReplyTo(CausalTrace.Parent.split(request.payload)._2).get
        assert(replyTo == "/reply" && payload.toVector == Vector[Byte](1, 2, 3))
        peer.reply(request.correlationId, replyTo, "out.echo", Array[Byte](9, 8))
        val answer = pending.get(5, TimeUnit.SECONDS)
        assert(answer.typeKey == "out.echo" && answer.payload.toVector == Vector[Byte](9, 8))
      } finally port.close()
    }
  }

  test("remote TELL requests a completion receipt and surfaces REPLY_ERR") {
    session { peer =>
      val port = new ParrotSchemePort(peer.system, peer.bridge, Some(peer.transport), "jvm")
      try {
        val tell = port.tell("parrot://other/jvm/user/sink",
          new SchemeMessage("in.tell", Array[Byte](7)), java.util.Optional.empty()).toCompletableFuture
        val request = peer.read()
        assert(request.frameType == WireFrame.FrameType.TELL, request.toString)
        assert((request.flags & WireFrame.FLAG_TELL_ACK) != 0, "TELL must ask for a receipt")
        assert(request.typeKey == "in.tell" && request.payload.toVector == Vector[Byte](7))
        assert(!tell.isDone, "a TELL receipt must come from the peer")
        peer.reply(request.correlationId, "/reply", WireFrame.CompletionKey, Array.emptyByteArray)
        tell.get(5, TimeUnit.SECONDS)

        val rejected = port.ask("parrot://other/jvm/user/echo",
          new SchemeMessage("in.echo", Array[Byte](1)), java.time.Duration.ofSeconds(4),
          java.util.Optional.empty()).toCompletableFuture
        val refused = peer.read()
        peer.replyError(refused.correlationId, "/reply", WireFrame.ErrCode.ActorNotFound, "missing")
        val failure = intercept[java.util.concurrent.ExecutionException] { rejected.get(5, TimeUnit.SECONDS) }
        assert(failure.getCause.isInstanceOf[DeliveryException])
        assert(failure.getCause.asInstanceOf[DeliveryException].code == WireFrame.ErrCode.ActorNotFound)
      } finally port.close()
    }
  }

  test("remote deliver waits for its own completion and keeps a clean terminal outcome") {
    session { peer =>
      val port = new ParrotSchemePort(peer.system, peer.bridge, Some(peer.transport), "jvm")
      try {
        val delivered = port.deliver("parrot://other/jvm/user/sink",
          new SchemeMessage("in.deliver", Array[Byte](5)), java.time.Duration.ofSeconds(4),
          java.util.Optional.empty()).toCompletableFuture
        val request = peer.read()
        assert(request.frameType == WireFrame.FrameType.TELL)
        assert((request.flags & WireFrame.FLAG_TELL_ACK) != 0)
        assert(!delivered.isDone)
        peer.replyError(request.correlationId, "/reply", WireFrame.ErrCode.Overloaded, "busy")
        val failure = intercept[java.util.concurrent.ExecutionException] { delivered.get(5, TimeUnit.SECONDS) }
        assert(failure.getCause.asInstanceOf[DeliveryException].code == WireFrame.ErrCode.Overloaded)
        assert(delivered.isCompletedExceptionally)
      } finally port.close()
    }
  }

  test("the Scheme port recovers remote ASK after the peer connection is replaced") {
    val system = ActorSystem[Any](Behaviors.empty, "scheme-wire-reconnect")
    val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
    val transport = new ParrotTransportExtension(system, bridge, "jvm", None,
      GatewayAskLimits(), traceContext = true)
    val hub = new ServerSocket(0, 5, java.net.InetAddress.getLoopbackAddress)
    hub.setSoTimeout(10000)
    def read(input: DataInputStream): WireFrame.Frame = {
      val prefix = new Array[Byte](4)
      input.readFully(prefix)
      val size = ByteBuffer.wrap(prefix).order(ByteOrder.LITTLE_ENDIAN).getInt
      val body = new Array[Byte](size)
      input.readFully(body)
      WireFrame.decode(prefix ++ body).get._1
    }
    def accept(): (Socket, DataInputStream, java.io.OutputStream) = {
      val socket = hub.accept()
      socket.setSoTimeout(10000)
      val input = new DataInputStream(socket.getInputStream)
      assert(read(input).frameType == WireFrame.FrameType.HANDSHAKE)
      val ack = WireFrame.handshakeAckBody("hub", WireFrame.CAPS_BIN_ONLY |
        WireFrame.CAPS_TELL_COMPLETION | WireFrame.CAPS_TRACE_CONTEXT)
      socket.getOutputStream.write(
        WireFrame.Frame(1, WireFrame.FrameType.HANDSHAKE_ACK, 0, 0, 0, 8, "", "", ack).encode())
      socket.getOutputStream.flush()
      (socket, input, socket.getOutputStream)
    }
    def ask(port: ParrotSchemePort, input: DataInputStream, output: java.io.OutputStream): String = {
      val pending = port.ask("parrot://other/jvm/user/echo",
        new SchemeMessage("in.echo", Array[Byte](1)), java.time.Duration.ofSeconds(10),
        java.util.Optional.empty()).toCompletableFuture
      val request = read(input)
      assert(request.frameType == WireFrame.FrameType.ASK, request.toString)
      val replyTo = WireFrame.splitReplyTo(request.payload).get._1
      val reply = WireFrame.Frame(1, WireFrame.FrameType.REPLY, 0, request.correlationId,
        0, 8, replyTo, "out.answer", Array[Byte](1))
      output.write(reply.encode())
      output.flush()
      pending.get(5, TimeUnit.SECONDS).typeKey
    }
    val scheme = new ParrotSchemePort(system, bridge, Some(transport), "jvm")
    try {
      transport.registerTo("127.0.0.1", hub.getLocalPort)
      val (first, firstInput, firstOutput) = accept()
      assert(eventually(transport.deliveryReady), "first registration never became ready")
      assert(ask(scheme, firstInput, firstOutput) == "out.answer")
      first.close()
      val (second, secondInput, secondOutput) = accept()
      assert(eventually(transport.deliveryReady), "reconnect never became ready")
      assert(ask(scheme, secondInput, secondOutput) == "out.answer")
      second.close()
    } finally {
      scheme.close()
      hub.close()
      transport.shutdown().get(10, TimeUnit.SECONDS)
      system.terminate()
      Await.result(system.whenTerminated, 10.seconds)
    }
  }

  test("a disconnected peer settles pending ASK and delivery exactly once and rejects new calls") {
    val system = ActorSystem[Any](Behaviors.empty, "scheme-wire-disconnect")
    val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
    val transport = new ParrotTransportExtension(system, bridge, "jvm", None,
      GatewayAskLimits(), traceContext = true)
    val hub = new ServerSocket(0, 5, java.net.InetAddress.getLoopbackAddress)
    hub.setSoTimeout(10000)
    val scheme = new ParrotSchemePort(system, bridge, Some(transport), "jvm")
    try {
      transport.registerTo("127.0.0.1", hub.getLocalPort)
      val socket = hub.accept()
      socket.setSoTimeout(10000)
      val input = new DataInputStream(socket.getInputStream)
      def read(): WireFrame.Frame = {
        val prefix = new Array[Byte](4)
        input.readFully(prefix)
        val size = ByteBuffer.wrap(prefix).order(ByteOrder.LITTLE_ENDIAN).getInt
        val body = new Array[Byte](size)
        input.readFully(body)
        WireFrame.decode(prefix ++ body).get._1
      }
      assert(read().frameType == WireFrame.FrameType.HANDSHAKE)
      socket.getOutputStream.write(WireFrame.Frame(1, WireFrame.FrameType.HANDSHAKE_ACK, 0, 0, 0, 8,
        "", "", WireFrame.handshakeAckBody("hub", WireFrame.CAPS_BIN_ONLY |
          WireFrame.CAPS_TELL_COMPLETION | WireFrame.CAPS_TRACE_CONTEXT)).encode())
      socket.getOutputStream.flush()
      assert(eventually(transport.deliveryReady))

      val ask = scheme.ask("parrot://other/jvm/user/echo",
        new SchemeMessage("in.echo", Array[Byte](1)), java.time.Duration.ofSeconds(30),
        java.util.Optional.empty()).toCompletableFuture
      assert(read().frameType == WireFrame.FrameType.ASK)
      val delivery = scheme.deliver("parrot://other/jvm/user/sink",
        new SchemeMessage("in.deliver", Array[Byte](2)), java.time.Duration.ofSeconds(30),
        java.util.Optional.empty()).toCompletableFuture
      assert(read().frameType == WireFrame.FrameType.TELL)
      assert(!ask.isDone)
      assert(!delivery.isDone)

      socket.close()
      val askError = intercept[java.util.concurrent.ExecutionException] {
        ask.get(5, TimeUnit.SECONDS)
      }
      assert(askError.getCause.isInstanceOf[DeliveryException])
      assert(WireFrame.ErrCode.ConnectionLost ==
        askError.getCause.asInstanceOf[DeliveryException].code)
      val deliveryError = intercept[java.util.concurrent.ExecutionException] {
        delivery.get(5, TimeUnit.SECONDS)
      }
      assert(WireFrame.ErrCode.ConnectionLost ==
        deliveryError.getCause.asInstanceOf[DeliveryException].code)
      assert(ask.isCompletedExceptionally)
      assert(delivery.isCompletedExceptionally)

      val rejected = scheme.ask("parrot://other/jvm/user/echo",
        new SchemeMessage("in.echo", Array[Byte](3)), java.time.Duration.ofSeconds(2),
        java.util.Optional.empty()).toCompletableFuture
      val failure = intercept[java.util.concurrent.ExecutionException] {
        rejected.get(5, TimeUnit.SECONDS)
      }
      assert(WireFrame.ErrCode.ConnectionLost ==
        failure.getCause.asInstanceOf[DeliveryException].code)
    } finally {
      scheme.close()
      hub.close()
      transport.shutdown().get(10, TimeUnit.SECONDS)
      system.terminate()
      Await.result(system.whenTerminated, 10.seconds)
    }
  }

  test("a remote ASK times out once and ignores a late reply") {
    session { peer =>
      val port = new ParrotSchemePort(peer.system, peer.bridge, Some(peer.transport), "jvm")
      try {
        val pending = port.ask("parrot://other/jvm/user/slow",
          new SchemeMessage("in.slow", Array[Byte](1)), java.time.Duration.ofMillis(80),
          java.util.Optional.empty()).toCompletableFuture
        val request = peer.read()
        assert(WireFrame.FrameType.ASK == request.frameType)
        val failure = intercept[java.util.concurrent.ExecutionException] {
          pending.get(5, TimeUnit.SECONDS)
        }
        assert(failure.getCause.isInstanceOf[java.util.concurrent.TimeoutException],
          String.valueOf(failure.getCause))
        val replyTo = WireFrame.splitReplyTo(request.payload).get._1
        peer.reply(request.correlationId, replyTo, "out.late", Array[Byte](9))
        Thread.sleep(50)
        assert(pending.isCompletedExceptionally)
      } finally port.close()
    }
  }
}
