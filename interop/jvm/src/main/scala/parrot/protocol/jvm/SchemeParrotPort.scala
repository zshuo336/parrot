package parrot.protocol.jvm

import akka.actor.typed.{ActorRef, ActorSystem}
import akka.actor.typed.scaladsl.Behaviors
import akka.actor.typed.scaladsl.AskPattern._
import akka.actor.typed.receptionist.Receptionist
import java.util.Optional
import java.util.concurrent.{CompletableFuture, Flow, SubmissionPublisher}
import java.util.function.Consumer
import parrot.lang.scheme.akka.{ReceptionEvent, SchemeMessage, SchemeParrotPort => Port, TraceParent}
import scala.concurrent.duration._

/** Bridges Scheme's Parrot API to an existing gateway BridgeActor and registered transport.
  * The transport owns Wire bytes and correlation IDs. This adapter only maps paths and
  * makes every terminal outcome reach exactly one CompletableFuture.
  */
final class ParrotSchemePort(
    system: ActorSystem[_],
    bridge: ActorRef[BridgeActor.BridgeMsg],
    transport: Option[ParrotTransportExtension],
    localNode: String,
    askTimeout: FiniteDuration = 5.seconds
) extends Port {
  import BridgeActor._
  private val closed = new java.util.concurrent.atomic.AtomicBoolean(false)
  private val subscriptions = new java.util.concurrent.ConcurrentLinkedQueue[SubmissionPublisher[ReceptionEvent]]()
  private val receptionistActors = new java.util.concurrent.ConcurrentLinkedQueue[ActorRef[Any]]()

  override def ask(path: String, message: SchemeMessage, timeout: java.time.Duration,
                   trace: Optional[TraceParent]): CompletableFuture[SchemeMessage] = {
    val result = new CompletableFuture[SchemeMessage]()
    if (closed.get()) return CompletableFuture.failedFuture(
      new SchemeTransportException(WireFrame.ErrCode.ConnectionLost, "Parrot port is closed"))
    SchemePath.classify(path, localNode) match {
      case Left(detail) => CompletableFuture.failedFuture(new SchemeTransportException(WireFrame.ErrCode.ActorNotFound, detail))
      case Right(SchemePath.Local(actorPath)) =>
        implicit val askTimeoutValue: akka.util.Timeout = akka.util.Timeout(timeout.toMillis, java.util.concurrent.TimeUnit.MILLISECONDS)
        implicit val scheduler: akka.actor.typed.Scheduler = system.scheduler
        import system.executionContext
        try bridge.ask[BridgeReply](ref => Ask(0L, actorPath, message.typeKey(), message.payload(), ref,
          traceValue(trace))).onComplete {
          case scala.util.Success(Replied(_, key, payload)) => result.complete(new SchemeMessage(key, payload))
          case scala.util.Success(ReplyErr(_, code, detail)) => result.completeExceptionally(new SchemeTransportException(code, detail))
          case scala.util.Failure(error) => result.completeExceptionally(error)
        } catch { case error: Throwable => result.completeExceptionally(error) }
        result
      case Right(SchemePath.Remote(_, parrotPath, _)) =>
        transport match {
          case None => CompletableFuture.failedFuture(
            new SchemeTransportException(WireFrame.ErrCode.ConnectionLost, "Parrot transport is not configured"))
          case Some(value) =>
            value.askRemote(parrotPath, message.typeKey(), message.payload(), timeout.toMillis, traceValue(trace))
              .thenApply[SchemeMessage](reply => new SchemeMessage(reply.typeKey, reply.payload))
        }
    }
  }

  override def tell(path: String, message: SchemeMessage, trace: Optional[TraceParent]): CompletableFuture[Void] = {
    if (closed.get()) return CompletableFuture.failedFuture(
      new SchemeTransportException(WireFrame.ErrCode.ConnectionLost, "Parrot port is closed"))
    SchemePath.classify(path, localNode) match {
      case Left(detail) => CompletableFuture.failedFuture(new SchemeTransportException(WireFrame.ErrCode.ActorNotFound, detail))
      case Right(SchemePath.Local(actorPath)) =>
        bridge ! Tell(actorPath, message.typeKey(), message.payload(), traceValue(trace))
        CompletableFuture.completedFuture(null)
      case Right(SchemePath.Remote(_, parrotPath, _)) =>
        transport match {
          case None => CompletableFuture.failedFuture(
            new SchemeTransportException(WireFrame.ErrCode.ConnectionLost, "Parrot transport is not configured"))
          case Some(value) => value.tellRemote(parrotPath, message.typeKey(), message.payload(),
            askTimeout.toMillis, traceValue(trace))
        }
    }
  }

  override def deliver(path: String, message: SchemeMessage, timeout: java.time.Duration,
                       trace: Optional[TraceParent]): CompletableFuture[Void] = {
    if (closed.get()) return CompletableFuture.failedFuture(
      new SchemeTransportException(WireFrame.ErrCode.ConnectionLost, "Parrot port is closed"))
    SchemePath.classify(path, localNode) match {
      case Left(detail) => CompletableFuture.failedFuture(new SchemeTransportException(WireFrame.ErrCode.ActorNotFound, detail))
      case Right(SchemePath.Local(actorPath)) =>
        implicit val askTimeoutValue: akka.util.Timeout = akka.util.Timeout(timeout.toMillis, java.util.concurrent.TimeUnit.MILLISECONDS)
        implicit val scheduler: akka.actor.typed.Scheduler = system.scheduler
        import system.executionContext
        val result = new CompletableFuture[Void]()
        try bridge.ask[BridgeReply](ref => Deliver(0L, actorPath, message.typeKey(), message.payload(), ref,
          traceValue(trace))).onComplete {
          case scala.util.Success(Replied(_, WireFrame.CompletionKey, _)) => result.complete(null)
          case scala.util.Success(Replied(_, key, _)) => result.completeExceptionally(
            new SchemeTransportException(WireFrame.ErrCode.ProtocolViolation, "unexpected deliver reply: " + key))
          case scala.util.Success(ReplyErr(_, code, detail)) => result.completeExceptionally(new SchemeTransportException(code, detail))
          case scala.util.Failure(error) => result.completeExceptionally(error)
        } catch { case error: Throwable => result.completeExceptionally(error) }
        result
      case Right(SchemePath.Remote(_, parrotPath, _)) =>
        transport match {
          case None => CompletableFuture.failedFuture(
            new SchemeTransportException(WireFrame.ErrCode.ConnectionLost, "Parrot transport is not configured"))
          case Some(value) => value.tellRemote(parrotPath, message.typeKey(), message.payload(),
            timeout.toMillis, traceValue(trace))
        }
    }
  }

  override def subscribe(key: String): Flow.Publisher[ReceptionEvent] = {
    if (!ReceptionistBridge.validateKey(key))
      throw new IllegalArgumentException("illegal Parrot receptionist key: " + key)
    val publisher = new SubmissionPublisher[ReceptionEvent](java.util.concurrent.ForkJoinPool.commonPool(), 256)
    subscriptions.add(publisher)
    val behavior = ReceptionistBridge(localNode, key, event => {
      val kind = event match {
        case ReceptionistBridge.Registered(_, _) => ReceptionEvent.Kind.REGISTERED
        case ReceptionistBridge.Unregistered(_, _) => ReceptionEvent.Kind.UNREGISTERED
      }
      val path = event match {
        case ReceptionistBridge.Registered(_, value) => value
        case ReceptionistBridge.Unregistered(_, value) => value
      }
      try publisher.submit(new ReceptionEvent(kind, key, path)) catch { case _: IllegalStateException => () }
    })
    val actor: ActorRef[Any] = system.systemActorOf(Behaviors.setup[Any] { context =>
      context.spawn(behavior, "listing")
      Behaviors.receiveMessage[Any] {
        case StopSubscription => Behaviors.stopped
        case _ => Behaviors.same
      }
    }, "scheme-receptionist-" + java.util.UUID.randomUUID())
    receptionistActors.add(actor)
    publisher
  }

  override def close(): Unit = {
    if (!closed.compareAndSet(false, true)) return
    subscriptions.forEach(_.close())
    subscriptions.clear()
    receptionistActors.forEach(ref => ref ! StopSubscription)
    receptionistActors.clear()
  }

  private case object StopSubscription

  private def traceValue(value: Optional[TraceParent]): Option[CausalTrace.Parent] =
    if (value == null || value.isEmpty) None
    else Some(CausalTrace.Parent(value.get().traceId(), value.get().spanId()))
}

final class SchemeTransportException(val code: Int, detail: String) extends RuntimeException(detail)
