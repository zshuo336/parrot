// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.opentelemetry.context.Context
import io.opentelemetry.sdk.trace.{ReadableSpan, ReadWriteSpan, SdkTracerProvider, SpanProcessor}
import io.opentelemetry.sdk.trace.samplers.Sampler
import org.scalatest.funsuite.AnyFunSuite

class InboxTraceIsolationSpec extends AnyFunSuite {
  for (fault <- Seq("start", "end")) {
    test(s"a failing SDK $fault hook leaves the inbox business outcome intact") {
      var faults = 0
      val processor = new SpanProcessor {
        private def fail(): Unit = { faults += 1; throw new IllegalStateException("test SDK fault") }
        override def isStartRequired: Boolean = fault == "start"
        override def isEndRequired: Boolean = fault == "end"
        override def onStart(parent: Context, span: ReadWriteSpan): Unit = fail()
        override def onEnd(span: ReadableSpan): Unit = fail()
      }
      val provider = SdkTracerProvider.builder().setSampler(Sampler.alwaysOn()).addSpanProcessor(processor).build()
      try {
        val parent = CausalTrace.Parent("07" * 16, "08" * 8)
        val run = (action: () => Int) => CausalTrace.inboxTransition(Some(parent -> ("09" * 8)),
          Some(provider.get("failure-test")), "/counter")(action())
        var calls = 0
        def invoked(): Unit = {
          calls += 1
          assert(CausalTrace.current.exists(_.traceId == parent.traceId))
        }
        assert(run(() => { invoked(); 0 }) == 0)
        assert(run(() => { invoked(); -1 }) == -1)
        val businessError = new IllegalArgumentException("business failure")
        val error = intercept[IllegalArgumentException](run(() => { invoked(); throw businessError }))
        assert(error eq businessError)
        assert(calls == 3 && faults == 3 && CausalTrace.current.isEmpty)
      } finally provider.close()
    }
  }
}
