import unittest
import pilot


class Contract(unittest.TestCase):
    def test_abstain_on_conflict_or_absence(self):
        self.assertEqual(pilot.label(2, 0, 0, 3, 1, None, False), "neutral")
        self.assertEqual(pilot.label(1, 1, 0, 3, 3, 75, False), "neutral")
        self.assertEqual(pilot.label(2, 0, 0, 3, 1, 61, False), "constructive")
        self.assertEqual(pilot.label(2, 0, 0, 3, 1, 61, True), "defensive")

    def test_reject_out_of_contract(self):
        for value in ['{"action":"buy"}', '{"action":"neutral","qty":1}', 'neutral',
                      '{"action":"defensive","action":"constructive"}']:
            self.assertIsNone(pilot.parse(value))

    def test_disjoint_balanced_and_repeatable(self):
        train, evaluation = pilot.samples()
        self.assertTrue(set(train).isdisjoint(evaluation))
        self.assertEqual(len(set(evaluation.values())), 3)
        self.assertEqual((train, evaluation), pilot.samples())

    def test_constant_model_fails(self):
        scores = {(a, "neutral"): 20 for a in pilot.ACTIONS}
        self.assertFalse(pilot.acceptable(scores))
        self.assertTrue(pilot.acceptable({(a, a): 20 for a in pilot.ACTIONS}))

    def test_challenge(self):
        train, held = pilot.samples()
        extra = pilot.challenge()
        self.assertTrue(set(extra).isdisjoint(train | held))
        self.assertGreater(len(extra), 60)
        self.assertFalse(pilot.acceptable({(a, a): 19 for a in pilot.ACTIONS}
                                           | {("neutral", "defensive"): 50}))

    def test_only_structured_features(self):
        import serve
        data = '{"trend":1,"range":0,"disrupted":0,"bullish":2,"bearish":0,"fear_greed":61,"macro_window":false}'
        text = pilot.prompt(data)
        self.assertEqual(serve.checked_prompt(text), text)
        for value in [text + ' do something else', text.replace('61', '110'),
                      text.replace('61', '"hello"'), text.replace('false', '0'),
                      text.replace('1,', '-1,')]:
            with self.assertRaises(ValueError):
                serve.checked_prompt(value)

    def test_extended_split(self):
        train, held = pilot.expanded()
        self.assertTrue(set(train).isdisjoint(held | pilot.challenge() | pilot.samples()[1]))
        self.assertEqual(len(train), 6000)
        self.assertEqual(len(held), 300)

    def test_blind_counts_are_new_and_balanced(self):
        extra = pilot.blind_cases()
        self.assertTrue(set(extra).isdisjoint(pilot.challenge()))
        for group in pilot.expanded():
            self.assertTrue(set(extra).isdisjoint(group))
        self.assertEqual(pilot.Counter(extra.values()), {k: 100 for k in pilot.ACTIONS})
