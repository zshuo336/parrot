// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.ActorSystem
import akka.actor.typed.scaladsl.Behaviors
import java.nio.file.{Files, Paths}
import java.util.concurrent.{ExecutionException, TimeUnit, TimeoutException}
import scala.concurrent.Await
import scala.concurrent.duration._

object TypeScriptDeliverySender {
  def main(args: Array[String]): Unit = {
    val dir = Paths.get(args(1))
    val node = "jvm.test"
    val tls = GatewayTls.fromEnvironment(node, Map(
      "PARROT_SECURITY_MODE" -> "mtls", "PARROT_TLS_PEER" -> "rust.test",
      "PARROT_TLS_CA" -> dir.resolve("ca.pem").toString,
      "PARROT_TLS_CERT" -> dir.resolve("cert.pem").toString,
      "PARROT_TLS_KEY" -> dir.resolve("key.pem").toString))
    val system = ActorSystem[Any](Behaviors.empty, "ledger-sender")
    val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
    val peer = new ParrotTransportExtension(system, bridge, node, None, GatewayAskLimits(), false, tls)
    def send(value: Int) = peer.deliverWithAck("/user/forward", "bin:u:Echo", Array(value.toByte), 5000)
    def expectRejection(value: Int, detail: String): Unit = {
      try {
        send(value).get(5, TimeUnit.SECONDS)
        throw new AssertionError(s"unexpected completion for $value")
      } catch {
        case e: ExecutionException =>
          e.getCause match {
            case rejection: DeliveryException =>
              require(rejection.code == WireFrame.ErrCode.ProtocolViolation && rejection.getMessage.contains(detail),
                s"expected code 12 and '$detail', got code ${rejection.code}: ${rejection.getMessage}")
            case other => throw other
          }
      }
    }
    def waitUntil(description: String)(ready: => Boolean): Unit = {
      val deadline = 4.seconds.fromNow
      while (!ready && deadline.hasTimeLeft()) Thread.sleep(5)
      require(ready, description)
    }
    try {
      peer.registerTo("127.0.0.1", args(0).toInt)
      waitUntil("registration did not negotiate completion")(peer.deliveryReady)
      if (args.lift(2).contains("unsupported")) {
        expectRejection(7, "peer does not support completion TELL")
        println("JVM receipts: capability rejected=12")
        return
      }
      val first = send(7)
      waitUntil("TypeScript handler did not enter")(Files.exists(dir.resolve("entered")))
      try {
        first.get(250, TimeUnit.MILLISECONDS)
        throw new AssertionError("receipt arrived before the TypeScript ledger was released")
      } catch { case _: TimeoutException => () }
      Files.createFile(dir.resolve("release"))
      first.get(5, TimeUnit.SECONDS)
      send(3).get(5, TimeUnit.SECONDS)
      expectRejection(255, "ledger rejected 255")
      send(7).get(5, TimeUnit.SECONDS)
      println("JVM receipts: accepted=3 rejected=12 delayed=true")
    } finally {
      peer.shutdown().get(10, TimeUnit.SECONDS)
      system.terminate()
      Await.result(system.whenTerminated, 10.seconds)
    }
  }
}
