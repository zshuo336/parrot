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
