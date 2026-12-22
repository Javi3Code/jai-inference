"""Schema + input validation tests for the jev-audio wrapper (T3).

Covers the boundary the runtime protocol enforces (choice 2-64 labels,
protocol.py:28-29 / config.py:119, re-verified by the T1 spike) plus the
input contract: wav mono 16 kHz.
"""
import os
import tempfile
import unittest
import wave
from pathlib import Path
from unittest import mock

from jev_audio import profiles, schema


def write_wav(path: Path, nchannels: int, rate: int, sampwidth: int = 2,
              frames: int = 1600) -> None:
    with wave.open(str(path), "wb") as w:
        w.setnchannels(nchannels)
        w.setsampwidth(sampwidth)
        w.setframerate(rate)
        w.writeframes(b"\x00" * nchannels * sampwidth * frames)


def make_fixture_profile(**overrides):
    """A test-only fixture runtime profile with DIFFERENT format
    requirements (8 kHz mono Int16) — odd T2 / S2 proof that the core
    validates against the active profile, not module constants."""
    base = dict(
        name="fixture8k",
        runtime_package="stub-runtime",
        runtime_version="9.9.9",
        runtime_sha="f" * 40,
        tokenizers_pin=">=0.20.0,<1.0",
        checkpoint_repo="example/fixture-model",
        checkpoint_sha="e" * 40,
        checkpoint_part1_bytes=42,
        required_channels=1,
        required_sample_rate=8000,
        required_sample_width=2,
        default_timeout_s=30.0,
    )
    base.update(overrides)
    return profiles.RuntimeProfile(**base)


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


class WavValidationFromActiveProfile(unittest.TestCase):
    """odd T2 / S1+S2: WAV format requirements come from the ACTIVE runtime
    profile, not module constants. A test-only fixture profile (8 kHz mono)
    makes validate_wav accept/reject per THAT profile's requirements; the
    default profile keeps byte-identical messages."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def test_fixture_profile_accepts_8k_mono(self):
        fixture = make_fixture_profile()
        p = self.dir / "ok8k.wav"
        write_wav(p, nchannels=1, rate=8000)
        info = schema.validate_wav(p, profile=fixture)
        self.assertEqual(info["sample_rate_hz"], 8000)
        self.assertEqual(info["channels"], 1)

    def test_fixture_profile_rejects_16k_with_profile_requirement(self):
        fixture = make_fixture_profile()
        p = self.dir / "16k.wav"
        write_wav(p, nchannels=1, rate=16000)
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_wav(p, profile=fixture)
        self.assertIn("8000 Hz", str(ctx.exception))
        self.assertIn("16000", str(ctx.exception))

    def test_fixture_profile_rejects_stereo(self):
        fixture = make_fixture_profile()
        p = self.dir / "stereo.wav"
        write_wav(p, nchannels=2, rate=8000)
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_wav(p, profile=fixture)
        self.assertIn("mono", str(ctx.exception))

    def test_fixture_profile_rejects_wrong_sample_width(self):
        fixture = make_fixture_profile()
        p = self.dir / "w1.wav"
        write_wav(p, nchannels=1, rate=8000, sampwidth=1)
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_wav(p, profile=fixture)
        self.assertIn("sampwidth", str(ctx.exception))

    def test_default_profile_rejects_44k1_with_byte_identical_message(self):
        p = self.dir / "rate.wav"
        write_wav(p, nchannels=1, rate=44100)
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_wav(p)
        self.assertEqual(str(ctx.exception),
                         f"audio must be 16000 Hz (got 44100): {p}")

    def test_default_profile_stereo_message_byte_identical(self):
        p = self.dir / "stereo.wav"
        write_wav(p, nchannels=2, rate=16000)
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_wav(p)
        self.assertEqual(str(ctx.exception),
                         f"audio must be mono (got 2 channels): {p}")

    def test_default_profile_sampwidth_message_byte_identical(self):
        p = self.dir / "w1.wav"
        write_wav(p, nchannels=1, rate=16000, sampwidth=1)
        with self.assertRaises(schema.SchemaError) as ctx:
            schema.validate_wav(p)
        self.assertEqual(str(ctx.exception),
                         f"audio must be Int16 PCM (got sampwidth 1): {p}")

    def test_validate_wav_resolves_active_profile_from_env(self):
        fixture = make_fixture_profile()
        p = self.dir / "ok8k.wav"
        write_wav(p, nchannels=1, rate=8000)
        with mock.patch.dict(profiles.PROFILES, {"fixture8k": fixture}), \
                mock.patch.dict(os.environ,
                                {profiles.PROFILE_ENV_VAR: "fixture8k"}):
            # No explicit profile: the active (env) profile decides.
            info = schema.validate_wav(p)
            self.assertEqual(info["sample_rate_hz"], 8000)
            # The same file is rejected by the default profile.
            with self.assertRaises(schema.SchemaError):
                schema.validate_wav(p, profile=profiles.DEFAULT_PROFILE)

    def test_constants_still_declare_default_requirements(self):
        # Backward compatibility: the module constants remain the
        # declaration source of DEFAULT_PROFILE's format requirements.
        self.assertEqual(profiles.DEFAULT_PROFILE.required_channels,
                         schema.REQUIRED_CHANNELS)
        self.assertEqual(profiles.DEFAULT_PROFILE.required_sample_rate,
                         schema.REQUIRED_SAMPLE_RATE)
        self.assertEqual(profiles.DEFAULT_PROFILE.required_sample_width,
                         schema.REQUIRED_SAMPLE_WIDTH)


if __name__ == "__main__":
    unittest.main()