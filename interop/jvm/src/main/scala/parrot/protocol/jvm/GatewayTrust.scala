// SPDX-License-Identifier: AGPL-3.0-only
package parrot.protocol.jvm

import java.io.ByteArrayInputStream
import java.nio.charset.StandardCharsets
import java.security.{KeyFactory, KeyStore, Signature}
import java.security.cert._
import java.security.spec.{PKCS8EncodedKeySpec, PSSParameterSpec, MGF1ParameterSpec}
import java.util.{Base64, Date, EnumSet}
import javax.net.ssl.{CertPathTrustManagerParameters, TrustManagerFactory}
import javax.security.auth.x500.X500Principal
import scala.jdk.CollectionConverters._
import scala.util.Try

/** PKIX uses the gateway's CA bundle and local full CRLs in both TLS directions. */
private[jvm] object GatewayTrust {
  type Lists = Map[X500Principal, X509CRL]

  // Parse PEM framing separately so unknown or malformed items cannot silently
  // turn a CA plus CRL configuration into one that only checks the CA.
  private def pem(bytes: Array[Byte], labels: Set[String]): Vector[(String, Array[Byte])] = {
    val lines = new String(bytes, StandardCharsets.US_ASCII).linesIterator.map(_.trim).filter(_.nonEmpty).buffered
    val result = Vector.newBuilder[(String, Array[Byte])]
    var count = 0
    while (lines.hasNext) {
      count += 1
      require(count <= 128, "too many TLS material items")
      val begin = lines.next()
      val label = labels.find(l => begin == s"-----BEGIN $l-----").getOrElse(
        throw new IllegalArgumentException("unexpected TLS PEM item"))
      val end = s"-----END $label-----"
      val data = new StringBuilder
      while (lines.hasNext && lines.head != end) data.append(lines.next())
      require(data.nonEmpty && lines.hasNext && lines.next() == end, "incomplete TLS PEM item")
      result += label -> Base64.getDecoder.decode(data.result())
    }
    require(count > 0, "empty TLS PEM")
    result.result()
  }

  def chain(bytes: Array[Byte]): Vector[X509Certificate] = {
    val cf = CertificateFactory.getInstance("X.509")
    pem(bytes, Set("CERTIFICATE")).map { case (_, der) =>
      cf.generateCertificate(new ByteArrayInputStream(der)).asInstanceOf[X509Certificate]
    }
  }

  private def crlNumber(crl: X509CRL): Option[BigInt] =
    Option(crl.getExtensionValue("2.5.29.20")).map { der =>
      // RFC 5280 CRLNumber: an OCTET STRING wrapping a nonnegative DER INTEGER
      // of at most 20 octets. Both lengths therefore use the short form.
      require(der.length >= 5 && der.length <= 24 && der(0) == 4 && der(1) == der.length - 2 &&
        der(2) == 2 && der(3) == der.length - 4 && der(4) >= 0 &&
        (der.length == 5 || der(4) != 0 || der(5) < 0), "invalid CRL number")
      BigInt(der.drop(4))
    }

  def checkSuccessor(previous: Lists, replacement: Lists): Unit =
    previous.foreach { case (issuer, old) =>
      require(replacement.get(issuer).exists { next =>
        next == old || (!next.getThisUpdate.before(old.getThisUpdate) &&
          (crlNumber(old) match {
            case Some(n) => crlNumber(next).exists(_ > n)
            case None => next.getThisUpdate.after(old.getThisUpdate)
          }))
      }, "credential reload removed or rolled back an issuer CRL")
    }

  def load(bundle: Array[Byte], local: Vector[X509Certificate]): (TrustManagerFactory, Lists) = {
    val cf = CertificateFactory.getInstance("X.509")
    val (certItems, crlItems) = pem(bundle, Set("CERTIFICATE", "X509 CRL")).partition(_._1 == "CERTIFICATE")
    require(certItems.nonEmpty, "TLS trust bundle contains no certificates")
    val store = KeyStore.getInstance(KeyStore.getDefaultType)
    store.load(null, null)
    val roots = certItems.zipWithIndex.map { case ((_, der), i) =>
      val cert = cf.generateCertificate(new ByteArrayInputStream(der)).asInstanceOf[X509Certificate]
      store.setCertificateEntry(i.toString, cert)
      cert
    }
    val lists = crlItems.map { case (_, der) =>
      val crl = cf.generateCRL(new ByteArrayInputStream(der)).asInstanceOf[X509CRL]
      val now = new Date()
      require(!crl.getThisUpdate.after(now) && Option(crl.getNextUpdate).exists(_.after(now)) &&
        !crl.hasUnsupportedCriticalExtension && crl.getExtensionValue("2.5.29.27") == null &&
        crl.getExtensionValue("2.5.29.28") == null, "expected a current full CRL")
      crlNumber(crl)
      require((roots ++ local.tail).exists { issuer =>
        issuer.getSubjectX500Principal == crl.getIssuerX500Principal && issuer.getBasicConstraints >= 0 &&
          Option(issuer.getKeyUsage).forall(usage => usage.length > 6 && usage(6)) &&
          Try(crl.verify(issuer.getPublicKey)).isSuccess
      }, "unverified CRL signature")
      crl.getIssuerX500Principal -> crl
    }.toMap
    require(lists.size == crlItems.size, "duplicate CRL issuer")
    val factory = TrustManagerFactory.getInstance("PKIX")
    val params = new PKIXBuilderParameters(store, new X509CertSelector)
    params.setRevocationEnabled(lists.nonEmpty)
    if (lists.nonEmpty) {
      params.addCertStore(CertStore.getInstance("Collection", new CollectionCertStoreParameters(lists.values.toList.asJava)))
      val checker = CertPathValidator.getInstance("PKIX").getRevocationChecker.asInstanceOf[PKIXRevocationChecker]
      import PKIXRevocationChecker.Option.{NO_FALLBACK, PREFER_CRLS}
      checker.setOptions(EnumSet.of(PREFER_CRLS, NO_FALLBACK))
      params.addCertPathChecker(checker)
    }
    factory.init(new CertPathTrustManagerParameters(params))
    (factory, lists)
  }

  def privateKey(bytes: Array[Byte], leaf: X509Certificate): java.security.PrivateKey = {
    val items = pem(bytes, Set("PRIVATE KEY"))
    require(items.size == 1, "expected one PKCS#8 private key")
    val der = items.head._2
    try {
      val algorithm = leaf.getPublicKey.getAlgorithm
      val key = KeyFactory.getInstance(algorithm).generatePrivate(new PKCS8EncodedKeySpec(der))
      val name = algorithm match {
        case "EC" => "SHA256withECDSA"
        case "RSA" => "SHA256withRSA"
        case "DSA" => "SHA256withDSA"
        case other => other
      }
      val signer = Signature.getInstance(name)
      if (name == "RSASSA-PSS") signer.setParameter(new PSSParameterSpec("SHA-256", "MGF1", MGF1ParameterSpec.SHA256, 32, 1))
      signer.initSign(key)
      val challenge = leaf.getEncoded
      signer.update(challenge)
      val proof = signer.sign()
      signer.initVerify(leaf.getPublicKey)
      signer.update(challenge)
      require(signer.verify(proof), "TLS key and certificate do not match")
      key
    } finally java.util.Arrays.fill(der, 0.toByte)
  }
}
