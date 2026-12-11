// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import java.nio.file.{Files, Paths}
import java.util.concurrent.{CountDownLatch, FutureTask, TimeUnit, TimeoutException}

object RustOutboxSender {
  private def rejected(code: Int)(action: => Unit): Unit = {
    try { action; throw new AssertionError(s"expected outbox refusal $code") }
    catch { case e: DurableOutbox.Failure => require(e.code == code, e.toString) }
  }

  def main(args: Array[String]): Unit = {
    val library = Paths.get(args(0))
    val root = Paths.get(args(1))
    val peer = s"tcp://rust.test@127.0.0.1:${args(2)}"
    val phase = args(3)
    def open(session: String) = DurableOutbox.open(library, root.resolve("wal"), "reader.test", peer,
      "/user/counter", session, root.resolve("client-tls"))
    if (phase == "inspect") rejected(-1)(open("different-session").close())
    val box = open("ledger")
    def first(parent: CausalTrace.Parent): Long = CausalTrace.withParent(Some(parent)) {
      box.submit("first", "counter:add", Array[Byte](7))
    }
    val original = CausalTrace.Parent("0700" * 8, "0800" * 4)
    val retry = CausalTrace.Parent("1100" * 8, "1200" * 4)
    try {
      phase match {
        case "commit" =>
          require(first(original) == 1)
          try { box.waitForCommit(1, 150); throw new AssertionError("confirmed after receiver exited") }
          catch { case _: TimeoutException => () }
          require(box.status() == DurableOutbox.Status(1, 0))
          require(first(retry) == 1)
          Files.createFile(root.resolve("pending"))
          new CountDownLatch(1).await()
        case "recover" =>
          box.waitForCommit(1, 10000)
          require(first(retry) == 1)
          rejected(-5)(box.submit("first", "counter:add", Array[Byte](3)))
          require(box.submit("second", "counter:add", Array[Byte](3)) == 2)
          box.waitForCommit(2, 10000)
        case "inspect" => ()
      }
      require(box.status() == DurableOutbox.Status(2, 2))
      rejected(-1)(box.waitForCommit(3, 100))
    } finally box.close()
    box.close()
    rejected(-2)(box.status())
    if (phase == "inspect") {
      val offline = DurableOutbox.open(library, root.resolve("offline"), "reader.test", peer,
        "/user/counter", "offline", root.resolve("client-tls"))
      try {
        def invalid(action: => Unit): Unit = {
          try { action; throw new AssertionError("invalid argument reached native outbox") }
          catch { case _: IllegalArgumentException => () }
        }
        invalid(offline.submit("id\u0000suffix", "counter:add", Array.emptyByteArray))
        invalid(offline.waitForCommit(1, 1L << 32))
        val seq = offline.submit("一", "counter:add", Array[Byte](0, 7, 0))
        require(offline.submit("一", "counter:add", Array[Byte](0, 7, 0)) == seq)
        rejected(-5)(offline.submit("一", "counter:add", Array[Byte](0, 7, 1)))
        val waiter = new FutureTask[Unit](() => {
          try { offline.waitForCommit(seq, 2500); throw new AssertionError("offline commit") }
          catch { case _: TimeoutException => () }
        })
        val thread = new Thread(waiter)
        thread.start()
        val deadline = System.nanoTime() + TimeUnit.SECONDS.toNanos(2)
        while (!thread.getStackTrace.exists(_.getMethodName == "pl_outbox_wait")) {
          require(System.nanoTime() < deadline, "waiter did not enter native wait")
          Thread.sleep(5)
        }
        require(offline.status() == DurableOutbox.Status(1, 0))
        require(!waiter.isDone, "status waited behind the native receipt call")
        offline.close()
        // A joined wait may still be unwinding its Java stack.
        waiter.get(1, TimeUnit.SECONDS)
        rejected(-2)(offline.status())
      } finally offline.close()
    }
  }
}
