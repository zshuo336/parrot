// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.fasterxml.jackson.databind.ObjectMapper
import io.opentelemetry.api.common.AttributeKey
import io.opentelemetry.sdk.common.CompletableResultCode
import io.opentelemetry.sdk.trace.data.SpanData
import io.opentelemetry.sdk.trace.export.SpanExporter
import java.io.FileOutputStream
import java.nio.file.Path
import java.util.Collection
import scala.jdk.CollectionConverters._

private[jvm] final class InboxTraceProbe(root: Path, phase: String) extends SpanExporter {
  private val json = new ObjectMapper()
  private def append(file: String, value: AnyRef): Unit = {
    val out = new FileOutputStream(root.resolve(s"$file-$phase.jsonl").toFile, true)
    try { out.write(json.writeValueAsBytes(value)); out.write('\n'); out.getFD.sync() }
    finally out.close()
  }
  def invoked(message: DurableInbox.Message, active: Option[CausalTrace.Parent]): Unit = {
    val row = json.createObjectNode().put("session", message.session).put("sequence", message.sequence)
      .put("payload", message.payload(0).toInt)
    active.foreach(id => row.put("trace", id.traceId).put("span", id.spanId))
    append("callback", row)
  }
  override def export(spans: Collection[SpanData]): CompletableResultCode = {
    spans.asScala.foreach { s =>
      append("sdk", json.createObjectNode().put("trace", s.getTraceId).put("span", s.getSpanId)
        .put("transaction", s.getParentSpanId).put("request", s.getAttributes.get(AttributeKey.stringKey("parrot.inbox.request_span")))
        .put("name", s.getName).put("status", s.getStatus.getStatusCode.toString))
    }
    CompletableResultCode.ofSuccess()
  }
  override def flush(): CompletableResultCode = CompletableResultCode.ofSuccess()
  override def shutdown(): CompletableResultCode = CompletableResultCode.ofSuccess()
}
