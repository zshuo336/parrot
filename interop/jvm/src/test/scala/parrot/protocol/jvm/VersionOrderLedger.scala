// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.Behavior
import akka.actor.typed.scaladsl.Behaviors
import BridgeActor._

/** One actor per admin deployment. A separate client can inspect its complete write history. */
final class VersionOrderLedger extends ComponentSpi {
  override def behavior(ctx: ComponentContext): Behavior[Any] = {
    def ledger(entries: Vector[Byte]): Behavior[Any] = Behaviors.receiveMessage {
      case BridgeAsk("bin:append", Array(value), reply) if value != 0 =>
        reply ! BridgeReplyOk("bin:accepted", Array(value))
        ledger(entries :+ value)
      case BridgeAsk("bin:history", Array(), reply) =>
        reply ! BridgeReplyOk("bin:history", entries.toArray)
        Behaviors.same
      case BridgeAsk(_, _, reply) =>
        reply ! BridgeReplyErr(WireFrame.ErrCode.CodecError, "invalid ledger entry")
        Behaviors.same
      case _ => Behaviors.unhandled
    }
    ledger(Vector.empty)
  }
}
