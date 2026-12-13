import subprocess
import json
import os
import sys
import tempfile
import unittest

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
BRIDGE = os.path.join(REPO_ROOT, "tools", "settings_bridge.py")


def run_bridge(settings_content: str) -> subprocess.CompletedProcess:
    with tempfile.NamedTemporaryFile(mode='w', suffix='.json', delete=False) as tf:
        tf.write(settings_content)
        temp_path = tf.name
    
    try:
        result = subprocess.run(
            ['python3', BRIDGE, temp_path],
            capture_output=True,
            text=True,
            cwd=REPO_ROOT,
        )
        return result
    finally:
        if os.path.exists(temp_path):
            os.remove(temp_path)


def schema():
    """The bridge's own schema, so a test covers every key it declares instead
    of a list written here that can fall behind it."""
    tools_dir = os.path.join(REPO_ROOT, "tools")
    if tools_dir not in sys.path:
        sys.path.insert(0, tools_dir)
    import settings_bridge

    return settings_bridge.SCHEMA


def keys_of_type(expected: str):
    return sorted(key for key, spec in schema().items() if spec["type"] == expected)


def split_endpoint_lines(result: subprocess.CompletedProcess):
    """The lines that configure the per-capability endpoints, excluding the
    pre-existing NAN_RERANK_DEPTH knob, which is a fusion parameter, and the
    rerank cache path, which is a cache setting that happens to share the
    NAN_RERANK_ prefix."""
    return [
        line
        for line in result.stdout.strip().split('\n')
        if line.startswith('NAN_EMBED_')
        or (
            line.startswith('NAN_RERANK_')
            and not line.startswith(('NAN_RERANK_DEPTH=', 'NAN_RERANK_CACHE_PATH='))
        )
    ]

class TestPluginSettings(unittest.TestCase):

    def test_valid_settings(self):
        settings = {
            "provider": "nan",
            "fusion": "rrf",
            "rerankDepth": 15,
            "topK": 5,
            "cachePath": "/tmp/cache.json",
            "engramDb": "~/.engram/engram.db",
            "useEngramCandidates": True,
            "timeoutSeconds": 60,
            "maxRetries": 3
        }
        result = run_bridge(json.dumps(settings))
        self.assertEqual(result.returncode, 0)
        
        # Check if all expected env vars are present
        lines = result.stdout.strip().split('\n')
        self.assertIn("NAN_PROVIDER=nan", lines)
        self.assertIn("NAN_FUSION=rrf", lines)
        self.assertIn("NAN_RERANK_DEPTH=15", lines)
        self.assertIn("NAN_TOP_K=5", lines)
        self.assertIn("NAN_CACHE_PATH=/tmp/cache.json", lines)
        self.assertIn("NAN_ENGRAM_DB=~/.engram/engram.db", lines)
        self.assertIn("NAN_USE_ENGRAM_CANDIDATES=true", lines)
        self.assertIn("NAN_TIMEOUT=60", lines)
        self.assertIn("NAN_MAX_RETRIES=3", lines)

    def test_invalid_enum(self):
        settings = {
            "fusion": "banana"
        }
        result = run_bridge(json.dumps(settings))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Validation Error", result.stderr)
        self.assertIn("invalid value 'banana'", result.stderr)

    def test_invalid_type(self):
        settings = {
            "topK": "not-an-int"
        }
        result = run_bridge(json.dumps(settings))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be an integer", result.stderr)

    def test_defaults_on_missing_keys(self):
        # Only one key present
        settings = {
            "provider": "nan"
        }
        result = run_bridge(json.dumps(settings))
        self.assertEqual(result.returncode, 0)
        lines = result.stdout.strip().split('\n')
        self.assertEqual(len(lines), 1)
        self.assertIn("NAN_PROVIDER=nan", lines)

    def test_reviewMode_handling(self):
        # reviewMode is not an env var, so it shouldn't appear in output
        # but it should pass validation
        settings = {
            "reviewMode": True
        }
        result = run_bridge(json.dumps(settings))
        self.assertEqual(result.returncode, 0)
        self.assertNotIn("reviewMode", result.stdout)

        # But it should fail if invalid
        settings_bad = {
            "reviewMode": "not-a-bool"
        }
        result_bad = run_bridge(json.dumps(settings_bad))
        self.assertNotEqual(result_bad.returncode, 0)
        self.assertIn("must be a boolean", result_bad.stderr)

class TestSplitEndpointSettings(unittest.TestCase):
    """Settings keys that move each retrieval capability to its own endpoint.

    The plugin turns the bridge's KEY=value output into the child process
    environment, so the settings file is the supported way to install the
    per-capability split. Credentials stay out of it.
    """

    NEW_KEYS = {
        "embedBaseUrl": "http://127.0.0.1:8000/v1",
        "embedModel": "qwen3-embedding",
        "rerankBaseUrl": "http://127.0.0.1:8001/v1",
        "rerankModel": "rerank",
    }

    def test_each_new_key_converts_to_its_provider_variable(self):
        expected = {
            "embedBaseUrl": "NAN_EMBED_BASE_URL=http://127.0.0.1:8000/v1",
            "embedModel": "NAN_EMBED_MODEL=qwen3-embedding",
            "rerankBaseUrl": "NAN_RERANK_BASE_URL=http://127.0.0.1:8001/v1",
            "rerankModel": "NAN_RERANK_MODEL=rerank",
        }
        for key, line in expected.items():
            with self.subTest(key=key):
                result = run_bridge(json.dumps({key: self.NEW_KEYS[key]}))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip().split('\n'), [line])

    def test_mapping_is_exactly_the_four_variables(self):
        result = run_bridge(json.dumps(self.NEW_KEYS))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            sorted(split_endpoint_lines(result)),
            sorted(
                [
                    "NAN_EMBED_BASE_URL=http://127.0.0.1:8000/v1",
                    "NAN_EMBED_MODEL=qwen3-embedding",
                    "NAN_RERANK_BASE_URL=http://127.0.0.1:8001/v1",
                    "NAN_RERANK_MODEL=rerank",
                ]
            ),
        )
        # No fifth variable, and no credential variable invented: keys never
        # reach the provider from a settings file.
        self.assertEqual(len(split_endpoint_lines(result)), 4)
        self.assertNotIn("API_KEY", result.stdout)

    def test_absent_keys_emit_nothing_new(self):
        settings = {
            "provider": "nan",
            "fusion": "weighted",
            "rerankDepth": 20,
            "topK": 10,
            "maxRetries": 2,
        }
        result = run_bridge(json.dumps(settings))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(split_endpoint_lines(result), [])
        self.assertEqual(
            result.stdout.strip().split('\n'),
            [
                "NAN_PROVIDER=nan",
                "NAN_FUSION=weighted",
                "NAN_RERANK_DEPTH=20",
                "NAN_TOP_K=10",
                "NAN_MAX_RETRIES=2",
            ],
        )

    def test_null_values_emit_nothing(self):
        # What settings.example.json ships: an untouched install keeps today's
        # behaviour, because both capabilities fall back to the shared URL.
        result = run_bridge(json.dumps({key: None for key in self.NEW_KEYS}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "")

    def test_credential_through_a_new_key_is_refused(self):
        for key in (
            "embedApiKey",
            "embed_api_key",
            "NAN_EMBED_API_KEY",
            "rerankApiKey",
            "rerankToken",
            "apiKey",
        ):
            with self.subTest(key=key):
                result = run_bridge(json.dumps({key: "sk-not-a-real-key"}))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn("not allowed in the settings file", result.stderr)
                self.assertIn("NAN_API_KEY", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_inline_credential_in_an_endpoint_url_is_refused(self):
        result = run_bridge(
            json.dumps({"embedBaseUrl": "http://user:sk-not-a-real-key@127.0.0.1:8000/v1"})
        )
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("Validation Error", result.stderr)
        self.assertIn("embedBaseUrl", result.stderr)
        self.assertIn("credential", result.stderr.lower())
        self.assertEqual(result.stdout, "")

    def test_invalid_endpoint_url_is_refused(self):
        cases = (
            ("embedBaseUrl", "ftp://127.0.0.1:8000/v1", "http(s) URL"),
            ("embedBaseUrl", "127.0.0.1:8000/v1", "http(s) URL"),
            ("embedBaseUrl", "", "http(s) URL"),
            ("rerankBaseUrl", "http://", "http(s) URL"),
            ("rerankBaseUrl", 8000, "must be a string"),
        )
        for key, value, expected in cases:
            with self.subTest(key=key, value=value):
                result = run_bridge(json.dumps({key: value}))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn(key, result.stderr)
                self.assertIn(expected, result.stderr)
                self.assertNotIn("Unknown setting", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_shipped_example_settings_validates_and_emits_nothing_new(self):
        example = os.path.join(REPO_ROOT, "pi", "smart-retrieval", "settings.example.json")
        result = subprocess.run(
            ['python3', 'tools/settings_bridge.py', example],
            capture_output=True,
            text=True,
            cwd=REPO_ROOT,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(split_endpoint_lines(result), [])
        with open(example, "r", encoding="utf-8") as f:
            shipped = json.load(f)
        for key in self.NEW_KEYS:
            self.assertIn(key, shipped)


class TestRerankCachePathSetting(unittest.TestCase):
    """The rerank score cache must be reachable from a settings file.

    ``NAN_RERANK_CACHE_PATH`` was environment-only, so a plugin user could move
    the embedding cache (``cachePath``) but not the rerank cache that defaults
    to that same directory. It follows ``cachePath``'s conventions: nullable,
    ``null`` emits nothing, and the value is a path -- so it is never put
    through the URL validator, and a path is not a secret, so the credential
    refusal must not react to the name.
    """

    def test_setting_converts_to_its_variable(self):
        result = run_bridge(json.dumps({"rerankCachePath": "/tmp/scores.json"}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'),
            ["NAN_RERANK_CACHE_PATH=/tmp/scores.json"],
        )

    def test_absent_key_emits_nothing(self):
        settings = {
            "provider": "nan",
            "cachePath": "/tmp/cache.json",
            "rerankDepth": 20,
        }
        result = run_bridge(json.dumps(settings))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'),
            [
                "NAN_PROVIDER=nan",
                "NAN_RERANK_DEPTH=20",
                "NAN_CACHE_PATH=/tmp/cache.json",
            ],
        )
        self.assertNotIn("NAN_RERANK_CACHE_PATH", result.stdout)

    def test_null_emits_nothing(self):
        result = run_bridge(json.dumps({"rerankCachePath": None}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "")

    def test_a_path_is_not_put_through_the_url_validator(self):
        # Neither a home-relative path nor a value that would never parse as an
        # http(s) URL is refused: this is a filesystem path, not an endpoint.
        for value in ("~/.engram/smart-retrieval/scores.json", "relative/scores.json", "-", "off"):
            with self.subTest(value=value):
                result = run_bridge(json.dumps({"rerankCachePath": value}))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.strip().split('\n'), [f"NAN_RERANK_CACHE_PATH={value}"]
                )

    def test_key_is_not_treated_as_a_credential(self):
        sys.path.insert(0, os.path.join(REPO_ROOT, "tools"))
        import settings_bridge

        self.assertIn("rerankCachePath", settings_bridge.SCHEMA)
        self.assertFalse(settings_bridge.is_forbidden_key("rerankCachePath"))
        self.assertEqual(
            settings_bridge.MAPPING["rerankCachePath"], "NAN_RERANK_CACHE_PATH"
        )

    def test_invalid_type_is_refused(self):
        result = run_bridge(json.dumps({"rerankCachePath": 42}))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be a string", result.stderr)

    def test_shipped_example_ships_it_as_null(self):
        example = os.path.join(REPO_ROOT, "pi", "smart-retrieval", "settings.example.json")
        with open(example, "r", encoding="utf-8") as f:
            shipped = json.load(f)
        self.assertIn("rerankCachePath", shipped)
        self.assertIsNone(shipped["rerankCachePath"])
        result = subprocess.run(
            ['python3', 'tools/settings_bridge.py', example],
            capture_output=True,
            text=True,
            cwd=REPO_ROOT,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("NAN_RERANK_CACHE_PATH", result.stdout)


class TestEmbedInstructionSetting(unittest.TestCase):
    """The query-side embedding instruction must be installable from a settings
    file, because a human who can move `embedModel` cannot otherwise adopt the
    instruction that made that model win the measured comparison.

    It is free text -- an instruction, not a path and not an endpoint -- so it is
    never put through the URL validator, and it carries no credential word.
    """

    INSTRUCTION = (
        "Given a web search query, retrieve relevant passages that answer the query"
    )

    def test_setting_converts_to_its_variable(self):
        result = run_bridge(json.dumps({"embedInstruction": self.INSTRUCTION}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'),
            [f"NAN_EMBED_INSTRUCTION={self.INSTRUCTION}"],
        )

    def test_null_emits_nothing(self):
        result = run_bridge(json.dumps({"embedInstruction": None}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "")

    def test_free_text_is_not_put_through_the_url_validator(self):
        # An instruction is a sentence: it may contain spaces, punctuation, or
        # text no URL parser accepts. None of that is an error.
        for value in ("retrieve: the relevant passage", "ftp://not/a-url", "a=b c?d"):
            with self.subTest(value=value):
                result = run_bridge(json.dumps({"embedInstruction": value}))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.strip().split('\n'),
                    [f"NAN_EMBED_INSTRUCTION={value}"],
                )

    def test_invalid_type_is_refused(self):
        result = run_bridge(json.dumps({"embedInstruction": 42}))
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("must be a string", result.stderr)

    def test_key_is_not_treated_as_a_credential(self):
        sys.path.insert(0, os.path.join(REPO_ROOT, "tools"))
        import settings_bridge

        self.assertIn("embedInstruction", settings_bridge.SCHEMA)
        self.assertFalse(settings_bridge.is_forbidden_key("embedInstruction"))
        self.assertEqual(
            settings_bridge.MAPPING["embedInstruction"], "NAN_EMBED_INSTRUCTION"
        )

    def test_shipped_example_ships_it_as_null_and_emits_nothing_new(self):
        example = os.path.join(REPO_ROOT, "pi", "smart-retrieval", "settings.example.json")
        with open(example, "r", encoding="utf-8") as f:
            shipped = json.load(f)
        self.assertIn("embedInstruction", shipped)
        self.assertIsNone(shipped["embedInstruction"])
        result = subprocess.run(
            ['python3', 'tools/settings_bridge.py', example],
            capture_output=True,
            text=True,
            cwd=REPO_ROOT,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("NAN_EMBED_INSTRUCTION", result.stdout)


class TestEmbedMaxCharsSetting(unittest.TestCase):
    """The pre-embedding text cap must be installable from a settings file.

    ``NAN_EMBED_MAX_CHARS`` is a measurement knob, off unless configured
    (odd/tasks/rerank-cache-and-embed-variants.md, S4). The provider parses it as
    "a positive integer enables the cap; unset, blank, ``0``, a negative value
    or non-numeric text all mean off" (``src/providers.py``,
    ``resolve_embed_max_chars``), so the schema must accept ``0`` and negatives
    instead of refusing them as out of range, and the value is an integer --
    never a path, never an endpoint.
    """

    def test_setting_converts_to_its_variable(self):
        result = run_bridge(json.dumps({"embedMaxChars": 512}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'),
            ["NAN_EMBED_MAX_CHARS=512"],
        )

    def test_null_emits_nothing(self):
        result = run_bridge(json.dumps({"embedMaxChars": None}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), "")

    def test_absent_key_emits_nothing(self):
        settings = {"provider": "nan", "embedModel": "qwen3-embedding"}
        result = run_bridge(json.dumps(settings))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'),
            ["NAN_PROVIDER=nan", "NAN_EMBED_MODEL=qwen3-embedding"],
        )
        self.assertNotIn("NAN_EMBED_MAX_CHARS", result.stdout)

    def test_zero_is_accepted_and_means_off(self):
        # `0` is meaningful -- the provider reads it as "cap off" -- so it must
        # not be refused as falsy or as an out-of-range minimum.
        result = run_bridge(json.dumps({"embedMaxChars": 0}))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'),
            ["NAN_EMBED_MAX_CHARS=0"],
        )

    def test_negative_is_accepted_because_the_provider_reads_it_as_off(self):
        # `resolve_embed_max_chars` returns 0 for any non-positive integer, so a
        # negative value is a legal statement of "off", not a mistake to reject.
        for value in (-1, -4096):
            with self.subTest(value=value):
                result = run_bridge(json.dumps({"embedMaxChars": value}))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.strip().split('\n'),
                    [f"NAN_EMBED_MAX_CHARS={value}"],
                )

    def test_non_integer_is_refused(self):
        # A quoted number and a fractional one are not integers: a settings file
        # that says "512" or 12.5 is a mistake worth an error, not a value
        # silently coerced into the environment.
        for value in ("512", 12.5, ""):
            with self.subTest(value=value):
                result = run_bridge(json.dumps({"embedMaxChars": value}))
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn("embedMaxChars", result.stderr)
                self.assertIn("must be an integer", result.stderr)
                self.assertNotIn("not allowed in the settings file", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_key_is_not_treated_as_a_credential(self):
        sys.path.insert(0, os.path.join(REPO_ROOT, "tools"))
        import settings_bridge

        self.assertIn("embedMaxChars", settings_bridge.SCHEMA)
        self.assertFalse(settings_bridge.is_forbidden_key("embedMaxChars"))
        self.assertEqual(
            settings_bridge.MAPPING["embedMaxChars"], "NAN_EMBED_MAX_CHARS"
        )

    def test_shipped_example_ships_it_as_null_and_emits_nothing_new(self):
        example = os.path.join(REPO_ROOT, "pi", "smart-retrieval", "settings.example.json")
        with open(example, "r", encoding="utf-8") as f:
            shipped = json.load(f)
        self.assertIn("embedMaxChars", shipped)
        self.assertIsNone(shipped["embedMaxChars"])
        result = subprocess.run(
            ['python3', 'tools/settings_bridge.py', example],
            capture_output=True,
            text=True,
            cwd=REPO_ROOT,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("NAN_EMBED_MAX_CHARS", result.stdout)


class TestCredentialKeyShapes(unittest.TestCase):
    """The settings file refuses a *credential-shaped name*, not every name that
    happens to contain the word.

    A false credential message is worse than an unknown-key message: it states a
    reason that is not true and hides the real one (the key does not exist), and
    it would permanently block any future legitimate limit whose name carries the
    word `token`.
    """

    CREDENTIAL_SHAPED = (
        # exact and snake/kebab segment matches
        "apiKey",
        "apikey",
        "api_key",
        "api-key",
        "NAN_API_KEY",
        "token",
        "secret",
        "password",
        "passwd",
        "NAN_EMBED_API_KEY",
        "embed_api_key",
        "embed-api-key",
        "embed_token",
        "rerank_token",
        "db_password",
        # camelCase whose trailing word is the credential word
        "embedApiKey",
        "rerankApiKey",
        "embedAccessKey",
        "accessToken",
        "rerankToken",
        "embedSecret",
        "dbPassword",
        # `apikey` squashed of case and separators, anywhere in the name: a
        # prefix or a suffix around the word cannot hide it from the detector.
        "embed-apikey",
        "embed_apikey",
        "embedApikey",
        "rerank-apikey",
        "X-apikey",
        "apikeyPrefix",
    )

    # A limit, not a secret: the credential word is a prefix or an inflection.
    NON_CREDENTIAL = (
        "maxTokens",
        "tokenBudget",
        "tokensPerMinute",
        "max_tokens",
        "tokensPerChunk",
        "tokenBudgetMs",
        "keychainPath",
        "monkey",
        "tokenize",
    )

    def test_credential_shaped_names_are_refused_as_credentials(self):
        for key in self.CREDENTIAL_SHAPED:
            with self.subTest(key=key):
                result = run_bridge(json.dumps({key: "sk-not-a-real-key"}))
                self.assertEqual(result.returncode, 1)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn("not allowed in the settings file", result.stderr)
                self.assertIn("NAN_API_KEY", result.stderr)
                self.assertNotIn("Unknown setting", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_non_credential_token_names_get_the_unknown_setting_error(self):
        for key in self.NON_CREDENTIAL:
            with self.subTest(key=key):
                result = run_bridge(json.dumps({key: 512}))
                # Still refused — the key does not exist — but for the true reason.
                self.assertEqual(result.returncode, 1)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn("Unknown setting", result.stderr)
                self.assertIn(key, result.stderr)
                self.assertNotIn("not allowed in the settings file", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_singular_limit_name_is_a_documented_limitation(self):
        """Deliberate, not accidental: the rule reads shape, not meaning.

        `maxToken` ends in `Token` exactly like `accessToken` does, and no shape
        separates a limit from a secret. A list of quantity prefixes (max, min,
        num) would be an allow-list that never ends -- totalToken, chunkToken,
        ctxToken -- and would still be guessing. So the singular compound is
        refused as a credential and both READMEs state the residual; the
        prefixed and inflected forms in NON_CREDENTIAL stay unknown keys.
        """
        result = run_bridge(json.dumps({"maxToken": 512}))
        self.assertEqual(result.returncode, 1)
        self.assertIn("Validation Error", result.stderr)
        self.assertIn("not allowed in the settings file", result.stderr)
        self.assertNotIn("Unknown setting", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_every_key_in_the_schema_passes_credential_detection(self):
        # The narrowing must not reject a supported key: the schema is the set of
        # names the detector may never flag.
        sys.path.insert(0, os.path.join(REPO_ROOT, "tools"))
        import settings_bridge

        for key in settings_bridge.SCHEMA:
            with self.subTest(key=key):
                self.assertFalse(settings_bridge.is_forbidden_key(key))


class TestBooleanIsNotAnInteger(unittest.TestCase):
    """`isinstance(True, int)` is `True` in Python, so a JSON boolean used to
    pass every integer key. The bridge then printed `NAN_RERANK_DEPTH=true`, and
    `tools/smart_retrieval_mcp.py` parses that line with
    `int(os.environ.get("NAN_RERANK_DEPTH", "20"))`, which raises. A settings
    file the user was told was valid therefore crashed the tool on its first
    call instead of being refused at load time.

    The refusal belongs to the schema, not to one key: every integer key refuses
    a boolean, with a message that says what to write instead.
    """

    BOOLEANS = (True, False)

    def test_every_integer_key_refuses_a_json_boolean(self):
        integer_keys = keys_of_type("integer")
        # Guard the guard: an empty or stale sweep would pass silently.
        self.assertIn("rerankDepth", integer_keys)
        self.assertIn("embedMaxChars", integer_keys)
        for key in integer_keys:
            for value in self.BOOLEANS:
                with self.subTest(key=key, value=json.dumps(value)):
                    result = run_bridge(json.dumps({key: value}))
                    self.assertEqual(result.returncode, 1, result.stdout)
                    self.assertIn("Validation Error", result.stderr)
                    self.assertIn(key, result.stderr)
                    self.assertIn("must be an integer", result.stderr)
                    self.assertIn("boolean", result.stderr)
                    self.assertEqual(result.stdout, "")

    def test_the_message_says_what_an_integer_looks_like(self):
        # A human reads this at load time; "got bool" is not actionable.
        result = run_bridge(json.dumps({"rerankDepth": True}))
        self.assertEqual(result.returncode, 1)
        self.assertIn("got a boolean", result.stderr)
        self.assertIn("whole number", result.stderr)

    def test_other_wrong_types_keep_their_own_refusal(self):
        # PRESERVE: only the boolean confusion is special-cased; a quoted number
        # and a fractional one are still refused for not being integers.
        for value in ("15", 15.5, [], {}):
            with self.subTest(value=value):
                result = run_bridge(json.dumps({"topK": value}))
                self.assertEqual(result.returncode, 1)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn("must be an integer, got", result.stderr)
                self.assertNotIn("boolean", result.stderr)
                self.assertEqual(result.stdout, "")

    def test_the_crashing_value_is_never_emitted(self):
        # The round trip that matters: whatever the bridge prints for an integer
        # key, the MCP parses with `int(<value>)`. A boolean file now prints
        # nothing, while `int("true")` -- the exact call the MCP made on the
        # line the old bridge printed -- is the crash that no longer happens.
        result = run_bridge(json.dumps({"rerankDepth": True, "topK": True}))
        self.assertEqual(result.returncode, 1)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("NAN_RERANK_DEPTH", result.stdout)
        self.assertNotIn("NAN_TOP_K", result.stdout)
        with self.assertRaises(ValueError):
            int("true")

    def test_every_integer_line_emitted_is_one_int_accepts(self):
        # The other half of the same round trip: for a valid file the bridge
        # prints a bare integer, so the MCP's int() cannot fail on it.
        for key in keys_of_type("integer"):
            with self.subTest(key=key):
                value = max(7, schema()[key].get("min", 0))
                result = run_bridge(json.dumps({key: value}))
                self.assertEqual(result.returncode, 0, result.stderr)
                lines = result.stdout.strip().split('\n')
                self.assertEqual(len(lines), 1)
                name, _, emitted = lines[0].partition('=')
                self.assertTrue(name.startswith("NAN_"))
                self.assertEqual(int(emitted), value)

    def test_boolean_keys_still_take_true_and_false(self):
        # PRESERVE: the boolean type itself is untouched -- rejecting a boolean
        # where an integer belongs must not reject it where a boolean belongs.
        result = run_bridge(
            json.dumps(
                {
                    "useEngramCandidates": True,
                    "reviewMode": False,
                    "enabled": True,
                }
            )
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout.strip().split('\n'), ["NAN_USE_ENGRAM_CANDIDATES=true"]
        )


class TestStringValuesStayOnOneLine(unittest.TestCase):
    """The bridge's output is one `KEY=value` line per variable, and the plugin
    builds the child environment by splitting it on newlines, so a string value
    that carries a line break injects a variable: `embedModel: "m\\nNAN_TOP_K=1"`
    validated and the second line reached the environment the tool runs with.
    That also let a settings file put `NAN_API_KEY` in the environment -- the one
    thing the schema refuses to hold -- and re-introduced the boolean-crash path
    through an integer variable that had never been validated as one.

    A value is one line, or it is refused. `urlparse` silently strips line
    breaks, so the URL keys needed this check too: a newline-carrying URL passed
    the URL validator and split the output line.
    """

    def _value_keys(self):
        for key in keys_of_type("string"):
            if schema()[key].get("format") == "url":
                yield key, "http://127.0.0.1:8000/v1\nNAN_TOP_K=1"
            else:
                yield key, "x\nNAN_TOP_K=1"

    def test_a_line_break_cannot_inject_a_variable(self):
        for key, value in self._value_keys():
            with self.subTest(key=key):
                result = run_bridge(json.dumps({key: value}))
                self.assertEqual(result.returncode, 1, result.stdout)
                self.assertIn("Validation Error", result.stderr)
                self.assertIn(key, result.stderr)
                self.assertIn("single line", result.stderr)
                self.assertEqual(result.stdout, "")
                self.assertNotIn("NAN_TOP_K", result.stdout)

    def test_a_carriage_return_is_refused(self):
        result = run_bridge(json.dumps({"embedModel": "m\rNAN_TOP_K=1"}))
        self.assertEqual(result.returncode, 1)
        self.assertIn("single line", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_a_nul_is_refused(self):
        # It would not break the line protocol, but no environment can hold it.
        result = run_bridge(json.dumps({"embedModel": "m\u0000x"}))
        self.assertEqual(result.returncode, 1)
        self.assertIn("single line", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_a_credential_smuggled_through_a_line_break_is_refused(self):
        result = run_bridge(
            json.dumps({"embedInstruction": "hi\nNAN_API_KEY=sk-not-a-real-key"})
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("single line", result.stderr)
        self.assertEqual(result.stdout, "")
        self.assertNotIn("NAN_API_KEY", result.stdout)
        self.assertNotIn("sk-not-a-real-key", result.stderr)

    def test_single_line_values_are_untouched(self):
        # PRESERVE: punctuation and spaces are ordinary text, not a line break.
        for value in ("retrieve: the relevant passage", "a=b c?d", "~/.engram/x.db"):
            with self.subTest(value=value):
                result = run_bridge(json.dumps({"embedInstruction": value}))
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(
                    result.stdout.strip().split('\n'),
                    [f"NAN_EMBED_INSTRUCTION={value}"],
                )


class TestValidFileOutputIsUnchanged(unittest.TestCase):
    """PRESERVE: a settings file that validated before this change still
    validates and still emits byte-identical output.

    Every mapped key is set to a valid value and the whole stdout is pinned as a
    literal: a change to any line, its order or its formatting fails here.
    """

    SETTINGS = {
        "provider": "nan",
        "fusion": "gated",
        "rerankDepth": 15,
        "topK": 5,
        "cachePath": "/tmp/embeddings.json",
        "rerankCachePath": "/tmp/scores.json",
        "engramDb": "~/.engram/engram.db",
        "useEngramCandidates": True,
        "telemetryPath": "/tmp/telemetry.jsonl",
        "telemetryMaxBytes": 1048576,
        "timeoutSeconds": 45,
        "maxRetries": 2,
        "embedBaseUrl": "http://127.0.0.1:8000/v1",
        "embedModel": "qwen3-embedding",
        "embedInstruction": (
            "Given a web search query, retrieve relevant passages that answer the query"
        ),
        "embedMaxChars": 512,
        "rerankBaseUrl": "https://api.nan.builders/v1",
        "rerankModel": "rerank",
        "reviewMode": False,
        "enabled": True,
        "repoRoot": "/tmp/repo",
        "transport": "native",
    }

    EXPECTED_STDOUT = (
        "NAN_PROVIDER=nan\n"
        "NAN_FUSION=gated\n"
        "NAN_RERANK_DEPTH=15\n"
        "NAN_TOP_K=5\n"
        "NAN_CACHE_PATH=/tmp/embeddings.json\n"
        "NAN_RERANK_CACHE_PATH=/tmp/scores.json\n"
        "NAN_ENGRAM_DB=~/.engram/engram.db\n"
        "NAN_USE_ENGRAM_CANDIDATES=true\n"
        "NAN_TELEMETRY_PATH=/tmp/telemetry.jsonl\n"
        "NAN_TELEMETRY_MAX_BYTES=1048576\n"
        "NAN_TIMEOUT=45\n"
        "NAN_MAX_RETRIES=2\n"
        "NAN_EMBED_BASE_URL=http://127.0.0.1:8000/v1\n"
        "NAN_EMBED_MODEL=qwen3-embedding\n"
        "NAN_EMBED_INSTRUCTION=Given a web search query, retrieve relevant passages that answer the query\n"
        "NAN_EMBED_MAX_CHARS=512\n"
        "NAN_RERANK_BASE_URL=https://api.nan.builders/v1\n"
        "NAN_RERANK_MODEL=rerank\n"
    )

    def test_the_whole_output_is_byte_identical(self):
        result = run_bridge(json.dumps(self.SETTINGS))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stderr, "")
        self.assertEqual(result.stdout, self.EXPECTED_STDOUT)

    def test_every_mapped_key_is_covered_by_that_golden_file(self):
        # The golden file is only evidence for the keys it sets.
        tools_dir = os.path.join(REPO_ROOT, "tools")
        if tools_dir not in sys.path:
            sys.path.insert(0, tools_dir)
        import settings_bridge

        self.assertEqual(set(settings_bridge.MAPPING) - set(self.SETTINGS), set())


if __name__ == "__main__":
    unittest.main()
