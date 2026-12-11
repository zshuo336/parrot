// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.opentelemetry.sdk.common.CompletableResultCode
import io.opentelemetry.sdk.trace.SdkTracerProvider
import io.opentelemetry.sdk.trace.data.SpanData
import io.opentelemetry.sdk.trace.export.SpanExporter
import java.time.Duration
import java.util.Collection
import java.util.concurrent.{Callable, CountDownLatch, Executors, LinkedBlockingQueue, TimeUnit}
import java.util.concurrent.atomic.AtomicBoolean
import org.scalatest.funsuite.AnyFunSuite
import scala.jdk.CollectionConverters._

class ParrotBatchSpanProcessorSpec extends AnyFunSuite {
  test("concurrent SDK span ends share a hard pending limit across export timeouts") {
    val batches = new LinkedBlockingQueue[(Vector[String], CompletableResultCode)]()
    val throwOnExport = new AtomicBoolean(false)
    val exporter = new SpanExporter {
      override def export(spans: Collection[SpanData]): CompletableResultCode = {
        if (throwOnExport.get()) throw new IllegalStateException("export failed")
        val result = new CompletableResultCode()
        batches.add((spans.asScala.map(_.getSpanId).toVector, result))
        result
      }
      override def flush(): CompletableResultCode = CompletableResultCode.ofSuccess()
      override def shutdown(): CompletableResultCode = CompletableResultCode.ofSuccess()
    }
    val processor = new ParrotBatchSpanProcessor(exporter, 3, 2, Duration.ofSeconds(10), Duration.ofMillis(100))
    val provider = SdkTracerProvider.builder().addSpanProcessor(processor).build()
    val tracer = provider.get("concurrent-batch")
    val pool = Executors.newFixedThreadPool(8)
    val start = new CountDownLatch(1)
    try {
      val sends = (1 to 48).map { _ => pool.submit(new Callable[String] {
        override def call(): String = {
          start.await()
          val span = tracer.spanBuilder("work").startSpan()
          span.end()
          span.getSpanContext.getSpanId
        }
      }) }
      start.countDown()
      val ids = sends.map(_.get(5, TimeUnit.SECONDS)).toSet
      assert(ids.size == 48)
      assert(processor.forceFlush().join(5, TimeUnit.SECONDS).isSuccess)
      assert(processor.receipt == ParrotBatchSpanProcessor.Receipt(48, 45, 3, 0, 0))
      val received = batches.iterator().asScala.toVector
      val actual = received.flatMap(_._1)
      assert(actual.size == 3 && actual.distinct.size == 3 && actual.forall(ids.contains))
      assert(received.exists(_._1.size == 2))
      received.foreach(_._2.succeed())
      assert(processor.receipt.pending == 0)
      throwOnExport.set(true)
      tracer.spanBuilder("export-exception").startSpan().end()
      assert(processor.forceFlush().join(5, TimeUnit.SECONDS).isSuccess)
      assert(processor.receipt == ParrotBatchSpanProcessor.Receipt(49, 45, 4, 3, 1))
    } finally {
      start.countDown()
      pool.shutdownNow()
      provider.close()
    }
  }
}
