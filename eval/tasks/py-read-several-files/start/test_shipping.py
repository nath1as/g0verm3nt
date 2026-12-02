import unittest
from decimal import Decimal

from shipping import shipping_cost


class ShippingTests(unittest.TestCase):
    def test_domestic_light(self):
        order = {"country": "US", "subtotal": "20.00", "items": [{"weight_kg": "0.5", "qty": 1}]}
        self.assertEqual(shipping_cost(order), Decimal("4.00"))

    def test_free_over_100(self):
        order = {"country": "DE", "subtotal": "100.00", "items": [{"weight_kg": "2", "qty": 1}]}
        self.assertEqual(shipping_cost(order), Decimal("0.00"))


if __name__ == "__main__":
    unittest.main()
