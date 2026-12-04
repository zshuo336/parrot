// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.fasterxml.jackson.databind.ObjectMapper
import com.fasterxml.jackson.databind.node.ObjectNode
import io.opentelemetry.sdk.common.CompletableResultCode
import io.opentelemetry.sdk.trace.data.SpanData
import io.opentelemetry.sdk.trace.export.SpanExporter
import java.io.FileOutputStream
import java.net.Socket
import java.nio.file.{Files, Path}
import java.util.Collection
import scala.concurrent.{Await, Promise}
import scala.concurrent.duration._
import scala.jdk.CollectionConverters._
import BridgeActor.BridgeAsk

private[jvm] object ReceiverExitProbe {
  def requestReceipt(request: BridgeAsk): ObjectNode = {
    val receipt = new ObjectMapper().createObjectNode()
    request.traceParent match {
      case Some(value) => receipt.put("parent_trace", value.traceId); receipt.put("parent_span", value.spanId)
      case None => receipt.putNull("parent_trace"); receipt.putNull("parent_span")
    }
    CausalTrace.current match {
      case Some(value) => receipt.put("trace", value.traceId); receipt.put("span", value.spanId)
      case None => receipt.putNull("trace"); receipt.putNull("span")
    }
    receipt.put("payload", java.util.HexFormat.of().formatHex(request.payload))
  }
}

/** The external peer persists each SDK span before acknowledging it on the same stream. */
private[jvm] final class ReceiverExitProbe(directory: Path, phase: String, port: Int) extends SpanExporter {
  require(Set("reply", "kill-before", "kill-after", "graceful").contains(phase))
  private val json = new ObjectMapper()
  private val socket = new Socket("127.0.0.1", port)
  socket.setSoTimeout(10000)

  override def export(spans: Collection[SpanData]): CompletableResultCode = {
    spans.asScala.foreach { span =>
      val row = json.createObjectNode().put("trace", span.getTraceId)
        .put("span", span.getSpanId).put("parent_span", span.getParentSpanId)
      socket.getOutputStream.write(json.writeValueAsBytes(row))
      socket.getOutputStream.write('\n')
      socket.getOutputStream.flush()
      require(socket.getInputStream.read() == 1, "collector did not acknowledge a persisted span")
    }
    CompletableResultCode.ofSuccess()
  }
  override def flush(): CompletableResultCode = CompletableResultCode.ofSuccess()
  override def shutdown(): CompletableResultCode = { socket.close(); CompletableResultCode.ofSuccess() }

  def handle(receipt: ObjectNode): Unit = {
    def journal(event: String): Unit = {
      val entry = receipt.deepCopy[ObjectNode]().put("event", event)
      val out = new FileOutputStream(directory.resolve("business.jsonl").toFile, true)
      try {
        out.write(json.writeValueAsBytes(entry))
        out.write('\n')
        out.getFD.sync()
      } finally out.close()
    }
    def barrier(): Unit = {
      Files.createFile(directory.resolve("barrier"))
      // A missing kill must fail the case, never become permission to reply.
      Await.result(Promise[Unit]().future, 30.seconds)
    }
    val subject = receipt.get("payload").asText() == "07"
    journal("entered")
    if (subject && phase == "graceful") {
      Files.createFile(directory.resolve("barrier"))
      val deadline = 15.seconds.fromNow
      while (!Files.exists(directory.resolve("release"))) {
        require(deadline.hasTimeLeft(), "caller never released business commit")
        Thread.sleep(5)
      }
    }
    if (subject && phase == "kill-before") barrier()
    journal("committed")
    if (subject && phase == "kill-after") barrier()
  }
}
