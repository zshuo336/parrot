// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.Behavior
import akka.actor.typed.scaladsl.Behaviors
import BridgeActor._

/** Loaded by the Rust TCP integration test through the real component executor. */
final class RustGatewayFixture extends ComponentSpi {
  override def behavior(ctx: ComponentContext): Behavior[Any] =
    Behaviors.receiveMessage[Any] {
      case BridgeAsk(_, payload, replyTo) =>
        replyTo ! BridgeReplyOk("bin:parrot.test.ConfiguredEcho#v1",
          ctx.config.getOrElse(Array.emptyByteArray) ++ payload)
        Behaviors.same
      case _ => Behaviors.same
    }
}

/** Observable TELL effects for the authenticated Rust/JVM gateway contract. */
final class RustTellStateFixture extends ComponentSpi {
  override def behavior(ctx: ComponentContext): Behavior[Any] = {
    def withValue(value: Array[Byte]): Behavior[Any] = Behaviors.receiveMessage {
      case BridgeTell(_, next) => withValue(next)
      case BridgeAsk(_, _, replyTo) =>
        replyTo ! BridgeReplyOk("bin:parrot.test.State#v1", value)
        Behaviors.same
      case _ => Behaviors.same
    }
    withValue(Array.emptyByteArray)
  }
}

/** Loaded through admin-v2. Counters belong to the deployed actor instance. */
final class RustFullFrameEcho extends ComponentSpi {
  override def behavior(ctx: ComponentContext): Behavior[Any] = {
    import java.nio.{ByteBuffer, ByteOrder}
    val rounds = new Array[Int](8)
    Behaviors.receiveMessage {
      case BridgeAsk("bin:full", bytes, reply) =>
        val round = ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN).getInt
        val lane = bytes(4).toInt
        if (lane < 0 || lane >= rounds.length || round != rounds(lane))
          reply ! BridgeReplyErr(WireFrame.ErrCode.CodecError, "unexpected lane or round")
        else {
          rounds(lane) += 1
          reply ! BridgeReplyOk("bin:full", bytes)
        }
        Behaviors.same
      case BridgeAsk("bin:counts", _, reply) =>
        val counts = ByteBuffer.allocate(4 * rounds.length).order(ByteOrder.LITTLE_ENDIAN)
        rounds.foreach(counts.putInt)
        reply ! BridgeReplyOk("bin:counts", counts.array())
        Behaviors.same
      case _ => Behaviors.unhandled
    }
  }
}

/** The Rust client gates each receive and reads the resulting ledger over Wire. */
final class RustDeliveryLedger extends ComponentSpi {
  override def behavior(ctx: ComponentContext): Behavior[Any] = {
    import java.nio.file.{Files, Paths}
    val gates = Paths.get(new String(ctx.config.get, java.nio.charset.StandardCharsets.UTF_8))
    def ledger(entries: Vector[Byte]): Behavior[Any] = Behaviors.receiveMessage {
      case BridgeDeliver("bin:deploy::NInc#v1", Array(delta), reply, _) if delta > 0 =>
        if (delta == 11 || delta == 3) {
          Files.createFile(gates.resolve(s"entered-$delta"))
          val until = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(5)
          while (!Files.exists(gates.resolve(s"release-$delta")) && System.nanoTime() < until) Thread.sleep(5)
          require(Files.exists(gates.resolve(s"release-$delta")), "ledger gate timed out")
        }
        val next = entries :+ delta
        reply ! BridgeCompleted
        ledger(next)
      case BridgeDeliver(_, _, reply, _) =>
        reply ! BridgeReplyErr(WireFrame.ErrCode.CodecError, "ledger requires a positive delta")
        Behaviors.same
      case BridgeAsk(_, _, reply) =>
        reply ! BridgeReplyOk("bin:parrot.test.Ledger#v1", entries.toArray)
        Behaviors.same
      case _ => Behaviors.unhandled
    }
    ledger(Vector.empty)
  }
}
