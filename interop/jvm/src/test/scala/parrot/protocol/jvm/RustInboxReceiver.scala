// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import java.nio.file.{Files, Paths, StandardCopyOption}
import java.util.concurrent.atomic.AtomicReference
import io.opentelemetry.sdk.trace.SdkTracerProvider
import io.opentelemetry.sdk.trace.export.SimpleSpanProcessor
import io.opentelemetry.sdk.trace.samplers.Sampler

/** Receiver process driven by the Rust authenticated lost-receipt test. */
object RustInboxReceiver {
  def main(args: Array[String]): Unit = {
    val root = Paths.get(args(1))
    val phase = args(2)
    val active = new AtomicReference[DurableInbox]
    def touch(name: String): Unit = Files.write(root.resolve(name), Array.emptyByteArray)
    def until(condition: => Boolean): Unit = while (!condition) Thread.sleep(5)
    def expectState(box: DurableInbox, value: Int, revision: Long): Unit = {
      val snapshot = box.snapshot()
      require(snapshot.revision == revision && snapshot.state.sameElements(Array(value.toByte)),
        s"expected state=$value revision=$revision, got state=${snapshot.state.mkString(",")} revision=${snapshot.revision}")
    }
    val observer = Option.when(args.lift(3).contains("traced"))(new InboxTraceProbe(root, phase))
    val provider = observer.map(p => SdkTracerProvider.builder().setSampler(Sampler.alwaysOn())
      .addSpanProcessor(SimpleSpanProcessor.create(p)).build())
    val transition = (state: Array[Byte], message: DurableInbox.Message) => {
      observer.foreach(_.invoked(message, CausalTrace.current))
      if (message.source != "rust.test") {
        touch("guest-called")
        throw new AssertionError("unexpected sender")
      }
      require(message.typeKey == "counter:add" && message.payload.length == 1)
      message.session match {
        case "bad-transition" =>
          state(0) = 99
          touch(s"bad-${message.payload(0)}-called")
          message.payload(0) match {
            case 1 => null
            case 2 => Array[Byte](1, 2)
            case 3 => throw new IllegalArgumentException("business refusal")
            case 4 => throw new AssertionError("business error")
          }
        case "closing" =>
          try {
            active.get().close()
            throw new AssertionError("callback closed its worker")
          } catch { case _: IllegalStateException => () }
          expectState(active.get(), 10, 2)
          touch("closing-handler")
          until {
            try { active.get().snapshot(); false }
            catch { case e: DurableInbox.Failure if e.code == -2 => true }
          }
          touch("callback-leaving")
          null
        case "ledger" =>
          if (phase == "commit" || phase == "admit") {
            require(message.sequence == 1L)
            touch("in-handler")
            until(Files.exists(root.resolve("disconnected")))
            if (phase == "admit") {
              expectState(active.get(), 0, 0)
              Runtime.getRuntime.halt(86)
            }
          } else if (phase == "recover-admit" && message.sequence == 1L) {
            require(active.get() == null && !Files.exists(root.resolve("port")), "pending recovery ran after open")
          } else {
            require(message.sequence == 2L, "duplicate business invocation")
          }
          Array((state(0) + message.payload(0)).toByte)
      }
    }
    val library = Paths.get(args(0))
    val grants = Seq("spare.test", "rust.test")
    val box = provider match {
      case Some(p) => DurableInbox.openTraced(library, root.resolve("inbox"), "cpp.test", "127.0.0.1:0",
        "/counter", root.resolve("tls"), grants, Array[Byte](0), p.get("durable-inbox-test"), 1)(transition)
      case None => DurableInbox.open(library, root.resolve("inbox"), "cpp.test", "127.0.0.1:0",
        "/counter", root.resolve("tls"), grants, Array[Byte](0), 1)(transition)
    }
    active.set(box)
    try {
      phase match {
        case "commit" | "admit" => expectState(box, 0, 0)
        case "recover" | "recover-admit" => expectState(box, 7, 1)
        case "inspect" => expectState(box, 10, 2)
      }
      if (phase != "inspect") {
        val tmp = Files.writeString(root.resolve("port.tmp"), box.port.toString)
        Files.move(tmp, root.resolve("port"), StandardCopyOption.ATOMIC_MOVE)
        if (phase == "commit" || phase == "admit") {
          until(box.snapshot().revision == 1)
          expectState(box, 7, 1)
          Runtime.getRuntime.halt(86)
        }
        until(box.snapshot().revision >= 2)
        expectState(box, 10, 2)
        touch("checked-state")
        until(Files.exists(root.resolve("finish")))
        expectState(box, 10, 2)
      }
      require(!Files.exists(root.resolve("guest-called")))
    } finally { try box.close() finally provider.foreach(_.close()) }
    if (phase == "recover" || phase == "recover-admit") {
      require(Files.exists(root.resolve("callback-leaving")), "close returned before callback")
      (1 to 4).foreach(i => require(Files.exists(root.resolve(s"bad-${i}-called"))))
    }
    box.close()
    try { box.snapshot(); throw new AssertionError("snapshot after close") }
    catch { case e: DurableInbox.Failure => require(e.code == -2) }
  }
}
