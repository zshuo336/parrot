// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import io.opentelemetry.api.common.Attributes
import io.opentelemetry.api.trace.SpanKind
import io.opentelemetry.context.Context
import io.opentelemetry.sdk.trace.data.LinkData
import io.opentelemetry.sdk.trace.samplers.{Sampler, SamplingResult}
import java.util.List

/** The Parrot trace-ID sampling rule for a host-owned OpenTelemetry provider. */
final class ParrotTraceSampler(samplePerMillion: Int) extends Sampler {
  require(samplePerMillion >= 0 && samplePerMillion <= 1000000, "samplePerMillion must be in 0..1000000")
  private val space = BigInt(1) << 56
  private val threshold = (space - space * samplePerMillion / 1000000).toLong

  override def shouldSample(parent: Context, traceId: String, name: String, kind: SpanKind,
                            attributes: Attributes, links: List[LinkData]): SamplingResult = {
    val low56 = java.lang.Long.parseLong(traceId, 18, 32, 16)
    if (low56 >= threshold) SamplingResult.recordAndSample() else SamplingResult.drop()
  }

  override def getDescription: String = s"ParrotTraceSampler($samplePerMillion/1000000)"
}
