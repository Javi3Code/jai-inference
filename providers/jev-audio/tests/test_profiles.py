"""Runtime profile layer tests (odd jev-runtime-agnostic T1 / S1).

The wrapper core reads a runtime profile, not hardcoded constants:
`profiles.resolve_profile` maps explicit name -> registry entry, else env
`JEV_AUDIO_PROFILE`, else DEFAULT_PROFILE (built from pins.py values,
byte-identical). Unknown names fail cleanly (exit 2 path, no traceback).
The receipt's `model_identity` follows the ACTIVE profile.

Hermetic: no pinned runtime install required.
"""
import contextlib
import io
import json
import os
import tempfile
import unittest
import wave
from pathlib import Path
from unittest import mock

from jev_audio import cli, doctor, pins, profiles, receipt


def make_receipt_kwargs(**overrides):
    base = dict(
        schema_name="noul",
        question="Is there human speech in audio_0?",
        labels=None,
        score_values=None,
        audio_info={"path": "/tmp/x.wav", "sha256": "0" * 64,
                    "bytes": 320044, "channels": 1,
                    "sample_rate_hz": 16000, "duration_s": 2.0},
        audio_sha256="0" * 64,
        decision={"type": "noul", "noul": 0.99},
        exit_status=0,
        latency_ms=12.3,
        peak_rss_gib=2.4,
        runtime_observed={"git_sha": pins.RUNTIME_SHA,
                          "version": pins.RUNTIME_VERSION,
                          "tokenizers_version": "0.23.3"},
    )
    base.update(overrides)
    return base


class ResolveProfileDefault(unittest.TestCase):
    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def test_default_is_the_pins_profile(self):
        # resolve_profile() with no name and no env returns DEFAULT_PROFILE,
        # whose identity/format fields are byte-identical to pins.py.
        self.assertIs(profiles.resolve_profile(), profiles.DEFAULT_PROFILE)
        p = profiles.DEFAULT_PROFILE
        self.assertEqual(p.name, "default")
        self.assertEqual(p.runtime_package, pins.RUNTIME_PACKAGE)
        self.assertEqual(p.runtime_version, pins.RUNTIME_VERSION)
        self.assertEqual(p.runtime_sha, pins.RUNTIME_SHA)
        self.assertEqual(p.tokenizers_pin, pins.TOKENIZERS_PIN)
        self.assertEqual(p.checkpoint_repo, pins.CHECKPOINT_REPO)
        self.assertEqual(p.checkpoint_sha, pins.CHECKPOINT_SHA)
        self.assertEqual(p.checkpoint_part1_bytes,
                         pins.CHECKPOINT_PART1_BYTES)
        # Format requirements mirror the schema contract (single source
        # until T2 moves WAV validation onto the profile).
        from jev_audio import schema
        self.assertEqual(p.required_channels, schema.REQUIRED_CHANNELS)
        self.assertEqual(p.required_sample_rate, schema.REQUIRED_SAMPLE_RATE)
        self.assertEqual(p.required_sample_width, schema.REQUIRED_SAMPLE_WIDTH)
        self.assertEqual(p.default_timeout_s, cli.DEFAULT_TIMEOUT_S)

    def test_default_profile_is_registered(self):
        self.assertIs(profiles.PROFILES["default"],
                      profiles.DEFAULT_PROFILE)

    def test_explicit_default_name_resolves(self):
        self.assertIs(profiles.resolve_profile("default"),
                      profiles.DEFAULT_PROFILE)

    def test_explicit_name_beats_env(self):
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: "nope"}):
            # An explicit registered name wins over a broken env value.
            self.assertIs(profiles.resolve_profile("default"),
                          profiles.DEFAULT_PROFILE)


class ResolveProfileEnv(unittest.TestCase):
    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def test_env_override_selects_registered_profile(self):
        fixture = profiles.RuntimeProfile(
            name="fixture",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=30.0,
        )
        with mock.patch.dict(profiles.PROFILES, {"fixture": fixture}), \
                mock.patch.dict(os.environ,
                                {profiles.PROFILE_ENV_VAR: "fixture"}):
            self.assertIs(profiles.resolve_profile(), fixture)

    def test_empty_env_value_falls_back_to_default(self):
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: ""}):
            self.assertIs(profiles.resolve_profile(),
                          profiles.DEFAULT_PROFILE)

    def test_unknown_name_raises_clean_error(self):
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: "bogus"}):
            with self.assertRaises(profiles.ProfileError) as ctx:
                profiles.resolve_profile()
        self.assertIn("bogus", str(ctx.exception))
        self.assertNotIsInstance(ctx.exception, RecursionError)

    def test_unknown_explicit_name_raises_clean_error(self):
        with self.assertRaises(profiles.ProfileError):
            profiles.resolve_profile("no-such-profile")


class UnknownProfileCliExit2(unittest.TestCase):
    """Unknown profile name: the CLI exits 2 with a clean message, never a
    traceback (the exit-2 validation path)."""

    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def _run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), \
                contextlib.redirect_stderr(err):
            code = cli.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_unknown_env_profile_exits_2_without_traceback(self):
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: "bogus"}):
            code, out, err = self._run_main(["doctor"])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("bogus", err)
        self.assertNotIn("Traceback", err)

    def test_unknown_env_profile_exits_2_for_decide(self):
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: "bogus"}):
            code, out, err = self._run_main(
                ["decide", "--schema", "noul", "--question", "Q?",
                 "--audio", "/nonexistent.wav"])
        self.assertEqual(code, 2)
        self.assertNotIn("Traceback", err)

    def test_valid_env_profile_runs_doctor(self):
        # A registered name in the env resolves and the doctor still runs
        # (hermetic: only the profile name matters here; the doctor may be
        # ok or degraded depending on the host install, so only the exit
        # code set and the additive profile field are asserted).
        with mock.patch.dict(os.environ,
                             {profiles.PROFILE_ENV_VAR: "default"}):
            code, out, err = self._run_main(["doctor"])
        self.assertIn(code, (0, 1), err)
        doc = json.loads(out)
        self.assertEqual(doc["profile"], "default")


class ReceiptFollowsActiveProfile(unittest.TestCase):
    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def test_model_identity_derived_from_active_profile(self):
        fixture = profiles.RuntimeProfile(
            name="fixture",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=30.0,
        )
        with mock.patch.dict(profiles.PROFILES, {"fixture": fixture}):
            # Explicit profile argument.
            r = receipt.build_receipt(profile=fixture,
                                      **make_receipt_kwargs())
            self.assertEqual(
                r["model_identity"],
                f"jev-audio+example/fixture-model@{'e' * 40}")
            self.assertEqual(r["checkpoint"]["repo"],
                             "example/fixture-model")
            self.assertEqual(r["checkpoint"]["revision_sha"], "e" * 40)
            self.assertEqual(r["runtime"]["package"], "stub-runtime")
            self.assertEqual(r["runtime"]["pinned_sha"], "f" * 40)
            # Env-selected profile (no explicit argument).
            with mock.patch.dict(os.environ,
                                 {profiles.PROFILE_ENV_VAR: "fixture"}):
                r2 = receipt.build_receipt(**make_receipt_kwargs())
            self.assertEqual(r2["model_identity"], r["model_identity"])


class DefaultReceiptByteIdentical(unittest.TestCase):
    """With the default profile the receipt keeps the pre-change shape and
    identity values byte-for-byte (same fields, same values)."""

    EXPECTED_TOP = {
        "receipt_version", "wrapper_version", "timestamp_utc",
        "provider_kind", "model_identity",
        "checkpoint", "runtime", "input", "schema", "decision",
        "exit_status", "latency_ms", "peak_memory", "caveats",
        "timeout", "admission",
    }

    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def test_default_receipt_identity_fields_match_pins(self):
        r = receipt.build_receipt(**make_receipt_kwargs())
        self.assertEqual(set(r), self.EXPECTED_TOP)
        self.assertEqual(r["provider_kind"], "one-shot-cli")
        self.assertEqual(
            r["model_identity"],
            f"jev-audio+{pins.CHECKPOINT_REPO}@{pins.CHECKPOINT_SHA}")
        self.assertEqual(r["checkpoint"]["repo"], pins.CHECKPOINT_REPO)
        self.assertEqual(r["checkpoint"]["revision_sha"], pins.CHECKPOINT_SHA)
        self.assertEqual(r["checkpoint"]["part1_bytes_expected"],
                         pins.CHECKPOINT_PART1_BYTES)
        self.assertEqual(r["runtime"]["package"], pins.RUNTIME_PACKAGE)
        self.assertEqual(r["runtime"]["pinned_sha"], pins.RUNTIME_SHA)

    def test_doctor_and_capabilities_carry_profile_name(self):
        # Additive profile name field; existing shape unchanged.
        doc = doctor.run_doctor()
        self.assertEqual(doc["profile"], "default")
        caps = doctor.capabilities()
        self.assertEqual(caps["profile"], "default")
        self.assertEqual(caps["pins"]["checkpoint_repo"],
                         pins.CHECKPOINT_REPO)
        self.assertEqual(caps["pins"]["runtime_sha"], pins.RUNTIME_SHA)


class DecideValidationUsesActiveProfile(unittest.TestCase):
    """odd T2 / S1+S2: decide validates the wav against the ACTIVE profile
    before the runtime is contacted; a format mismatch exits 2 with the
    profile's requirement in the message. Unknown profiles still exit 2
    (UnknownProfileCliExit2 above)."""

    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)

    def _run_main(self, argv):
        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), \
                contextlib.redirect_stderr(err):
            code = cli.main(argv)
        return code, out.getvalue(), err.getvalue()

    def _fixture(self):
        return profiles.RuntimeProfile(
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

    def _write_wav(self, name, nchannels, rate, sampwidth=2, frames=800):
        p = self.dir / name
        with wave.open(str(p), "wb") as w:
            w.setnchannels(nchannels)
            w.setsampwidth(sampwidth)
            w.setframerate(rate)
            w.writeframes(b"\x00" * nchannels * sampwidth * frames)
        return p

    def test_decide_rejects_wrong_format_for_active_profile_exit_2(self):
        # A 16 kHz wav is valid for the default profile but NOT for the
        # active 8 kHz fixture profile: decide must exit 2 locally with the
        # profile's requirement, before any runtime is contacted.
        p = self._write_wav("16k.wav", nchannels=1, rate=16000)
        with mock.patch.dict(profiles.PROFILES, {"fixture8k": self._fixture()}), \
                mock.patch.dict(os.environ,
                                {profiles.PROFILE_ENV_VAR: "fixture8k"}):
            code, out, err = self._run_main(
                ["decide", "--schema", "noul", "--question", "Q?",
                 "--audio", str(p)])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn("8000 Hz", err)
        self.assertIn("16000", err)
        self.assertNotIn("Traceback", err)

    def test_decide_default_profile_rejects_44k1_exit_2_byte_identical(self):
        # Byte-identical default behavior: the pre-T2 message and exit 2.
        p = self._write_wav("44k1.wav", nchannels=1, rate=44100)
        code, out, err = self._run_main(
            ["decide", "--schema", "noul", "--question", "Q?",
             "--audio", str(p)])
        self.assertEqual(code, 2)
        self.assertEqual(out, "")
        self.assertIn(f"audio must be 16000 Hz (got 44100): {p}", err)
        self.assertNotIn("Traceback", err)


class LaunchContract(unittest.TestCase):
    """odd jev-audit-hardening T2 / S1: the launch contract (runtime CLI +
    model dir) is part of the profile. A profile may declare its own;
    an unset field inherits the pins-declared value, resolved AT CALL TIME
    so the single source of truth stays pins.py and call-time patches (the
    stub mechanism T1's admission tests use) keep working. The core reads
    the profile through launch_contract, never pins directly."""

    def setUp(self):
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop(profiles.PROFILE_ENV_VAR, None)

    def _fixture(self, **overrides):
        base = dict(
            name="fixture-launch",
            runtime_package="stub-runtime",
            runtime_version="9.9.9",
            runtime_sha="f" * 40,
            tokenizers_pin=">=0.20.0,<1.0",
            checkpoint_repo="example/fixture-model",
            checkpoint_sha="e" * 40,
            checkpoint_part1_bytes=42,
            required_channels=1,
            required_sample_rate=16000,
            required_sample_width=2,
            default_timeout_s=30.0,
        )
        base.update(overrides)
        return profiles.RuntimeProfile(**base)

    def test_default_profile_inherits_pins_launch_at_call_time(self):
        # The default profile declares no launch contract of its own: it
        # inherits the pins-declared pair, byte-identical to the historical
        # pins-based command inputs.
        self.assertIsNone(profiles.DEFAULT_PROFILE.runtime_cli)
        self.assertIsNone(profiles.DEFAULT_PROFILE.model_dir)
        cli_path, model_dir = profiles.launch_contract(
            profiles.DEFAULT_PROFILE)
        self.assertEqual(cli_path, str(pins.RUNTIME_CLI))
        self.assertEqual(model_dir, str(pins.MODEL_DIR))

    def test_launch_contract_reflects_call_time_pins_values(self):
        # The pins fallback resolves at CALL time: patching the pins
        # constants (the mechanism T1's admission tests use to stub the
        # runtime) changes the resolved launch contract. An import-time
        # snapshot would miss this — the contract must not snapshot.
        with mock.patch.object(pins, "RUNTIME_CLI", "/tmp/fake-cli"), \
                mock.patch.object(pins, "MODEL_DIR", "/tmp/fake-model"):
            cli_path, model_dir = profiles.launch_contract(
                profiles.DEFAULT_PROFILE)
        self.assertEqual(cli_path, "/tmp/fake-cli")
        self.assertEqual(model_dir, "/tmp/fake-model")

    def test_declared_launch_contract_wins_over_pins(self):
        # A profile that declares its own launch contract executes THAT
        # engine/checkpoint — the audit's P1 ask: swap engine and
        # checkpoint by configuration.
        fixture = self._fixture(runtime_cli="/opt/other-runtime",
                                model_dir="/opt/other-model")
        cli_path, model_dir = profiles.launch_contract(fixture)
        self.assertEqual(cli_path, "/opt/other-runtime")
        self.assertEqual(model_dir, "/opt/other-model")

    def test_partial_declaration_inherits_per_field(self):
        # Each field inherits independently: a declared runtime_cli with
        # an unset model_dir keeps the pins-declared model dir.
        fixture = self._fixture(runtime_cli="/opt/other-runtime")
        cli_path, model_dir = profiles.launch_contract(fixture)
        self.assertEqual(cli_path, "/opt/other-runtime")
        self.assertEqual(model_dir, str(pins.MODEL_DIR))


if __name__ == "__main__":
    unittest.main()
