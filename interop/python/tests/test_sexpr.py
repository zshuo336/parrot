"""Unit & golden-vector tests for Parrot S-Expr 1.0 Python codec."""

from __future__ import annotations

from fractions import Fraction
from pathlib import Path
import unittest

from parrot_protocol import sexpr

GOLDEN_PATH = Path(__file__).resolve().parents[2] / "golden-vectors.sexp"


class TestSExprCodec(unittest.TestCase):
    def test_shared_golden_vectors(self) -> None:
        raw = GOLDEN_PATH.read_text(encoding="utf-8")
        parsed = sexpr.loads(raw)
        obj = sexpr.to_python(parsed)

        self.assertEqual(obj["spec"], "parrot-sexpr-1.0")
        scalars = obj["scalars"]
        self.assertIs(scalars["bool-t"], True)
        self.assertIs(scalars["bool-f"], False)
        self.assertEqual(scalars["int-pos"], 42)
        self.assertEqual(scalars["int-neg"], -1024)
        self.assertAlmostEqual(scalars["float-val"], 3.14159, places=6)
        self.assertEqual(scalars["str-esc"], 'line1\nline2\t"quoted"\\slash')
        self.assertEqual(scalars["sym-val"], "risk-check")
        self.assertIsNone(scalars["null-val"])

        cols = obj["collections"]
        self.assertEqual(cols["list-val"], [1, 2, 3])
        self.assertEqual(cols["empty-list"], [])
        self.assertEqual(cols["vec-val"], [10, 20, 30])
        self.assertEqual(cols["bytes-val"], bytes([0, 127, 255]))

        self.assertEqual(obj["fsm-fire"]["event"], "PAY")
        self.assertEqual(obj["fsm-fire"]["payload"]["amount"], 199)
        self.assertEqual(obj["eval-run"]["profile"], "L1-COMPUTE")

        # Round-trip dumps -> loads -> to_python
        re_encoded = sexpr.dumps(parsed)
        self.assertEqual(sexpr.to_python(sexpr.loads(re_encoded)), obj)

    def test_rationals_dicts_and_type_key_helpers(self) -> None:
        self.assertTrue(sexpr.is_datum_type_key("bin:merak.eval.Run#v1+datum"))
        self.assertFalse(sexpr.is_datum_type_key("bin:merak.eval.Run#v1"))
        self.assertEqual(
            sexpr.strip_datum_suffix("bin:merak.eval.Run#v1+datum"),
            "bin:merak.eval.Run#v1",
        )

        val = sexpr.loads("((price . 1/10) (delta . -3/4))")
        self.assertEqual(sexpr.to_python(val), {"price": Fraction(1, 10), "delta": Fraction(-3, 4)})
        dumped = sexpr.dumps({"price": Fraction(1, 10), "bytes": b"\x01\x02", "ok": True})
        self.assertIn("(price . 1/10)", dumped)
        self.assertIn("#vu8(1 2)", dumped)
        self.assertEqual(
            sexpr.to_python(sexpr.loads(dumped)),
            {"price": Fraction(1, 10), "bytes": b"\x01\x02", "ok": True},
        )

    def test_security_limits_and_malformed_rejections(self) -> None:
        # Rejects cyclic datum labels (#0= / #0#)
        with self.assertRaises(sexpr.SExprError):
            sexpr.loads("#0=(1 . #0#)")

        # Rejects excessive nesting (> 64)
        deep = "(" * 70 + "1" + ")" * 70
        with self.assertRaises(sexpr.SExprError):
            sexpr.loads(deep)

        # Rejects oversized payload
        with self.assertRaises(sexpr.SExprError):
            sexpr.loads("a" * 100, max_bytes=32)

        # Rejects out-of-range bytevector element, trailing tokens, unterminated comments/strings
        for bad in [
            "#vu8(256)",
            "#vu8(-1)",
            "(1 2) extra",
            "#| unterminated",
            '"unterminated',
            ")",
            "(. 1)",
        ]:
            with self.assertRaises(sexpr.SExprError, msg=bad):
                sexpr.loads(bad)


if __name__ == "__main__":
    unittest.main()
