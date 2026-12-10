package parrot.protocol.jvm

import org.scalatest.funsuite.AnyFunSuite

class SchemePathSpec extends AnyFunSuite {
  test("Parrot gateway path parsing accepts the three supported forms") {
    assert(ParrotServerHandler.actorPath("parrot://gw-1/jvm/user/echo") == "echo")
    assert(ParrotServerHandler.actorPath("/jvm/user/echo") == "echo")
    assert(ParrotServerHandler.actorPath("/user/echo") == "echo")
  }

  test("nested child paths preserve their relative segments") {
    assert(ParrotServerHandler.actorPath("parrot://gw-1/jvm/user/parent/child") == "parent/child")
  }
}
