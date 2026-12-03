// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import java.nio.file.{Files, Paths, StandardCopyOption}
import java.util.concurrent.atomic.AtomicReference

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
    val box = DurableInbox.open(Paths.get(args(0)), root.resolve("inbox"), "cpp.test", "127.0.0.1:0",
      "/counter", root.resolve("tls"), Seq("spare.test", "rust.test"), Array[Byte](0), 1) { (state, message) =>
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
          require(message.sequence == (if (phase == "commit") 1L else 2L), "duplicate business invocation")
          if (phase == "commit") {
            touch("in-handler")
            until(Files.exists(root.resolve("disconnected")))
          }
          Array((state(0) + message.payload(0)).toByte)
      }
    }
    active.set(box)
    try {
      phase match {
        case "commit" => expectState(box, 0, 0)
        case "recover" => expectState(box, 7, 1)
        case "inspect" => expectState(box, 10, 2)
      }
      if (phase != "inspect") {
        val tmp = Files.writeString(root.resolve("port.tmp"), box.port.toString)
        Files.move(tmp, root.resolve("port"), StandardCopyOption.ATOMIC_MOVE)
        if (phase == "commit") {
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
    } finally box.close()
    if (phase == "recover") {
      require(Files.exists(root.resolve("callback-leaving")), "close returned before callback")
      (1 to 4).foreach(i => require(Files.exists(root.resolve(s"bad-${i}-called"))))
    }
    box.close()
    try { box.snapshot(); throw new AssertionError("snapshot after close") }
    catch { case e: DurableInbox.Failure => require(e.code == -2) }
  }
}
