import unittest
from decimal import Decimal

from shipping import shipping_cost


def order(country, subtotal, *items):
    return {"country": country, "subtotal": subtotal, "items": [{"weight_kg": w, "qty": q} for w, q in items]}


class ShippingTests(unittest.TestCase):
    def test_domestic_light(self):
        self.assertEqual(shipping_cost(order("US", "20.00", ("0.5", 1))), Decimal("4.00"))

    def test_free_over_100(self):
        self.assertEqual(shipping_cost(order("DE", "100.00", ("2", 1))), Decimal("0.00"))

    def test_weight_is_weight_times_quantity(self):
        # 0.4 kg x 3 = 1.2 kg: second band, europe
        self.assertEqual(shipping_cost(order("DE", "59.90", ("0.4", 3))), Decimal("14.00"))

    def test_band_limit_is_inclusive(self):
        self.assertEqual(shipping_cost(order("FR", "10.00", ("1", 1))), Decimal("9.00"))
        self.assertEqual(shipping_cost(order("FR", "10.00", ("5", 1))), Decimal("14.00"))

    def test_unknown_country_is_world_and_case_insensitive(self):
        self.assertEqual(shipping_cost(order("br", "10.00", ("3", 1))), Decimal("24.00"))
        self.assertEqual(shipping_cost(order("de", "10.00", ("0.2", 1))), Decimal("9.00"))

    def test_heavier_than_the_last_band(self):
        # 22.5 kg: last band world 48.00 + 0.50 x ceil(2.5) = 49.50
        self.assertEqual(shipping_cost(order("JP", "10.00", ("22.5", 1))), Decimal("49.50"))

    def test_remote_never_ships_free_and_has_a_surcharge(self):
        self.assertEqual(shipping_cost(order("GL", "250.00", ("0.5", 1))), Decimal("24.00"))
        self.assertEqual(shipping_cost(order("SJ", "10.00", ("5", 1))), Decimal("35.00"))

    def test_result_has_two_decimals(self):
        self.assertEqual(str(shipping_cost(order("US", "1.00", ("0.1", 1)))), "4.00")


if __name__ == "__main__":
    unittest.main()
