// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import akka.actor.typed.ActorSystem
import akka.actor.typed.scaladsl.Behaviors
import java.nio.{ByteBuffer, ByteOrder}
import java.nio.file.{Files, Path, Paths}
import java.util.concurrent.{CompletableFuture, ExecutionException, TimeUnit, TimeoutException}
import scala.concurrent.Await
import scala.concurrent.duration._

object RustDeliverySender {
  private def awaitCondition(message: String)(condition: => Boolean): Unit = {
    val deadline = 6.seconds.fromNow
    while (!condition && deadline.hasTimeLeft()) Thread.sleep(5)
    require(condition, message)
  }

  private def fullRounds(transport: ParrotTransportExtension, port: Int, dir: Path): Unit = {
    val path = "/user/ledger"
    val key = "bin:u:Echo"
    val lanes = 8
    val body = 1 << 20
    val size = body - 28 - path.length - key.length
    val payloads = Vector.tabulate(lanes) { lane =>
      val bytes = Array.fill(size)((lane + 1).toByte)
      bytes(4) = lane.toByte
      bytes
    }
    val seconds = sys.env.getOrElse("PARROT_JVM_FULL_SECONDS", "0").toInt
    require(seconds >= 0 && seconds <= 3600)
    transport.registerTo("127.0.0.1", port, lanes.toLong * (body + 4))
    awaitCondition("full-frame connection did not negotiate completion")(transport.deliveryReady)
    val start = System.nanoTime()
    var rounds = 0
    var nextSample = 0L
    do {
      val calls = payloads.map { bytes =>
        ByteBuffer.wrap(bytes).order(ByteOrder.LITTLE_ENDIAN).putInt(rounds)
        transport.deliverWithAck(path, key, bytes, 10000)
      }
      if (rounds == 0) {
        awaitCondition("Rust did not enter first full delivery")(Files.exists(dir.resolve("entered-full")))
        require(!calls.exists(_.isDone), "receipt escaped the Rust ledger gate")
        val extra = transport.deliverWithAck(path, key, Array[Byte](99), 5000)
        try { extra.get(2, TimeUnit.SECONDS); throw new AssertionError("ninth delivery admitted") }
        catch { case e: ExecutionException =>
          require(e.getCause.isInstanceOf[DeliveryException] &&
            e.getCause.asInstanceOf[DeliveryException].code == WireFrame.ErrCode.Overloaded &&
            e.getCause.getMessage.contains("byte limit"), e.toString)
        }
        Files.createFile(dir.resolve("release-full"))
      }
      CompletableFuture.allOf(calls: _*).get(10, TimeUnit.SECONDS)
      rounds += 1
      val elapsed = (System.nanoTime() - start).nanos.toMillis
      if (elapsed >= nextSample && Files.isDirectory(Paths.get("/proc/self"))) {
        def rss(pid: Long): String = Files.readString(Paths.get(s"/proc/$pid/status")).linesIterator
          .find(_.startsWith("VmRSS:")).get.trim.split("\\s+")(1)
        val process = ProcessHandle.current()
        println(s"JVM-FULL-SAMPLE elapsed_ms=$elapsed rounds=$rounds jvm_rss_kib=${rss(process.pid())} rust_rss_kib=${rss(process.parent().get().pid())}")
        nextSample = elapsed + 5000
      }
    } while (rounds < 2 || System.nanoTime() - start < seconds.seconds.toNanos)
    val elapsed = (System.nanoTime() - start).nanos.toMillis
    println(s"""JVM-FULL-PASS {"rounds":$rounds,"lanes":$lanes,"body_bytes":$body,"payload_bytes":$size,"elapsed_ms":$elapsed}""")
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
      transport.shutdown().get(10, TimeUnit.SECONDS)
      val full = new ParrotTransportExtension(system, bridge, node, None,
        GatewayAskLimits(connectionRequests = 9), false, tls)
      try fullRounds(full, args(0).toInt, dir)
      finally full.shutdown().get(10, TimeUnit.SECONDS)
    } finally {
      transport.shutdown().get(10, TimeUnit.SECONDS)
      system.terminate()
      Await.result(system.whenTerminated, 10.seconds)
    }
  }
}
