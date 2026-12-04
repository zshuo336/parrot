// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.sun.net.httpserver.{HttpExchange, HttpServer}
import io.opentelemetry.sdk.common.CompletableResultCode
import io.opentelemetry.sdk.trace.data.SpanData
import io.opentelemetry.sdk.trace.export.SpanExporter
import java.net.{InetSocketAddress, URI}
import java.net.http.{HttpClient, HttpRequest, HttpResponse}
import java.nio.charset.StandardCharsets.UTF_8
import java.util.Collection
import java.util.concurrent.{CountDownLatch, LinkedBlockingQueue, TimeUnit}
import java.util.concurrent.atomic.AtomicReference
import scala.jdk.CollectionConverters._

/** Sends completed SDK spans to an HTTP peer whose response is controlled by the test. */
final class BatchReceiptCollector extends SpanExporter {
  private val requests = new LinkedBlockingQueue[HttpExchange]()
  private val server = HttpServer.create(new InetSocketAddress("127.0.0.1", 0), 8)
  server.createContext("/spans", exchange => requests.add(exchange))
  server.start()
  private val uri = URI.create(s"http://127.0.0.1:${server.getAddress.getPort}/spans")
  private val client = HttpClient.newBuilder().version(HttpClient.Version.HTTP_1_1).build()
  val worker = new AtomicReference[Thread]()
  val stopping = new CountDownLatch(1)
  val retire = new CompletableResultCode()

  override def export(spans: Collection[SpanData]): CompletableResultCode = {
    worker.set(Thread.currentThread())
    val body = spans.asScala.map(s => s"${s.getTraceId} ${s.getSpanId} ${s.getParentSpanId}").mkString("\n")
    val request = HttpRequest.newBuilder(uri).POST(HttpRequest.BodyPublishers.ofString(body)).build()
    val result = new CompletableResultCode()
    client.sendAsync(request, HttpResponse.BodyHandlers.discarding()).whenComplete { (response, error) =>
      if (error == null && response.statusCode() == 200) result.succeed() else result.fail()
    }
    result
  }
  def receive(expected: String): HttpExchange = {
    val exchange = requests.poll(5, TimeUnit.SECONDS)
    require(exchange != null, s"collector did not receive $expected")
    val actual = new String(exchange.getRequestBody.readAllBytes(), UTF_8)
    require(actual == expected, s"collector received $actual, expected $expected")
    exchange
  }
  def reply(exchange: HttpExchange, status: Int): Unit = {
    exchange.sendResponseHeaders(status, -1)
    exchange.close()
  }
  override def flush(): CompletableResultCode = CompletableResultCode.ofSuccess()
  override def shutdown(): CompletableResultCode = { stopping.countDown(); retire }
  def closeResources(): Unit = {
    retire.succeed()
    server.stop(0)
    client.shutdownNow()
  }
}
