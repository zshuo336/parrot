"""Consumers can resolve SDK signatures on the minimum supported interpreter."""
from typing import Optional, get_type_hints
import unittest

from parrot_protocol import admin_v2, ray_gw


class SdkAnnotationsTest(unittest.TestCase):
    def test_gateway_configuration(self):
        hints = get_type_hints(ray_gw.serve)
        self.assertEqual(hints["ray_kwargs"], Optional[dict])
        self.assertEqual(hints["parrot_addr"], Optional[str])
        self.assertEqual(get_type_hints(ray_gw.main)["ray_kwargs"], Optional[dict])
        self.assertEqual(get_type_hints(ray_gw.RayAdminExecutor.__init__)["state"],
                         Optional[ray_gw.RayAdminState])

    def test_optional_wire_payload(self):
        self.assertEqual(get_type_hints(admin_v2.put_opt_bytes)["b"], Optional[bytes])
        self.assertEqual(get_type_hints(admin_v2.read_opt_bytes)["return"],
                         tuple[Optional[bytes], int])
