import unittest
from research.market_lab import catalog


class MarketCatalogTests(unittest.TestCase):
    def test_gbp_only_separate_membership(self):
        self.assertEqual(catalog.select("original"), ("BTC/GBP", "ETH/GBP"))
        self.assertEqual(catalog.select("core"), ("BTC/GBP", "ETH/GBP", "SOL/GBP", "XRP/GBP"))
        self.assertEqual(len(catalog.select("extended")), 10)
        self.assertEqual(len(catalog.select("broad")), 24)
        self.assertTrue(catalog.MARKETS["AVAX/GBP"]["unavailable"])
        self.assertNotIn("AVAX/GBP", catalog.eligible())
        self.assertEqual(len(catalog.eligible()), 23)
        self.assertEqual(catalog.eligible()["DOGE/GBP"], "XDGGBP")
        self.assertEqual(catalog.eligible()["BTC/GBP"], "XBTGBP")
        self.assertTrue(all(name.endswith("/GBP") for name in catalog.eligible()))

    def test_manual_membership_is_a_filter(self):
        self.assertEqual(catalog.select("core", "SOL/GBP, BTC/GBP"), ("BTC/GBP", "SOL/GBP"))
        for bad in ("", "BTC/USD", "SOL/GBP,SOL/GBP", "XBT/GBP", "btc/gbp", "DOGE/GBP", "BTC/GBP,"):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                catalog.select("core", bad)
        with self.assertRaises(ValueError):
            catalog.select("unlisted")

    def test_research_charges_track_the_reviewed_venue(self):
        self.assertGreater(catalog.FEE, 0)
        self.assertGreater(catalog.SLIPPAGE, 0)
        with self.assertRaises(ValueError):
            catalog.costs(b"venues: {}")
