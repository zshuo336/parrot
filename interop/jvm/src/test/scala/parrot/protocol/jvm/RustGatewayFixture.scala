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
