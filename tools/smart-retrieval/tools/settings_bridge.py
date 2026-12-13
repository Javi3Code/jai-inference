import json
import os
import re
import sys
from urllib.parse import urlparse
from typing import Any, Dict, List, Optional, Union

# Mapping of setting keys to environment variable names
# This is the single source of truth for the bridge.
MAPPING = {
    "provider": "NAN_PROVIDER",
    "fusion": "NAN_FUSION",
    "rerankDepth": "NAN_RERANK_DEPTH",
    "topK": "NAN_TOP_K",
    "cachePath": "NAN_CACHE_PATH",
    # The rerank cache is its own file with its own variable; a plugin user who can
    # move `cachePath` must be able to move the scores it sits beside, instead of
    # being stuck with the default next to the embedding cache.
    "rerankCachePath": "NAN_RERANK_CACHE_PATH",
    "engramDb": "NAN_ENGRAM_DB",
    "useEngramCandidates": "NAN_USE_ENGRAM_CANDIDATES",
    "telemetryPath": "NAN_TELEMETRY_PATH",
    "telemetryMaxBytes": "NAN_TELEMETRY_MAX_BYTES",
    "timeoutSeconds": "NAN_TIMEOUT",
    "maxRetries": "NAN_MAX_RETRIES",
    # Each retrieval capability can be served by a different OpenAI-compatible
    # server. These are deliberately last: a settings file that only uses the
    # legacy keys emits exactly the lines it emitted before, in the same order.
    "embedBaseUrl": "NAN_EMBED_BASE_URL",
    "embedModel": "NAN_EMBED_MODEL",
    # The query-side task instruction. It sits with the embed keys because that is
    # where it acts, and placing it here moves no existing line: a key that is
    # absent or null emits nothing, and the keys a settings file does set keep
    # their order.
    "embedInstruction": "NAN_EMBED_INSTRUCTION",
    # The pre-embedding text cap. It sits beside the instruction because both act
    # on the embedding path, and placing it here moves no existing line: a key
    # that is absent or null emits nothing.
    "embedMaxChars": "NAN_EMBED_MAX_CHARS",
    "rerankBaseUrl": "NAN_RERANK_BASE_URL",
    "rerankModel": "NAN_RERANK_MODEL",
}

# Schema for validation
SCHEMA = {
    "provider": {"type": "string", "enum": ["auto", "nan", "keyword", "openai"]},
    "fusion": {"type": "string", "enum": ["weighted", "rrf", "gated"]},
    "rerankDepth": {"type": "integer", "min": 1},
    "topK": {"type": "integer", "min": 1},
    "cachePath": {"type": "string", "nullable": True},
    # A filesystem path, not an endpoint: deliberately no "format": "url", so
    # `-`, `off` and a relative path stay legal. A path is not a secret either, so
    # the name must pass the credential detector untouched (it does: its trailing
    # word is `Path`, not a credential word).
    "rerankCachePath": {"type": "string", "nullable": True},
    "engramDb": {"type": "string", "nullable": True},
    "useEngramCandidates": {"type": "boolean"},
    "telemetryPath": {"type": "string", "nullable": True},
    "telemetryMaxBytes": {"type": "integer", "min": 1024, "nullable": True},
    "timeoutSeconds": {"type": "integer", "min": 1},
    "maxRetries": {"type": "integer", "min": 0},
    # Endpoint keys: nullable, so an untouched install keeps both capabilities
    # on the shared fallback and only the server the user names moves.
    # "format": "url" means an http(s) URL without embedded credentials.
    "embedBaseUrl": {"type": "string", "format": "url", "nullable": True},
    "embedModel": {"type": "string", "nullable": True},
    # Free text -- an instruction sentence, not a path and not an endpoint -- so
    # deliberately no "format": "url". `null` (what the shipped example holds)
    # emits nothing and leaves the instruction off.
    "embedInstruction": {"type": "string", "nullable": True},
    # An integer, deliberately with no "min": the provider reads any
    # non-positive value as "cap off" (src/providers.py,
    # resolve_embed_max_chars), so `0` and a negative number are legal ways to
    # state off and only a positive integer turns the cap on. What the schema
    # does enforce is the shape, because a quoted number would reach the
    # environment as text the provider cannot parse and silently mean off.
    "embedMaxChars": {"type": "integer", "nullable": True},
    "rerankBaseUrl": {"type": "string", "format": "url", "nullable": True},
    "rerankModel": {"type": "string", "nullable": True},
    "reviewMode": {"type": "boolean", "nullable": True},
    # Plugin-level switches: they decide HOW the capability is registered, so
    # they intentionally have no environment mapping.
    "enabled": {"type": "boolean"},
    "repoRoot": {"type": "string", "nullable": True},
    "transport": {"type": "string", "enum": ["native", "mcp"]},
}

# A key belongs in the environment, never in a repo-adjacent settings file.
FORBIDDEN_KEYS = {"apiKey", "apikey", "api_key", "NAN_API_KEY", "token", "secret"}

# The explicit set cannot cover the prefixed variants a per-capability setting
# invites, so the rule looks at the *shape* of the name instead of trying to
# anticipate every prefix.
#
# Refused as a credential:
#   - `apikey` squashed of case and separators, anywhere in the name: api_key,
#     api-key, apikey, embedApiKey, embedApikey, embed-apikey, apikeyPrefix,
#     NAN_EMBED_API_KEY;
#   - `token`, `secret`, `password`, `passwd` as a whole snake/kebab segment
#     (`embed_token`, `db_password`, `token`);
#   - a camelCase name whose **trailing** word is one of those singular words
#     (`embedApiKey`, `accessToken`, `dbPassword`).
#
# Deliberately NOT a credential: a name that only *carries* the word as a
# prefix or an inflection -- `maxTokens`, `tokenBudget`, `tokensPerMinute`,
# `max_tokens`, `keychainPath`, `monkey`, `tokenize`. Those fall through to the
# ordinary unknown-setting error, which is the true reason.
#
# ONE documented residual: the singular compound `maxToken` ends in `Token`
# exactly like `accessToken` does, and no shape separates a limit from a secret.
# A list of quantity prefixes (max, min, num) would be an allow-list that never
# ends (totalToken, chunkToken, ctxToken) and would still be guessing, so it is
# refused as a credential on purpose. Both READMEs say so, and
# test_singular_limit_name_is_a_documented_limitation pins it.
CREDENTIAL_WORDS = frozenset({"token", "secret", "password", "passwd"})
CREDENTIAL_TRAILING_WORDS = (
    "Key",
    "Token",
    "Secret",
    "Password",
    "Passwd",
)


def is_forbidden_key(key: str) -> bool:
    if key in FORBIDDEN_KEYS:
        return True

    # Squash case and separators first, so neither can hide a credential: one
    # check covers api_key, api-key, apikey, embedApiKey, embedApikey,
    # embed-apikey, apikeyPrefix and NAN_EMBED_API_KEY.
    if "apikey" in re.sub(r"[^a-z0-9]", "", key.lower()):
        return True

    if re.search(r"[_\-]", key) or key.islower():
        # snake_case, kebab-case or a single lowercase word: the credential word
        # must be a whole segment, never a substring, so `max_tokens`, `monkey`
        # and `tokenize` stay ordinary unknown keys.
        segments = [s for s in re.split(r"[^a-z0-9]+", key.lower()) if s]
        return any(segment in CREDENTIAL_WORDS for segment in segments)

    # camelCase / PascalCase: only the trailing word names the credential.
    return key.endswith(CREDENTIAL_TRAILING_WORDS)


def validate_url(key: str, value: str) -> None:
    """Reject anything the provider would turn into a malformed request.

    Parsed rather than pattern-matched, so `ftp://host`, a bare `host:port`,
    `http://` and a padded value are all refused at load time with a message
    that names the key, instead of failing on the first retrieval call.
    """
    if value != value.strip():
        raise ValueError(f"Setting '{key}' must be an http(s) URL, got '{value}'")

    parsed = urlparse(value)
    # A userinfo section is a credential in the settings file, which is the one
    # thing this schema refuses to hold.
    if parsed.username is not None or parsed.password is not None:
        raise ValueError(
            f"Setting '{key}' must not carry a credential. "
            "Put the key in the environment as NAN_API_KEY (or NAN_EMBED_API_KEY / "
            f"NAN_RERANK_API_KEY) instead. Expected an http(s) URL without user info, got '{value}'"
        )
    if parsed.scheme not in ("http", "https") or not parsed.netloc:
        raise ValueError(f"Setting '{key}' must be an http(s) URL, got '{value}'")


# The bridge prints one `KEY=value` line per variable, and the plugin builds the
# child environment by splitting that output on newlines. A value that spans
# lines therefore smuggles a whole variable past every name check -- including
# `NAN_API_KEY`, the one thing this file refuses to hold -- and can override a
# key (say `NAN_RERANK_DEPTH=true`) that was never validated as what it is. A
# NUL is refused one step later for the same reason: no environment holds it.
LINE_BREAKERS = ("\n", "\r", "\x00")


def validate_single_line(key: str, value: str) -> None:
    """Reject a value that would not stay inside its own output line.

    Deliberately does not echo the value, which may be the credential this file
    is not allowed to carry. `urlparse` strips line breaks before parsing, so the
    URL keys need this too: `http://host/v1\\nNAN_API_KEY=...` used to pass the
    URL validator and split the line it was printed on.
    """
    if any(character in value for character in LINE_BREAKERS):
        raise ValueError(
            f"Setting '{key}' must be a single line of text, got a value containing "
            "a line break or a NUL character. Each setting is printed as one "
            "KEY=value line and reaches the tool through the environment, so a "
            "line break would silently inject another variable."
        )


def validate_setting(key: str, value: Any) -> None:
    if is_forbidden_key(key):
        raise ValueError(
            f"Setting '{key}' is not allowed in the settings file. "
            "Put the key in the environment as NAN_API_KEY instead."
        )
    if key not in SCHEMA:
        raise ValueError(
            f"Unknown setting '{key}'. Known keys: {', '.join(sorted(SCHEMA))}"
        )
    if key not in SCHEMA:
        # If it's not in schema, we allow it but it won't be mapped to an env var
        # Unless it's reviewMode which we handle specially.
        return

    spec = SCHEMA[key]
    expected_type = spec["type"]
    
    # Nullability check
    if value is None:
        if spec.get("nullable"):
            return
        else:
            raise ValueError(f"Setting '{key}' cannot be null")

    # Type check
    if expected_type == "string":
        if not isinstance(value, str):
            raise ValueError(f"Setting '{key}' must be a string, got {type(value).__name__}")
        validate_single_line(key, value)
    if expected_type == "integer":
        # `isinstance(True, int)` is True in Python, so this has to come before
        # the plain `int` check: a JSON boolean used to pass every integer key
        # and reach the environment as `NAN_RERANK_DEPTH=true`, which the MCP
        # parses with `int()` and crashes on. Refused for every integer key, not
        # only the one a review happened to notice, and with a message that says
        # what to write instead. (`False` for a key with a `min` used to fail
        # only by accident, on the comparison, complaining about the range.)
        if isinstance(value, bool):
            raise ValueError(
                f"Setting '{key}' must be an integer, got a boolean "
                f"({json.dumps(value)}). true/false is a switch, not a number: "
                "write a whole number, e.g. 10."
            )
        if not isinstance(value, int):
            raise ValueError(f"Setting '{key}' must be an integer, got {type(value).__name__}")
    if expected_type == "boolean" and not isinstance(value, bool):
        raise ValueError(f"Setting '{key}' must be a boolean, got {type(value).__name__}")

    # Enum check
    if "enum" in spec and value not in spec["enum"]:
        raise ValueError(f"Setting '{key}' has invalid value '{value}'. Expected one of: {spec['enum']}")

    # Min check
    if "min" in spec and value < spec["min"]:
        raise ValueError(f"Setting '{key}' must be at least {spec['min']}, got {value}")

    # Format check
    if spec.get("format") == "url":
        validate_url(key, value)

def _apply_env(settings: dict) -> None:
    """Settings are the single source of truth; env is how the modules see them."""
    for key, env_var in MAPPING.items():
        value = settings.get(key)
        if value is None:
            continue
        os.environ[env_var] = str(value).lower() if isinstance(value, bool) else str(value)


def _call(settings: dict, tool: str, args_json: str) -> int:
    """One-shot invocation used by the native Pi tools.

    Deliberately reuses the same instrumented execution path the MCP server
    uses, so the native and MCP transports cannot drift apart.
    """
    _apply_env(settings)
    sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
    import smart_retrieval_mcp as mcp

    args = json.loads(args_json) if args_json else {}
    if tool == "smart_search":
        results, error = mcp.run_smart_search(
            args.get("query", ""),
            keyword_results=args.get("keyword_results"),
            top_k=args.get("top_k", 10),
        )
        payload = {"error": error} if error is not None else results
    elif tool == "find_related":
        results, error = mcp.run_find_related(
            args["obs_id"],
            content=args.get("content"),
            corpus=args.get("corpus"),
            top_k=args.get("top_k", 5),
        )
        payload = {"error": error} if error is not None else results
    else:
        sys.stderr.write(f"unknown tool {tool!r}; expected smart_search | find_related\n")
        return 2
    print(json.dumps(payload, ensure_ascii=False))
    return 0


def main():
    if len(sys.argv) < 2:
        sys.stderr.write(
            "Usage: settings_bridge.py <settings.json> [--call smart_search|find_related --args '<json>']\n"
        )
        sys.exit(1)

    settings_path = sys.argv[1]
    if not os.path.exists(settings_path):
        sys.stderr.write(f"Error: Settings file not found: {settings_path}\n")
        sys.exit(1)

    try:
        with open(settings_path, "r", encoding="utf-8") as f:
            settings = json.load(f)
    except Exception as e:
        sys.stderr.write(f"Error: Failed to parse JSON: {str(e)}\n")
        sys.exit(1)

    # 1. Validate all settings
    for key, value in settings.items():
        try:
            validate_setting(key, value)
        except ValueError as e:
            sys.stderr.write(f"Validation Error: {str(e)}\n")
            sys.exit(1)

    if "--call" in sys.argv:
        tool = sys.argv[sys.argv.index("--call") + 1]
        args_json = ""
        if "--args" in sys.argv:
            args_json = sys.argv[sys.argv.index("--args") + 1]
        sys.exit(_call(settings, tool, args_json))

    # 2. Generate the environment mapping
    for key, env_var in MAPPING.items():
        if key in settings:
            value = settings[key]
            if value is None:
                continue
            
            if isinstance(value, bool):
                value_str = str(value).lower()
            else:
                value_str = str(value)
            
            print(f"{env_var}={value_str}")

if __name__ == "__main__":
    main()
