package parrot.protocol.jvm

import akka.actor.typed.{ActorRef, Behavior}
import akka.actor.typed.scaladsl.Behaviors
import java.nio.charset.StandardCharsets
import java.util.Optional
import java.util.concurrent.{CompletableFuture, CompletionStage}
import java.util.concurrent.atomic.AtomicBoolean
import parrot.lang.scheme.akka.{ActorHandle, LocalActorHandle, SchemeMessage, SpawnOptions}
import parrot.lang.scheme.akka.runtime.{AkkaInbound, AkkaSchemeActorSystem, RuntimeSettings, SchemeEngineBehavior}

/** Deployable Scheme actor. AdminPort creates one instance per component path.
  * The Scheme runtime owns the mailbox and the single Engine thread. The Akka
  * behavior here is only the envelope boundary and forwards into that mailbox.
  */
final class SchemeComponentSpi extends ComponentSpi {
  private val ready = new CompletableFuture[SchemeComponentInstance]()
  private val closed = new AtomicBoolean()

  override def behavior(component: ComponentContext): Behavior[Any] = Behaviors.setup { context =>
    val gateway = SchemeGatewayBridge(context.system).current.getOrElse(
      throw new IllegalStateException("Scheme gateway bridge is not configured"))
    val system = AkkaSchemeActorSystem.attach(context.system)
    val scheme = new SchemeEngineBehavior(component.path, SchemeComponentSpi.source(component.config),
      RuntimeSettings.defaults()).withSystem(system).withParrot(gateway.port, gateway.localNode)
    var created: ActorHandle = null

    val envelope = Behaviors.setup[Any] { inner =>
      try {
        // The Scheme registry uses the AdminPort route itself, so (actor-self)
        // and (actor-lookup component-path) agree with the published route.
        created = system.spawnAt(component.path, scheme, new SpawnOptions())
        ready.complete(new SchemeComponentInstance(system, scheme, created))
      } catch { case error: Throwable => ready.completeExceptionally(error); throw error }

      // The spawned Scheme actor has the stable component route. Bridge traffic
      // enters its Akka envelope actor; this adapter never invokes Engine directly.
      val target = system.actorRef(created)
      Behaviors.receiveMessage[Any] {
        case request: BridgeActor.BridgeAsk =>
          val reply = inner.spawn(Behaviors.receiveMessage[SchemeMessage] { message =>
            request.replyTo.tell(SchemeComponentSpi.bridgeReply(message))
            Behaviors.stopped
          }, "reply-" + java.util.UUID.randomUUID())
          target ! AkkaInbound.ask(new SchemeMessage(request.typeKey, request.payload, trace(request.traceParent)), reply)
          Behaviors.same
        case request: BridgeActor.BridgeTell =>
          target ! AkkaInbound.tell(new SchemeMessage(request.typeKey, request.payload, trace(request.traceParent)))
          Behaviors.same
        case request: BridgeActor.BridgeDeliver =>
          val receipt = inner.spawn(Behaviors.receiveMessage[AkkaInbound.DeliveryResult] { result =>
            val error = result.error()
            if (error == null) request.replyTo ! BridgeActor.BridgeCompleted
            else request.replyTo ! BridgeActor.BridgeReplyErr(SchemeComponentSpi.errorCode(error), error.detail())
            Behaviors.stopped
          }, "receipt-" + java.util.UUID.randomUUID())
          target ! AkkaInbound.deliver(
            new SchemeMessage(request.typeKey, request.payload, trace(request.traceParent)), receipt)
          Behaviors.same
        case _ => Behaviors.same
      }.receiveSignal {
        case (_, akka.actor.typed.PostStop) =>
          if (closed.compareAndSet(false, true)) { system.close(); scheme.closeQuietly() }
          Behaviors.same
      }
    }
    envelope
  }

  override def parrotDrain(): CompletableFuture[_] = ready.thenApply { instance =>
    if (closed.compareAndSet(false, true)) {
      instance.behavior.closeQuietly()
      instance.system.close()
    }
    instance
  }

  private def trace(parent: Option[CausalTrace.Parent]): Optional[parrot.lang.scheme.akka.TraceParent] =
    parent match {
      case None => Optional.empty()
      case Some(value) => Optional.of(new parrot.lang.scheme.akka.TraceParent(value.traceId, value.spanId))
    }
}

final class SchemeComponentInstance(val system: AkkaSchemeActorSystem,
                                    val behavior: SchemeEngineBehavior,
                                    val handle: ActorHandle)

object SchemeComponentSpi {
  private val ERROR_TYPE_KEY = "err:scheme.actor#v1"

  /** A runtime failure arrives as a typed error message; it must not be
    * presented to the Parrot peer as a successful business reply. */
  def bridgeReply(message: SchemeMessage): Any =
    if (message.typeKey == ERROR_TYPE_KEY) {
      val detail = new String(message.payload, StandardCharsets.UTF_8)
      val colon = detail.indexOf(':')
      val (name, text) = if (colon < 0) (detail, detail) else (detail.substring(0, colon), detail.substring(colon + 1))
      val code = name match {
        case "actor-not-found" => WireFrame.ErrCode.ActorNotFound
        case "timeout" => WireFrame.ErrCode.Timeout
        case "overloaded" => WireFrame.ErrCode.Overloaded
        case "codec" => WireFrame.ErrCode.CodecError
        case "cancelled" => WireFrame.ErrCode.Stopped
        case "capability" => WireFrame.ErrCode.Forbidden
        case _ => WireFrame.ErrCode.RouteUnreachable
      }
      BridgeActor.BridgeReplyErr(code, text)
    } else BridgeActor.BridgeReplyOk(message.typeKey(), message.payload())

  /** Maps the runtime's stable error vocabulary onto Wire error codes. */
  def errorCode(error: parrot.lang.scheme.akka.SchemeActorError): Int = error.code() match {
    case parrot.lang.scheme.akka.SchemeActorError.Code.ACTOR_NOT_FOUND => WireFrame.ErrCode.ActorNotFound
    case parrot.lang.scheme.akka.SchemeActorError.Code.TIMEOUT => WireFrame.ErrCode.Timeout
    case parrot.lang.scheme.akka.SchemeActorError.Code.OVERLOADED => WireFrame.ErrCode.Overloaded
    case parrot.lang.scheme.akka.SchemeActorError.Code.CODEC => WireFrame.ErrCode.CodecError
    case parrot.lang.scheme.akka.SchemeActorError.Code.CANCELLED => WireFrame.ErrCode.Stopped
    case parrot.lang.scheme.akka.SchemeActorError.Code.CAPABILITY => WireFrame.ErrCode.Forbidden
    case _ => WireFrame.ErrCode.RouteUnreachable
  }

  def source(config: Option[Array[Byte]]): String = {
    val bytes = config.getOrElse(throw new IllegalArgumentException("Scheme component requires config source"))
    val text = new String(bytes, StandardCharsets.UTF_8)
    if (text.trim.startsWith("{")) {
      val json = new com.fasterxml.jackson.databind.ObjectMapper().readTree(text)
      Option(json.get("source")).map(_.asText()).getOrElse(
        throw new IllegalArgumentException("Scheme component config requires source"))
    } else text
  }
}
