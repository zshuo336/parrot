// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import com.fasterxml.jackson.core.JsonParser
import com.fasterxml.jackson.databind.{DeserializationFeature, ObjectMapper}
import io.netty.channel.socket.SocketChannel
import io.netty.handler.ssl.{ClientAuth, SslContext, SslContextBuilder, SslHandler, SslProvider}
import io.netty.util.AttributeKey
import java.nio.charset.StandardCharsets
import java.nio.file.{Files, Path}
import java.security.cert.X509Certificate
import javax.net.ssl.X509TrustManager
import javax.naming.ldap.LdapName
import scala.jdk.CollectionConverters._
import scala.util.Using

/** Immutable TLS contexts and authorization rules shared by a gateway's channels. */
final class GatewayTls private (
    server: SslContext, client: SslContext, val expectedPeer: Option[String],
    actors: Option[Map[String, Set[String]]], admins: Set[String],
    private[jvm] val node: String, private[jvm] val crls: GatewayTrust.Lists,
    local: Vector[X509Certificate], trust: X509TrustManager
) {
  private[jvm] def checkLocalUsage(outbound: Boolean): Unit = {
    local.head.checkValidity()
    if (outbound) trust.checkClientTrusted(local.toArray, local.head.getPublicKey.getAlgorithm)
    else trust.checkServerTrusted(local.toArray, "UNKNOWN")
  }

  private[jvm] def install(channel: SocketChannel, target: Option[(String, Int)]): Unit = {
    val ssl = target match {
      case Some((host, port)) =>
        val name = expectedPeer.getOrElse(host)
        val handler = client.newHandler(channel.alloc(), name, port)
        val engine = handler.engine()
        val parameters = engine.getSSLParameters
        parameters.setEndpointIdentificationAlgorithm("HTTPS")
        engine.setSSLParameters(parameters)
        handler
      case None => server.newHandler(channel.alloc())
    }
    channel.attr(GatewayTls.Policy).set(this)
    channel.pipeline().addLast(ssl)
  }

  private[jvm] def permitsActor(path: String, peer: String, hops: Int): Boolean =
    actors.forall(rules => hops == 0 && rules.get("/user/" + path).exists(_.contains(peer)))
  private[jvm] def permitsAdmin(peer: String): Boolean = admins.contains(peer)
}

object GatewayTls {
  private[jvm] val Policy = AttributeKey.valueOf[GatewayTls]("parrot.jvm.gatewayTls")

  private def validNode(value: String): Boolean = value.nonEmpty &&
    value.getBytes(StandardCharsets.UTF_8).length <= 65535 &&
    !value.exists(c => c.isWhitespace || Character.isSpaceChar(c) || Character.isISOControl(c) || "/@?#".contains(c))

  private def attributes(cert: X509Certificate, name: String): Vector[AnyRef] =
    new LdapName(cert.getSubjectX500Principal.getName).getRdns.asScala.toVector.flatMap { rdn =>
      Option(rdn.toAttributes.get(name)).toVector.flatMap(_.getAll.asScala)
    }

  private def requireIdentity(cert: X509Certificate, name: String, role: Int): Unit = {
    require(validNode(name) && attributes(cert, "CN") == Vector(name), "certificate and node identity differ")
    if (role != 0) {
      val grant = Vector("normal", "hub", "border", "directory")(role)
      require(attributes(cert, "OU").contains("parrot-role:" + grant), "certificate lacks topology role")
    }
  }

  private[jvm] def verifyWire(ssl: SslHandler, name: String, role: Int): Unit = {
    val leaf = ssl.engine().getSession.getPeerCertificates.head.asInstanceOf[X509Certificate]
    requireIdentity(leaf, name, role)
  }

  private[jvm] def verifyServer(ssl: SslHandler): Unit = {
    val engine = ssl.engine()
    val name = engine.getPeerHost
    verifyWire(ssl, name, 0)
    // JSSE's HTTPS check permits a CN fallback for DNS. Parrot requires a SAN.
    val kind = if (io.netty.util.NetUtil.isValidIpV4Address(name) || io.netty.util.NetUtil.isValidIpV6Address(name)) 7 else 2
    val leaf = engine.getSession.getPeerCertificates.head.asInstanceOf[X509Certificate]
    require(Option(leaf.getSubjectAlternativeNames).exists(_.asScala.exists(_.get(0) == Integer.valueOf(kind))),
      "server certificate lacks a subject alternative name for the endpoint")
  }

  private def actorRules(json: String): Map[String, Set[String]] = {
    val mapper = new ObjectMapper().enable(JsonParser.Feature.STRICT_DUPLICATE_DETECTION)
      .enable(DeserializationFeature.FAIL_ON_TRAILING_TOKENS)
    val root = mapper.readTree(json)
    require(root != null && root.isObject, "actor ACL must be a JSON object")
    root.fields().asScala.map { entry =>
      val path = entry.getKey
      require(path.startsWith("/user/") && path.getBytes(StandardCharsets.UTF_8).length <= 4096 &&
        !path.exists(c => Character.isISOControl(c) || c == '?' || c == '#') &&
        path.drop(1).split("/", -1).forall(s => s.nonEmpty && s != "." && s != ".."), "invalid actor ACL path")
      require(entry.getValue.isArray, "actor ACL grant must be an array")
      val nodes = entry.getValue.elements().asScala.map { value =>
        require(value.isTextual && validNode(value.textValue()), "invalid actor ACL principal")
        value.textValue()
      }.toSet
      path -> nodes
    }.toMap
  }

  def fromEnvironment(node: String, env: Map[String, String] = sys.env): Option[GatewayTls] = {
    val options = Seq("PARROT_TLS_CA", "PARROT_TLS_CERT", "PARROT_TLS_KEY", "PARROT_TLS_PEER",
      "PARROT_JVM_ACTOR_ACL", "PARROT_ADMIN_NODES", "PARROT_TLS_REQUIRE_CRL")
    env.get("PARROT_SECURITY_MODE") match {
      case None | Some("insecure-development") =>
        require(!options.exists(env.contains), "JVM gateway security options require PARROT_SECURITY_MODE=mtls")
        None
      case Some("mtls") =>
        def read(key: String): Array[Byte] = {
          val filename = env.getOrElse(key, throw new IllegalArgumentException("missing " + key))
          val bytes = Using.resource(Files.newInputStream(Path.of(filename)))(_.readNBytes(1024 * 1024 + 1))
          require(bytes.nonEmpty && bytes.length <= 1024 * 1024, "invalid TLS material size for " + key)
          bytes
        }
        val ca = read("PARROT_TLS_CA")
        val chain = GatewayTrust.chain(read("PARROT_TLS_CERT"))
        val leaf = chain.head
        requireIdentity(leaf, node, 0)
        val peer = env.get("PARROT_TLS_PEER")
        require(peer.forall(validNode), "invalid expected TLS peer")
        val actors = env.get("PARROT_JVM_ACTOR_ACL").map(actorRules)
        val admins = env.get("PARROT_ADMIN_NODES").filter(_.trim.nonEmpty)
          .map(_.split(",", -1).map(_.trim).toSet).getOrElse(Set.empty[String])
        require(admins.forall(validNode), "invalid administrator identity")
        val key = read("PARROT_TLS_KEY")
        try {
          val (trust, crls) = GatewayTrust.load(ca, chain)
          env.get("PARROT_TLS_REQUIRE_CRL") match {
            case None | Some("false") => ()
            case Some("true") => require(crls.nonEmpty, "required CRL missing from trust bundle")
            case _ => throw new IllegalArgumentException("PARROT_TLS_REQUIRE_CRL expects true or false")
          }
          val privateKey = GatewayTrust.privateKey(key, leaf)
          def build(builder: SslContextBuilder) = builder.sslProvider(SslProvider.JDK)
            .protocols("TLSv1.3", "TLSv1.2").trustManager(trust).build()
          Some(new GatewayTls(
            build(SslContextBuilder.forServer(privateKey, chain: _*).clientAuth(ClientAuth.REQUIRE)),
            build(SslContextBuilder.forClient().keyManager(privateKey, chain: _*)), peer, actors, admins, node, crls,
            chain, trust.getTrustManagers.collectFirst { case manager: X509TrustManager => manager }.get))
        } finally java.util.Arrays.fill(key, 0.toByte)
      case Some(_) => throw new IllegalArgumentException("unsupported JVM gateway security mode")
    }
  }
}
