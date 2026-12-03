// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.ActorSystem
import akka.actor.typed.scaladsl.Behaviors
import java.nio.file.{Files, Paths}
import java.util.concurrent.{CompletableFuture, ExecutionException, TimeUnit, TimeoutException}
import scala.concurrent.Await
import scala.concurrent.duration._

object RustDeliverySender {
  private def awaitCondition(message: String)(condition: => Boolean): Unit = {
    val deadline = 6.seconds.fromNow
    while (!condition && deadline.hasTimeLeft()) Thread.sleep(5)
    require(condition, message)
  }

  def main(args: Array[String]): Unit = {
    val dir = Paths.get(args(1))
    val node = "jvm.test"
    val tls = GatewayTls.fromEnvironment(node, Map(
      "PARROT_SECURITY_MODE" -> "mtls", "PARROT_TLS_PEER" -> "rust.test",
      "PARROT_TLS_CA" -> dir.resolve("ca.pem").toString,
      "PARROT_TLS_CERT" -> dir.resolve("cert.pem").toString,
      "PARROT_TLS_KEY" -> dir.resolve("key.pem").toString))
    val system = ActorSystem[Any](Behaviors.empty, "delivery")
    val bridge = system.systemActorOf(BridgeActor(_ => None), "bridge")
    val transport = new ParrotTransportExtension(system, bridge, node, None,
      GatewayAskLimits(connectionRequests = 1), false, tls)
    val path = "/user/ledger"
    val key = "bin:u:Echo"
    def send(value: Int, timeout: Long = 5000) =
      transport.deliverWithAck(path, key, Array(value.toByte), timeout)
    def rejected(call: CompletableFuture[Void], code: Int): Unit = {
      try { call.get(5, TimeUnit.SECONDS); throw new AssertionError("unexpected success") }
      catch { case e: ExecutionException =>
        require(e.getCause.isInstanceOf[DeliveryException] && e.getCause.asInstanceOf[DeliveryException].code == code, e.toString)
      }
    }
    def entered(value: Int): Unit = awaitCondition(s"Rust did not enter $value")(Files.exists(dir.resolve(s"entered-$value")))
    def release(value: Int): Unit = { Files.createFile(dir.resolve(s"release-$value")); () }
    try {
      transport.registerTo("127.0.0.1", args(0).toInt)
      awaitCondition("registration did not negotiate completion")(transport.deliveryReady)
      send(7).get(5, TimeUnit.SECONDS)
      rejected(transport.deliverWithAck("/user/other", key, Array[Byte](1), 5000), WireFrame.ErrCode.Forbidden)
      rejected(transport.deliverWithAck(path, "bin:unknown", Array[Byte](1), 5000), WireFrame.ErrCode.UnknownTypeKey)
      val first = send(11)
      entered(11)
      require(!first.isDone, "premature receipt")
      rejected(send(99), WireFrame.ErrCode.Overloaded)
      require(first.cancel(false))
      val second = send(3)
      release(11)
      entered(3)
      try { second.get(200, TimeUnit.MILLISECONDS); throw new AssertionError("late receipt completed the wrong call") }
      catch { case _: TimeoutException => () }
      release(3)
      second.get(5, TimeUnit.SECONDS)
      val slow = send(5, 1000)
      entered(5)
      try { slow.get(4, TimeUnit.SECONDS); throw new AssertionError("missing delivery timeout") }
      catch { case e: ExecutionException => require(e.getCause.isInstanceOf[TimeoutException]) }
      release(5)
      send(2).get(5, TimeUnit.SECONDS)
    } finally {
      transport.shutdown().get(10, TimeUnit.SECONDS)
      system.terminate()
      Await.result(system.whenTerminated, 10.seconds)
    }
  }
}
