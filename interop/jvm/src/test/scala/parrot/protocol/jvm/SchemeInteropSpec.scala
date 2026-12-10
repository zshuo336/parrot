package parrot.protocol.jvm

import akka.actor.typed.scaladsl.Behaviors
import akka.actor.typed.{ActorRef, ActorSystem}
import java.util.concurrent.{CompletableFuture, TimeUnit}
import org.scalatest.funsuite.AnyFunSuite
import parrot.lang.scheme.akka.SchemeMessage
import parrot.protocol.jvm.AdminV2Codec._
import parrot.protocol.jvm.AdminV2Codec.AdminCommandV2._
import parrot.protocol.jvm.AdminV2Codec.AdminReplyV2._
import scala.concurrent.{Await, Promise}
import scala.concurrent.duration._

final class SchemeInteropSpec extends AnyFunSuite {
  private def await[T](future: CompletableFuture[T]): T = future.get(8, TimeUnit.SECONDS)

  test("a deployed Rust TOML component config carries the Scheme source") {
    val source = "(import (parrot actor))\n(define handle-message (lambda (m) #t))\n"
    val toml = "source = \"" + source
      .replace("\\", "\\\\").replace("\"", "\\\"").replace("\n", "\\n") + "\"\n"
    assert(SchemeComponentSpi.source(Some(toml.getBytes("UTF-8"))) == source)
    assert(SchemeComponentSpi.source(Some("source = '''\n" .concat(source).concat("'''\n")
      .getBytes("UTF-8"))) == source)
    val json = "{\"source\":\"(define handle-message (lambda (m) #t))\"}"
    assert(SchemeComponentSpi.source(Some(json.getBytes("UTF-8")))
      == "(define handle-message (lambda (m) #t))")
  }

  test("Scheme port routes local BridgeActor ASK and TELL") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-port-local")
    try {
      val ask = Promise[SchemeMessage]()
      val tell = Promise[SchemeMessage]()
      val target = system.systemActorOf(Behaviors.receiveMessage[Any] {
        case BridgeActor.BridgeAsk(key, payload, replyTo) =>
          replyTo ! BridgeActor.BridgeReplyOk("out.ask", payload)
          Behaviors.same
        case BridgeActor.BridgeTell(key, payload) =>
          tell.success(new SchemeMessage(key, payload)); Behaviors.same
        case _ => Behaviors.same
      }, "target")
      val bridge = system.systemActorOf(BridgeActor(path => if (path == "target") Some(target) else None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      val parent = new parrot.lang.scheme.akka.TraceParent("1" * 32, "2" * 16)
      val reply = await(port.ask("/user/target", new SchemeMessage("in.ask", Array[Byte](1, 2)),
        java.time.Duration.ofSeconds(2), java.util.Optional.of(parent)))
      assert(reply.typeKey == "out.ask" && reply.payload.toVector == Vector[Byte](1, 2))
      await(port.tell("/user/target", new SchemeMessage("in.tell", Array[Byte](3)), java.util.Optional.empty()))
      assert(Await.result(tell.future, 5.seconds).payload.toVector == Vector[Byte](3))
      port.close()
    } finally { system.terminate() }
  }

  test("Parrot component ASK receives a Scheme reply") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-component-ask")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val source = "(import (parrot actor))\n(define handle-message (lambda (m) (actor-reply (message \"out.echo\" (message-payload m)))))\n"
      val spi = new SchemeComponentSpi
      val context = ComponentContext("/user/scheme-echo", "1", Some(source.getBytes("UTF-8")))
      val behavior = spi.behavior(context)
      val ready = Promise[ActorRef[Any]]()
      val holder = system.systemActorOf(Behaviors.setup[Any] { ctx =>
        val child = ctx.spawn(behavior, "impl")
        ready.success(child)
        Behaviors.empty
      }, "component-holder")
      val ref = Await.result(ready.future, 5.seconds)
      val reply = Promise[Any]()
      val replyActor = system.systemActorOf(Behaviors.receiveMessage[Any] { value =>
        reply.success(value); Behaviors.stopped
      }, "reply-once")
      ref ! BridgeActor.BridgeAsk("in.echo", Array[Byte](7), replyActor)
      Await.result(reply.future, 8.seconds) match {
        case BridgeActor.BridgeReplyOk(key, payload) =>
          assert(key == "out.echo" && payload.toVector == Vector[Byte](7))
        case other => fail("unexpected component reply: " + other)
      }
      port.close()
    } finally { system.terminate() }
  }

  test("AdminPort deploys a Scheme route and drains it") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-admin-route")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val source = "(import (parrot actor))\n(define handle-message (lambda (m) (actor-reply (message \"out.echo\" (message-payload m)))))\n"
      val admin = system.systemActorOf(AdminPort(system), "admin")
      val response = Promise[AdminReplyV2]()
      admin ! AdminPort.CmdIn(1, "/_admin", encodeCommand(Deploy(1, ComponentDeploy(
        "scheme-echo", "1", ArtifactRef.Jvm(classOf[SchemeComponentSpi].getName, None),
        InstancePolicy.Singleton, Some(source.getBytes("UTF-8"))))),
        (_, _, bytes) => response.success(decodeReply(bytes)))
      assert(Await.result(response.future, 8.seconds).isInstanceOf[Deployed])
      val routed = system.systemActorOf(BridgeActor(path =>
        AdminV2Executor.ComponentRoutes(system).get(path)), "deployed-bridge")
      implicit val timeout: akka.util.Timeout = akka.util.Timeout(5.seconds)
      implicit val scheduler = system.scheduler
      import akka.actor.typed.scaladsl.AskPattern._
      val reply = Await.result(routed.ask[BridgeActor.BridgeReply](ref =>
        BridgeActor.Ask(7, "scheme-echo", "in.echo", Array[Byte](9), ref)), 8.seconds)
      reply match {
        case BridgeActor.Replied(7, key, payload) =>
          assert(key == "out.echo" && payload.toVector == Vector[Byte](9))
        case other => fail("unexpected deployed Scheme reply: " + other)
      }
      val drained = Promise[AdminReplyV2]()
      admin ! AdminPort.CmdIn(2, "/_admin", encodeCommand(Drain(2, "/user/scheme-echo", 5000)),
        (_, _, bytes) => drained.success(decodeReply(bytes)))
      assert(Await.result(drained.future, 8.seconds).isInstanceOf[Drained])
      assert(AdminV2Executor.ComponentRoutes(system).get("scheme-echo").isEmpty,
        "a drained route must no longer be published")
      val rejected = Await.result(routed.ask[BridgeActor.BridgeReply](ref =>
        BridgeActor.Ask(3, "scheme-echo", "in.echo", Array[Byte](9), ref)), 8.seconds)
      assert(rejected.isInstanceOf[BridgeActor.ReplyErr])
      assert(rejected.asInstanceOf[BridgeActor.ReplyErr].code == WireFrame.ErrCode.ActorNotFound)
      port.close()
    } finally { system.terminate() }
  }

  test("remote path rejects without a registered transport") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-remote-missing")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      val failure = intercept[java.util.concurrent.ExecutionException] {
        await(port.ask("parrot://other/jvm/user/echo", new SchemeMessage("in", Array[Byte](1)),
          java.time.Duration.ofSeconds(1), java.util.Optional.empty()))
      }
      assert(failure.getCause.isInstanceOf[SchemeTransportException])
      port.close()
    } finally { system.terminate() }
  }

  test("deployed component completes a delivery only after the Scheme handler") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-component-deliver")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      // A tell-style handler still calls actor-reply. Without a reply target
      // that call must not fail the actor or the delivery.
      val source = "(import (parrot actor))\n(define handle-message (lambda (m) (actor-reply (message \"out.ignored\" (message-payload m)))))\n"
      val spi = new SchemeComponentSpi
      val behavior = spi.behavior(ComponentContext("/user/scheme/teller", "1", Some(source.getBytes("UTF-8"))))
      val ready = Promise[ActorRef[Any]]()
      system.systemActorOf(Behaviors.setup[Any] { ctx =>
        ready.success(ctx.spawn(behavior, "impl"))
        Behaviors.empty
      }, "component-holder")
      val ref = Await.result(ready.future, 5.seconds)
      val completed = Promise[Any]()
      val reply = system.systemActorOf(Behaviors.receiveMessage[Any] { value =>
        completed.trySuccess(value); Behaviors.stopped
      }, "delivery-once")
      ref ! BridgeActor.BridgeDeliver("in.tell", Array[Byte](3), reply, None)
      assert(Await.result(completed.future, 8.seconds) == BridgeActor.BridgeCompleted)
      port.close()
    } finally { system.terminate() }
  }

  test("Scheme receptionist publisher reports registration and closes on port shutdown") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-receptionist-events")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      val publisher = port.subscribe("parrot/workers")
      val events = new java.util.concurrent.LinkedBlockingQueue[parrot.lang.scheme.akka.ReceptionEvent]()
      val closed = Promise[Unit]()
      publisher.subscribe(new java.util.concurrent.Flow.Subscriber[parrot.lang.scheme.akka.ReceptionEvent] {
        override def onSubscribe(subscription: java.util.concurrent.Flow.Subscription): Unit = {
          subscription.request(Long.MaxValue); ()
        }
        override def onNext(item: parrot.lang.scheme.akka.ReceptionEvent): Unit = { events.add(item); () }
        override def onError(error: Throwable): Unit = { closed.tryFailure(error); () }
        override def onComplete(): Unit = { closed.trySuccess(()); () }
      })
      val worker = system.systemActorOf(Behaviors.empty[Any], "registered-worker")
      system.receptionist.tell(akka.actor.typed.receptionist.Receptionist.register(
        akka.actor.typed.receptionist.ServiceKey[Any]("parrot/workers"), worker.unsafeUpcast[Any]))
      val deadline = System.nanoTime() + 5L * 1000 * 1000 * 1000
      var event: parrot.lang.scheme.akka.ReceptionEvent = null
      while (event == null && System.nanoTime() < deadline) event = events.poll(20, TimeUnit.MILLISECONDS)
      assert(event != null, "registration must reach the Scheme publisher")
      assert(event.kind() == parrot.lang.scheme.akka.ReceptionEvent.Kind.REGISTERED)
      assert(event.key() == "parrot/workers" && event.path() == "parrot://gw/jvm/user/registered-worker")
      port.close()
      Await.result(closed.future, 5.seconds)
    } finally { system.terminate() }
  }

  test("Scheme receptionist publisher reports deregistration") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-receptionist-deregister")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      val publisher = port.subscribe("parrot/deregister")
      val events = new java.util.concurrent.LinkedBlockingQueue[parrot.lang.scheme.akka.ReceptionEvent]()
      publisher.subscribe(new java.util.concurrent.Flow.Subscriber[parrot.lang.scheme.akka.ReceptionEvent] {
        override def onSubscribe(subscription: java.util.concurrent.Flow.Subscription): Unit = {
          subscription.request(Long.MaxValue); ()
        }
        override def onNext(item: parrot.lang.scheme.akka.ReceptionEvent): Unit = { events.add(item); () }
        override def onError(error: Throwable): Unit = { () }
        override def onComplete(): Unit = { () }
      })
      val key = akka.actor.typed.receptionist.ServiceKey[Any]("parrot/deregister")
      val worker = system.systemActorOf(Behaviors.empty[Any], "deregistered-worker")
      system.receptionist.tell(akka.actor.typed.receptionist.Receptionist.register(key, worker))
      def await(kind: parrot.lang.scheme.akka.ReceptionEvent.Kind): parrot.lang.scheme.akka.ReceptionEvent = {
        val deadline = System.nanoTime() + 5L * 1000 * 1000 * 1000
        var found: parrot.lang.scheme.akka.ReceptionEvent = null
        while (found == null && System.nanoTime() < deadline) {
          val next = events.poll(20, TimeUnit.MILLISECONDS)
          if (next != null && next.kind() == kind) found = next
        }
        assert(found != null, "missing reception event: " + kind)
        found
      }
      assert(await(parrot.lang.scheme.akka.ReceptionEvent.Kind.REGISTERED).path() ==
        "parrot://gw/jvm/user/deregistered-worker")
      system.receptionist.tell(akka.actor.typed.receptionist.Receptionist.deregister(key, worker))
      val removed = await(parrot.lang.scheme.akka.ReceptionEvent.Kind.UNREGISTERED)
      assert(removed.key() == "parrot/deregister")
      port.close()
    } finally { system.terminate() }
  }

  test("AdminPort reports a deployed Scheme route as running then stops it") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-admin-status-stop")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val source = "(import (parrot actor))\n(define handle-message (lambda (m) #t))\n"
      val admin = system.systemActorOf(AdminPort(system), "admin")
      def command(id: Long, value: AdminCommandV2): AdminReplyV2 = {
        val response = Promise[AdminReplyV2]()
        admin ! AdminPort.CmdIn(id, "/_admin", encodeCommand(value),
          (_, _, bytes) => response.trySuccess(decodeReply(bytes)))
        Await.result(response.future, 8.seconds)
      }
      val deployed = command(1, Deploy(1, ComponentDeploy("scheme-status", "1",
        ArtifactRef.Jvm(classOf[SchemeComponentSpi].getName, None), InstancePolicy.Singleton,
        Some(source.getBytes("UTF-8")))))
      assert(deployed.isInstanceOf[Deployed])
      command(2, Status(2, "/user/scheme-status")) match {
        case StatusReply(_, states) =>
          assert(states.map(s => s.path -> s.state) == Vector("/user/scheme-status" -> "running"))
        case other => fail("unexpected status reply: " + other)
      }
      assert(command(3, Stop(3, "/user/scheme-status")).isInstanceOf[Stopped])
      val after = command(4, Status(4, "/user/scheme-status"))
      assert(after.isInstanceOf[Failed], after.toString)
      port.close()
    } finally { system.terminate() }
  }

  test("deployment failure reports a controlled error and leaves no route") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-admin-failure")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val admin = system.systemActorOf(AdminPort(system), "admin")
      val response = Promise[AdminReplyV2]()
      admin ! AdminPort.CmdIn(1, "/_admin", encodeCommand(Deploy(1, ComponentDeploy(
        "scheme-broken", "1", ArtifactRef.Jvm(classOf[SchemeComponentSpi].getName, None),
        InstancePolicy.Singleton, Some("(define handle-message 1)".getBytes("UTF-8"))))),
        (_, _, bytes) => response.trySuccess(decodeReply(bytes)))
      assert(Await.result(response.future, 10.seconds).isInstanceOf[Failed])
      assert(AdminV2Executor.ComponentRoutes(system).get("scheme-broken").isEmpty)
      port.close()
    } finally { system.terminate() }
  }

  test("a missing local path is not fabricated as a remote actor handle") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-missing-local-lookup")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val source = "(import (parrot actor))\n" +
        "(define handle-message (lambda (m) (actor-reply (message \"out.check\" " +
        "(if (parrot-lookup \"/user/missing\") #vu8(1) #vu8(0))))))\n"
      val spi = new SchemeComponentSpi
      val behavior = spi.behavior(ComponentContext("/user/scheme/lookup", "1", Some(source.getBytes("UTF-8"))))
      val ready = Promise[ActorRef[Any]]()
      system.systemActorOf(Behaviors.setup[Any] { ctx =>
        ready.success(ctx.spawn(behavior, "impl"))
        Behaviors.empty
      }, "component-holder")
      val ref = Await.result(ready.future, 5.seconds)
      val reply = Promise[Any]()
      val replyActor = system.systemActorOf(Behaviors.receiveMessage[Any] { value =>
        reply.success(value); Behaviors.stopped
      }, "reply-once")
      ref ! BridgeActor.BridgeAsk("in.lookup", Array.emptyByteArray, replyActor)
      Await.result(reply.future, 8.seconds) match {
        case BridgeActor.BridgeReplyOk(_, payload) => assert(payload.toVector == Vector[Byte](0))
        case other => fail("unexpected lookup reply: " + other)
      }
      port.close()
    } finally { system.terminate() }
  }

  test("BridgeActor resolves a deployed child route and reports a missing descendant") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-dynamic-child")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val wrapper = Behaviors.setup[Any] { ctx =>
        ctx.spawn(Behaviors.setup[Any] { inner =>
          inner.spawn(Behaviors.receiveMessage[Any] {
            case BridgeActor.BridgeAsk(key, payload, replyTo) =>
              replyTo ! BridgeActor.BridgeReplyOk("out.child", payload)
              Behaviors.same
            case _ => Behaviors.same
          }, "child")
          Behaviors.empty[Any]
        }, "impl")
        Behaviors.empty[Any]
      }
      val ready = Promise[ActorRef[Any]]()
      system.systemActorOf(Behaviors.setup[Any] { ctx =>
        ready.success(ctx.spawn(wrapper, "component-wrapper"))
        Behaviors.empty
      }, "child-holder")
      val ref = Await.result(ready.future, 5.seconds)
      val routes = AdminV2Executor.ComponentRoutes(system)
      assert(routes.put("scheme-parent", ref))
      import system.executionContext
      val routed = system.systemActorOf(BridgeActor(_ => None,
        routes.resolveChild), "child-bridge")
      implicit val timeout: akka.util.Timeout = akka.util.Timeout(5.seconds)
      implicit val scheduler = system.scheduler
      import akka.actor.typed.scaladsl.AskPattern._
      val reply = Await.result(routed.ask[BridgeActor.BridgeReply](replyTo =>
        BridgeActor.Ask(9, "scheme-parent/child", "in.echo", Array[Byte](4), replyTo)), 8.seconds)
      reply match {
        case BridgeActor.Replied(9, key, payload) =>
          assert(key == "out.child" && payload.toVector == Vector[Byte](4))
        case other => fail("unexpected child route reply: " + other)
      }
      val missing = Await.result(routed.ask[BridgeActor.BridgeReply](replyTo =>
        BridgeActor.Ask(10, "scheme-parent/missing", "in.echo", Array[Byte](4), replyTo)), 8.seconds)
      assert(missing.isInstanceOf[BridgeActor.ReplyErr])
      assert(missing.asInstanceOf[BridgeActor.ReplyErr].code == WireFrame.ErrCode.ActorNotFound)
      port.close()
    } finally { system.terminate() }
  }

  test("a Wire ASK trace parent reaches the Scheme handler unchanged") {
    val system = ActorSystem(Behaviors.empty[Any], "scheme-trace-chain")
    try {
      val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
      val port = new ParrotSchemePort(system, bridge, None, "gw")
      SchemeGatewayBridge(system).configure(port, "gw")
      val source = "(import (parrot actor))\n(define handle-message (lambda (m) " +
        "(actor-reply (message \"out.trace\" " +
        "(string->utf8 (string-append (message-trace-id m) \"|\" (message-trace-span-id m)))))))\n"
      val spi = new SchemeComponentSpi
      val behavior = spi.behavior(ComponentContext("/user/scheme-trace", "1", Some(source.getBytes("UTF-8"))))
      val ready = Promise[ActorRef[Any]]()
      system.systemActorOf(Behaviors.setup[Any] { ctx =>
        ready.success(ctx.spawn(behavior, "impl"))
        Behaviors.empty
      }, "trace-holder")
      val parent = CausalTrace.Parent("33" * 16, "44" * 8)
      val ref = Await.result(ready.future, 5.seconds)
      val reply = Promise[Any]()
      val replyActor = system.systemActorOf(Behaviors.receiveMessage[Any] { value =>
        reply.trySuccess(value); Behaviors.stopped
      }, "trace-reply")
      ref ! BridgeActor.BridgeAsk("in.trace", Array.emptyByteArray, replyActor, Some(parent))
      Await.result(reply.future, 8.seconds) match {
        case BridgeActor.BridgeReplyOk(key, payload) =>
          assert(key == "out.trace")
          assert(new String(payload, "UTF-8") == parent.traceId + "|" + parent.spanId)
        case other => fail("unexpected trace reply: " + other)
      }
      port.close()
    } finally { system.terminate() }
  }
}
