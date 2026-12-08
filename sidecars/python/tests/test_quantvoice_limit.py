"""QuantVoice: a take that reaches the length limit ends there and says so."""
import threading
import time
import unittest
from unittest.mock import patch

import numpy as np

from quantvoice import engine


class TakeLimitTests(unittest.TestCase):
    def setUp(self):
        self.events = []
        self.finals = []
        self.done = threading.Event()
        limit = patch.object(engine, "MAX_RECORD_SEC", 1)
        limit.start()
        self.addCleanup(limit.stop)
        self.eng = engine.Engine(lambda method, params: self.events.append((method, params)))
        self.eng.live = False
        no_audio = patch.object(engine.Recorder, "start", lambda rec: None)
        no_audio.start()
        self.addCleanup(no_audio.stop)
        self.eng._resolve_input = lambda: None

        def final(audio, gen):
            self.finals.append((audio.size, gen))
            self.done.set()

        self.eng._final = final

    def feed(self, seconds):
        block = np.zeros((engine.BLOCK, 1), dtype=np.float32)
        for _ in range(int(seconds * engine.SAMPLE_RATE / engine.BLOCK) + 1):
            rec = self.eng._rec
            if rec is None:
                return
            rec._callback(block, engine.BLOCK, None, None)

    def test_a_take_ends_at_the_limit_and_says_why(self):
        self.eng.start({})
        self.feed(3)

        self.assertTrue(self.done.wait(5), "the take was transcribed")
        self.assertIsNone(self.eng._rec, "the take is over")
        self.assertEqual(len(self.finals), 1)
        self.assertGreaterEqual(self.finals[0][0], engine.SAMPLE_RATE)
        states = [p for m, p in self.events if m == "state" and p.get("ended") == "limit"]
        self.assertEqual(len(states), 1, self.events)
        self.assertEqual(states[0]["phase"], "transcribing")
        self.assertIn("limit", states[0]["detail"])

    def test_a_take_stopped_meanwhile_is_left_alone(self):
        self.eng.start({})
        rec = self.eng._rec
        gen = self.eng._gen
        self.eng.stop({})
        self.eng.start({})
        self.eng._end_at_limit(gen)  # the old take's limit fires late
        self.assertIsNotNone(self.eng._rec, "the new take keeps recording")
        self.assertIsNot(self.eng._rec, rec)
        time.sleep(0.05)
        self.assertFalse([p for m, p in self.events if p.get("ended") == "limit"])


if __name__ == "__main__":
    unittest.main()
