package parrot.protocol.jvm

import akka.actor.typed.ActorSystem
import akka.actor.typed.scaladsl.AskPattern._
import akka.actor.typed.scaladsl.Behaviors
import akka.util.Timeout
import java.math.BigInteger
import java.nio.charset.StandardCharsets
import java.time.Duration
import java.util.{List => JList, Map => JMap, Optional}
import java.util.concurrent.{CompletableFuture, CompletionStage, Flow}
import org.scalatest.funsuite.AnyFunSuite
import parrot.lang.scheme.{NativeLibrary, Value}
import parrot.lang.scheme.akka.{ReceptionEvent, SchemeMessage, SchemeParrotPort, TraceParent}
import scala.concurrent.Await
import scala.concurrent.duration._

final class GatewayOutboundAndExtraLibSpec extends AnyFunSuite {

  private def stubPort(): SchemeParrotPort = new SchemeParrotPort {
    override def ask(path: String, message: SchemeMessage, timeout: Duration, trace: Optional[TraceParent]): CompletionStage[SchemeMessage] =
      CompletableFuture.completedFuture(message)
    override def tell(path: String, message: SchemeMessage, trace: Optional[TraceParent]): CompletionStage[Void] =
      CompletableFuture.completedFuture(null)
    override def deliver(path: String, message: SchemeMessage, timeout: Duration, trace: Optional[TraceParent]): CompletionStage[Void] =
      CompletableFuture.completedFuture(null)
    override def subscribe(key: String): Flow.Publisher[ReceptionEvent] = _ => ()
    override def close(): Unit = ()
  }

  test("ComponentContext Java accessors preserve config and optional outboundPort") {
    val port = stubPort()
    val cfg = "{\"allowed\":[\"a\"]}".getBytes(StandardCharsets.UTF_8)
    val withPort = ComponentContext("/user/demo", "1.0", Some(cfg), Some(port))
    assert(withPort.configJava().isPresent)
    assert(new String(withPort.configJava().get(), StandardCharsets.UTF_8) == "{\"allowed\":[\"a\"]}")
    assert(withPort.outboundPortJava().isPresent)
    assert(withPort.outboundPortJava().get() eq port)

    val threeArg = ComponentContext("/user/legacy", "1.0", None)
    assert(threeArg.configJava().isEmpty)
    assert(threeArg.outboundPortJava().isEmpty)
  }

  test("SchemeComponentSpi forwards gateway extra NativeLibraries into deployed Scheme actor") {
    val extraLib = new NativeLibrary(
      "merak probe",
      JList.of(BigInteger.ONE),
      JMap.of("probe-value", new NativeLibrary.Function(0, 0, (_, _) => JList.of(new Value.Str("from-extra-lib", false))))
    )
    val system = ActorSystem(Behaviors.empty[Any], "gateway-extra-lib-spec")
    implicit val timeout: Timeout = Timeout(5.seconds)
    implicit val scheduler = system.scheduler
    try {
      SchemeGatewayBridge(system).configure(stubPort(), "jvm-local", JList.of(extraLib))
      val source =
        """(import (rnrs) (parrot actor) (merak probe))
          |(define (handle-message msg)
          |  (message "bin:parrot.text#v1" (string->utf8 (probe-value))))
          |""".stripMargin
      val spi = new SchemeComponentSpi()
      val actor = system.systemActorOf(
        spi.behavior(ComponentContext("/user/scheme-extra", "1", Some(source.getBytes(StandardCharsets.UTF_8)))),
        "scheme-extra"
      )
      val reply = Await.result(
        actor.ask[Any](replyTo => BridgeActor.BridgeAsk("bin:parrot.text#v1", "go".getBytes(StandardCharsets.UTF_8), replyTo)),
        5.seconds
      )
      val ok = reply.asInstanceOf[BridgeActor.BridgeReplyOk]
      assert(new String(ok.payload, StandardCharsets.UTF_8) == "from-extra-lib")
      Await.result(scala.jdk.FutureConverters.CompletionStageOps(spi.parrotDrain()).asScala, 5.seconds)
    } finally {
      system.terminate()
    }
  }
}
