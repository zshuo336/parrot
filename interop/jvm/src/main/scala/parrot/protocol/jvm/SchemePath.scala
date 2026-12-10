package parrot.protocol.jvm

/** Classifies a Scheme-visible actor address before a call reaches BridgeActor or Wire. */
object SchemePath {
  sealed trait Route
  final case class Local(actorPath: String) extends Route
  final case class Remote(node: String, parrotPath: String, actorPath: String) extends Route

  def classify(value: String, localNode: String): Either[String, Route] = {
    if (value == null || value.isEmpty || value.length > 1024) Left("invalid actor path")
    else if (value.startsWith("parrot://")) {
      val authority = value.stripPrefix("parrot://")
      val slash = authority.indexOf('/')
      if (slash <= 0) Left("remote path requires a node and an actor path")
      else {
        val node = authority.substring(0, slash)
        val suffix = authority.substring(slash)
        val path = ParrotServerHandler.actorPath(suffix)
        if (node == localNode) Right(Local(path))
        else if (path.isEmpty) Left("remote path has no actor")
        else Right(Remote(node, "/jvm/user/" + path, path))
      }
    } else {
      val path = ParrotServerHandler.actorPath(value)
      if (path.isEmpty) Left("local path has no actor")
      else Right(Local(path))
    }
  }

  def gatewayPath(actorPath: String): String = {
    val relative = actorPath.stripPrefix("/user/")
    if (relative.isEmpty) "/jvm/user" else "/jvm/user/" + relative
  }
}
