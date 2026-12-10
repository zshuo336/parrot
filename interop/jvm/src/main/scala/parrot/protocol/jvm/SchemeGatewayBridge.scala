package parrot.protocol.jvm

import akka.actor.typed.{ActorSystem, Extension, ExtensionId}

/** Per-gateway services available to deployed Scheme actors. Components are
  * loaded by AdminPort and therefore cannot receive constructor arguments.
  */
final class SchemeGatewayBridge extends Extension {
  @volatile private var configured: Option[SchemeGatewayBridge.Value] = None

  def configure(port: parrot.lang.scheme.akka.SchemeParrotPort, localNode: String): Unit = synchronized {
    require(port != null && localNode != null && localNode.nonEmpty, "invalid Scheme gateway binding")
    configured = Some(SchemeGatewayBridge.Value(port, localNode))
  }

  def current: Option[SchemeGatewayBridge.Value] = configured
}

object SchemeGatewayBridge extends ExtensionId[SchemeGatewayBridge] {
  final case class Value(port: parrot.lang.scheme.akka.SchemeParrotPort, localNode: String)

  override def createExtension(system: ActorSystem[_]): SchemeGatewayBridge = new SchemeGatewayBridge
}
