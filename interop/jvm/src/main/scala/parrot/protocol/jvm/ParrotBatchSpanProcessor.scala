// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.opentelemetry.context.Context
import io.opentelemetry.sdk.common.CompletableResultCode
import io.opentelemetry.sdk.trace.{ReadableSpan, ReadWriteSpan, SpanProcessor}
import io.opentelemetry.sdk.trace.data.SpanData
import io.opentelemetry.sdk.trace.export.{BatchSpanProcessor, SpanExporter}
import java.time.Duration
import java.util.{Collection, Objects}
import scala.util.control.NonFatal

object ParrotBatchSpanProcessor {
  final case class Receipt(offered: Long, rejected: Long, submitted: Long, exported: Long, failed: Long) {
    def waiting: Long = offered - rejected - submitted
    def awaitingConfirmation: Long = submitted - exported - failed
    def pending: Long = waiting + awaitingConfirmation
  }
}

/** Host-owned SDK processor. A sampled span occupies capacity until the exporter's result settles. */
final class ParrotBatchSpanProcessor(exporter: SpanExporter, maxPendingSpans: Int, maxExportBatchSize: Int,
                                     scheduleDelay: Duration = Duration.ofSeconds(5),
                                     exporterTimeout: Duration = Duration.ofSeconds(30)) extends SpanProcessor {
  Objects.requireNonNull(exporter)
  require(maxPendingSpans > 0 && maxExportBatchSize > 0 && maxExportBatchSize <= maxPendingSpans)

  private val lock = new Object
  private var offered, rejected, submitted, exported, failed = 0L
  private var closing = false
  private val retirement = new CompletableResultCode()

  def receipt: ParrotBatchSpanProcessor.Receipt = lock.synchronized {
    ParrotBatchSpanProcessor.Receipt(offered, rejected, submitted, exported, failed)
  }

  private val countedExporter = new SpanExporter {
    override def export(spans: Collection[SpanData]): CompletableResultCode = {
      val count = spans.size().toLong // The SDK reuses the collection after its own timeout.
      lock.synchronized { submitted += count }
      val result = try Objects.requireNonNull(exporter.export(spans))
                   catch { case NonFatal(error) => CompletableResultCode.ofExceptionalFailure(error) }
      result.whenComplete(() => lock.synchronized {
        if (result.isSuccess) exported += count else failed += count
      })
    }
    override def flush(): CompletableResultCode = exporter.flush()
    override def shutdown(): CompletableResultCode = exporter.shutdown()
  }
  private val delegate = BatchSpanProcessor.builder(countedExporter)
    .setMaxQueueSize(maxPendingSpans).setMaxExportBatchSize(maxExportBatchSize)
    .setScheduleDelay(scheduleDelay).setExporterTimeout(exporterTimeout).build()

  override def isStartRequired: Boolean = false
  override def onStart(context: Context, span: ReadWriteSpan): Unit = ()
  override def isEndRequired: Boolean = true
  override def onEnd(span: ReadableSpan): Unit =
    if (span != null && span.getSpanContext.isSampled) lock.synchronized {
      val alreadyPending = offered - rejected - exported - failed
      offered += 1
      if (closing || alreadyPending >= maxPendingSpans) rejected += 1
      else delegate.onEnd(span)
    }

  override def forceFlush(): CompletableResultCode = lock.synchronized {
    if (closing) retirement else delegate.forceFlush()
  }

  override def shutdown(): CompletableResultCode = {
    val initiate = lock.synchronized {
      val first = !closing
      closing = true
      first
    }
    if (initiate) {
      try {
        val result = delegate.shutdown()
        result.whenComplete(() =>
          if (result.isSuccess) retirement.succeed()
          else if (result.getFailureThrowable != null) retirement.failExceptionally(result.getFailureThrowable)
          else retirement.fail())
      } catch { case NonFatal(error) => retirement.failExceptionally(error) }
    }
    retirement
  }
}
