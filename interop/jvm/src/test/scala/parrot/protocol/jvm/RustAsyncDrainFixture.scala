// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.Behavior
import akka.actor.typed.scaladsl.Behaviors
import java.nio.file.{Files, Path, Paths, StandardOpenOption}
import java.util.concurrent.CompletableFuture
import BridgeActor._

/** A real asynchronous write accepted via the gateway. The test releases the
  * worker only after the host has begun draining and rejected a later request.
  */
final class RustAsyncDrainFixture extends ComponentSpi {
  private var directory: Path = _
  private var accepted = false
  private var pending = CompletableFuture.completedFuture[Void](null)

  override def behavior(ctx: ComponentContext): Behavior[Any] = Behaviors.setup { _ =>
    val config = com.typesafe.config.ConfigFactory.parseString(new String(ctx.config.get, "UTF-8"))
    directory = Paths.get(config.getString("directory"))
    Behaviors.receiveMessage {
      case BridgeTell(_, bytes) =>
        accepted = true
        pending = pending.thenRunAsync(() => {
          Files.createFile(directory.resolve("accepted"))
          val deadline = System.nanoTime() + java.util.concurrent.TimeUnit.SECONDS.toNanos(20)
          while (!Files.exists(directory.resolve("release")) && System.nanoTime() < deadline)
            Thread.sleep(5)
          require(Files.exists(directory.resolve("release")), "worker release deadline")
          Files.write(directory.resolve("ledger"), bytes, StandardOpenOption.CREATE, StandardOpenOption.APPEND)
          ()
        })
        Behaviors.same
      case BridgeAsk(key, bytes, reply) =>
        reply ! BridgeReplyOk(key, bytes)
        Behaviors.same
      case _ => Behaviors.same
    }
  }

  override def parrotDrain(): CompletableFuture[_] = {
    if (accepted) Files.createFile(directory.resolve("draining"))
    pending
  }
}
