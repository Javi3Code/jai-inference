"""Schema + input validation tests for the jev-audio wrapper (T3).

Covers the boundary the runtime protocol enforces (choice 2-64 labels,
protocol.py:28-29 / config.py:119, re-verified by the T1 spike) plus the
input contract: wav mono 16 kHz.
"""
import tempfile
import unittest
import wave
from pathlib import Path

from jev_audio import schema


def write_wav(path: Path, nchannels: int, rate: int, sampwidth: int = 2,
              frames: int = 1600) -> None:
    with wave.open(str(path), "wb") as w:
        w.setnchannels(nchannels)
        w.setsampwidth(sampwidth)
        w.setframerate(rate)
        w.writeframes(b"\x00\x00" * nchannels * frames)


class ChoiceBoundary(unittest.TestCase):
    def test_64_labels_accepted(self):
        req = schema.validate_request("choice", "Which option?",
                                      [f"o{i:02d}" for i in range(64)])
        self.assertEqual(req["schema"], "choice")
        self.assertEqual(len(req["labels"]), 64)

    def test_65_labels_rejected(self):
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_request("choice", "Which option?",
                                    [f"o{i:02d}" for i in range(65)])
        self.assertIn("2-64", str(ctx.exception))

    def test_1_label_rejected(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("choice", "Which option?", ["only"])

    def test_2_labels_accepted(self):
        req = schema.validate_request("choice", "Which option?", ["yes", "no"])
        self.assertEqual(len(req["labels"]), 2)

    def test_duplicate_labels_rejected(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("choice", "Which option?",
                                    ["same", "same", "other"])


class NoulSchema(unittest.TestCase):
    def test_noul_requires_question(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("noul", "")

    def test_noul_accepts_question(self):
        req = schema.validate_request("noul", "Is there speech?")
        self.assertEqual(req["schema"], "noul")
        self.assertEqual(req["question"], "Is there speech?")

    def test_noul_rejects_labels(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("noul", "Is there speech?", labels=["a"])


class ScoreSchema(unittest.TestCase):
    def test_score_accepts_levels(self):
        req = schema.validate_request(
            "score", "Rate quality?",
            labels=["poor", "fair", "good"], score_values=[1, 3, 5])
        self.assertEqual(req["schema"], "score")
        self.assertEqual(req["score_values"], [1, 3, 5])

    def test_score_11_levels_rejected(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("score", "Rate quality?",
                                    labels=[f"l{i}" for i in range(11)])

    def test_score_10_levels_accepted(self):
        req = schema.validate_request("score", "Rate quality?",
                                      labels=[f"l{i}" for i in range(10)])
        self.assertEqual(len(req["labels"]), 10)

    def test_score_values_length_mismatch_rejected(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("score", "Rate quality?",
                                    labels=["a", "b"], score_values=[1])

    def test_unknown_schema_rejected(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_request("transcribe", "Q?")


class ScoreLowerBound(unittest.TestCase):
    """R3-score-empty-labels: the score schema must reject an empty or
    degenerate label list locally, mirroring the runtime's own boundary
    (protocol.py:52: "Score criteria must contain 2-10 ordered level
    descriptions") and the choice schema's MIN_LABELS behavior — a degenerate
    score request must exit 2 locally, never reach the model."""

    def test_score_empty_labels_rejected(self):
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_request("score", "Rate quality?", labels=[])
        self.assertIn("2-10", str(ctx.exception))

    def test_score_1_level_rejected(self):
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_request("score", "Rate quality?", labels=["only"])
        self.assertIn("2-10", str(ctx.exception))

    def test_score_2_levels_accepted(self):
        req = schema.validate_request("score", "Rate quality?",
                                      labels=["poor", "good"])
        self.assertEqual(len(req["labels"]), 2)


class ScoreValuesRejection(unittest.TestCase):
    """R3-silent-score-values: --score-values on noul/choice must be refused,
    not silently dropped (mirrors the --labels-for-noul refusal)."""

    def test_noul_rejects_score_values(self):
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_request("noul", "Q?", score_values=[1, 2, 3])
        self.assertIn("score-values", str(ctx.exception))

    def test_choice_rejects_score_values(self):
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_request("choice", "Q?", labels=["a", "b"],
                                    score_values=[1, 2])
        self.assertIn("score-values", str(ctx.exception))

    def test_score_still_accepts_score_values(self):
        req = schema.validate_request("score", "Q?", labels=["a", "b"],
                                      score_values=[1, 2])
        self.assertEqual(req["score_values"], [1, 2])


class WavInputValidation(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)

    def test_mono_16k_accepted(self):
        p = self.dir / "ok.wav"
        write_wav(p, nchannels=1, rate=16000)
        info = schema.validate_wav(p)
        self.assertEqual(info["channels"], 1)
        self.assertEqual(info["sample_rate_hz"], 16000)
        self.assertAlmostEqual(info["duration_s"], 0.1, places=3)

    def test_stereo_rejected(self):
        p = self.dir / "stereo.wav"
        write_wav(p, nchannels=2, rate=16000)
        with self.assertRaises(schema.SchemaError):
            schema.validate_wav(p)

    def test_wrong_rate_rejected(self):
        p = self.dir / "rate.wav"
        write_wav(p, nchannels=1, rate=44100)
        with self.assertRaises(schema.SchemaError):
            schema.validate_wav(p)

    def test_missing_file_rejected(self):
        with self.assertRaises(schema.SchemaError):
            schema.validate_wav(self.dir / "nope.wav")


if __name__ == "__main__":
    unittest.main()