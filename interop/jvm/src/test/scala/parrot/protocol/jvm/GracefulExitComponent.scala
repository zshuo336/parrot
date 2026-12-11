// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.{Behavior, PostStop}
import akka.actor.typed.scaladsl.Behaviors
import com.fasterxml.jackson.databind.ObjectMapper
import io.opentelemetry.sdk.trace.SdkTracerProvider
import java.nio.file.{Files, Path}
import java.util.concurrent.TimeUnit
import BridgeActor._

/** Deployed through the standalone gateway's ordinary admin and component routes. */
final class GracefulExitComponent extends ComponentSpi {
  override def behavior(component: ComponentContext): Behavior[Any] = Behaviors.setup { ctx =>
    val json = new ObjectMapper()
    val config = json.readTree(component.config.get)
    val root = Path.of(config.get("directory").asText())
    val probe = new ReceiverExitProbe(root, "graceful", config.get("collector_port").asInt())
    val processor = new ParrotBatchSpanProcessor(probe, 4, 1)
    val provider = SdkTracerProvider.builder().addSpanProcessor(processor)
      .setSampler(io.opentelemetry.sdk.trace.samplers.Sampler.alwaysOn()).build()
    CausalTrace(ctx.system).setTracer(provider.get("exit-component"))
    Behaviors.receiveMessage[Any] {
      case request: BridgeAsk =>
        val row = ReceiverExitProbe.requestReceipt(request)
        probe.handle(row)
        request.replyTo ! BridgeReplyOk("bin:jvm.context", json.writeValueAsBytes(row))
        Behaviors.same
      case _ => Behaviors.same
    }.receiveSignal { case (_, PostStop) =>
      val closing = provider.shutdown()
      Files.createFile(root.resolve("closing"))
      val success = closing.join(8, TimeUnit.SECONDS).isSuccess
      val counts = processor.receipt
      val receipt = json.createObjectNode().put("success", success)
        .put("exported", counts.exported).put("pending", counts.pending)
        .put("stopped_without_parent", CausalTrace.current.isEmpty)
      Files.write(root.resolve("retired.json"), json.writeValueAsBytes(receipt))
      Behaviors.same
    }
  }
}
