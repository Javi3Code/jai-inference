#!/usr/bin/env python3
"""Refresh ``providers.nan.models`` in Pi's models.json from the NaN models endpoint.

Pi's ``providers.nan`` block carries a frozen model list, and the metered
provider adds and retires models. This helper reads the list the documented
endpoint ``https://api.nan.builders/v1/models`` serves and rewrites only
``providers.nan.models``: every other provider, every other key of the nan
block and the file's key order survive untouched, and so does every field of a
model the discovery still reports.

The list is read from the vendor endpoint directly, not from the local relay:
the same call through the relay's ``/v1/models`` hop reproducibly answers HTTP
400 from the vendor, while a direct call with the same key answers 200. The URL
guard accepts exactly two things before a socket is opened -- a loopback host,
which is how the deterministic tests serve a stub, and the known NaN models
endpoint itself -- and refuses every other host, so no run can quietly reach a
remote address that was not declared.

The curated fields are the user's, not this script's. A field that is already
present in a surviving entry -- ``name``, ``reasoning``, ``cost``,
``contextWindow``, ``maxTokens``, ``input`` and anything hand written -- is never
replaced by a value the vendor publishes, not even when the vendor contradicts
it. A field the entry does not have is filled from the mapping below, so an
entry an earlier refresh created with only ``id`` and ``name`` is enriched on the
next run instead of staying half described. The fill happens in place: the
curated keys keep their own order and each filled field is appended after them,
so a curated entry is never rebuilt or reordered.

A model the discovery publishes and the file did not have is derived from that
entry alone: every value comes from the vendor entry, except the conservative
floor for a number the vendor does not state. This is the whole mapping, and it
is the same one that fills an absent field of an existing entry:

    vendor field                      Pi field       rule
    --------------------------------  -------------  ------------------------
    display_name, else name, else id  name           first non-blank string
    supports_vision                   input          true adds "image" to
                                                     ["text"]; false is ["text"]
    context_window, else              contextWindow  the first positive integer
      max_input_tokens                               the vendor states, minus
                                                     max_output_tokens when
                                                     max_tokens_semantics is
                                                     exactly "total" (never
                                                     below max_output_tokens);
                                                     128000 when the vendor
                                                     states no positive window
    max_output_tokens                 maxTokens      a positive integer only;
                                                     4096 when the vendor states
                                                     none
    supports_reasoning                reasoning      the stated boolean

``max_tokens_semantics: "total"`` means the output cap counts inside the context
window, so the catalog publishes the stated window minus the stated output cap,
never below that cap. Only a stated string equal to ``total`` triggers the
subtraction; an absent field or any other value keeps the stated window as it
is. A model whose vendor entry states no positive window or output cap gets the
conservative floor of 128000 tokens of window and 4096 of output -- a floor for
an unstated number, not a measurement -- and a stated value is never overridden.

Everything else the vendor publishes is deliberately dropped, because Pi has no
field with that meaning and inventing one would invent a capability: ``cost``
(the discovery prices nothing), ``mode``, ``function_calling_endpoints`` and the
``supports_function_calling`` / ``supports_json_object`` /
``supports_response_schema`` / ``supports_tool_choice`` /
``supports_parallel_function_calling`` flags (Pi always offers tools; no model
field says a model refuses them), ``supports_mid_conversation_system``,
``reasoning_effort_levels`` and ``supports_none_reasoning_effort`` (Pi's
``thinkingLevelMap`` maps Pi's own levels to provider values, and the vendor is
not stated to use those level names, so no level is mapped and ``reasoning``
keeps only the boolean), ``supports_audio_input`` (Pi's ``input`` vocabulary is
"text" and "image" only, exactly the enumeration in Pi's own
``models.schema.json``), and the envelope fields ``created``, ``object`` and
``owned_by``. An entry carrying nothing but its id and mode is added as id and
name plus the two floor numbers, and an existing entry the vendor describes no
further gains only those floor numbers when absent: absence of other metadata
stays absence, never a guessed capability.

The credential comes from the macOS keychain, never from ``models.json``: the
``NAN_API_KEY`` environment variable when it is set, otherwise the generic
password item ``NAN_KEY`` read with
``security find-generic-password -s NAN_KEY -w``. With neither source holding a
key the helper refuses and names ``task -g nan:check``, which checks that item
without printing it. The key is sent as the ``Authorization`` header to the
known NaN models endpoint and is never printed, logged, persisted, or placed in
an argument list -- the only process this helper spawns is that fixed keychain
lookup, whose argv names the service and nothing else. The block's own
``apiKey`` field is data the merge preserves untouched; it is never read as a
credential.

Every failure is a refusal that leaves the file byte-identical, and every
refusal happens before anything is opened for writing. The write itself is
atomic (``mkstemp`` + ``fsync`` + ``os.replace`` in the target's own directory,
then the directory itself is flushed), keeps the original file mode, and is
skipped entirely when the result would be byte-identical. The previous file is
copied to ``models.json.bak.<timestamp>-<microseconds>`` before a write, with a
unique name per change.

Environment:
    NAN_MODEL_SYNC_TIMEOUT   per-request timeout in seconds (default 10)
    NAN_MODEL_SYNC_ALLOW_URL one exact URL the guard accepts in addition to a
                             loopback host and the known NaN models endpoint.
                             A test-only escape: no script here sets it and
                             neither does the installed job
"""

import argparse
import ipaddress
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime

DEFAULT_TIMEOUT = 10.0
MAX_BODY_BYTES = 4 * 1024 * 1024
ALLOWED_SCHEMES = ("http", "https")
# The one remote destination this refresh may read: the documented NaN models
# endpoint. The match is exact -- scheme, host, path -- so no port, query,
# fragment or userinfo can ride along with it.
DEFAULT_MODEL_LIST_URL = "https://api.nan.builders/v1/models"
KNOWN_SCHEME = "https"
KNOWN_NETLOC = "api.nan.builders"
KNOWN_PATH = "/v1/models"
ALLOW_URL_ENV_VAR = "NAN_MODEL_SYNC_ALLOW_URL"
# The credential sources, in precedence order: the environment first, so a
# caller can override without touching the keychain, then the keychain item the
# rest of this workspace already uses (`task -g nan:key`, `nan:check`,
# `nan:bruno` and the Bruno collection all read this same item).
KEY_ENV_VAR = "NAN_API_KEY"
KEYCHAIN_SERVICE = "NAN_KEY"
KEY_HINT = (
    "no NaN API key: NAN_API_KEY is not set and the keychain has no usable "
    "%s item. Nothing was written. Check that item with "
    "`task -g nan:check`, which prints its length and never the key"
    % KEYCHAIN_SERVICE
)


class Refusal(Exception):
    """A condition this helper refuses to act on. The file is never touched."""


# The fields an existing entry may gain from the vendor record, in the order they
# are appended when they are absent. A field that is already present is never
# replaced: the fill only ever adds what the user has not stated.
ENRICHABLE_FIELDS = ("name", "input", "contextWindow", "maxTokens", "reasoning")

# Conservative floor for a model whose discovery states no positive window or
# output cap: 128000 tokens of window and 4096 of output. This is a floor for an
# unstated number, not a measurement; a stated value is never overridden.
DEFAULT_CONTEXT_WINDOW = 128000
DEFAULT_MAX_TOKENS = 4096

# The models endpoint also serves non-chat endpoints -- embedding, rerank, TTS,
# STT, image and video generation -- and ``providers.nan.models`` is a chat
# catalog: an id that is not a chat model, surfaced there, is a model Pi's picker
# offers and the chat endpoint answers 404 for. The endpoint's own ``mode`` field
# is the authority: an entry that states any mode other than ``chat`` is not a
# chat model. The id set below is the fallback for entries that state no mode, and
# carries the ids the vendor documents as non-chat endpoints -- the same guard the
# pi-nan-provider plugin ships as its ``NON_CHAT_MODEL_IDS``.
NON_CHAT_MODEL_IDS = frozenset({
    "qwen3-embedding",  # embedding endpoint
    "rerank",           # rerank endpoint
    "kokoro",           # text-to-speech (TTS)
    "whisper",          # speech-to-text (STT)
    "flux-2-klein",     # image generation
    "qwen-image-2.1",   # image generation
    "minimax-h3",       # video generation
})


def is_chat_model(entry, identifier):
    """Whether a vendor entry belongs in the chat catalog.

    The endpoint's ``mode`` is the authority: an entry that states a mode other
    than ``chat`` is a non-chat endpoint (embedding, rerank, TTS, STT, image or
    video generation) and never a chat model. An entry that states no mode falls
    back to the documented non-chat ids above.
    """
    mode = entry.get("mode")
    if isinstance(mode, str) and mode.strip():
        return mode.strip() == "chat"
    return identifier not in NON_CHAT_MODEL_IDS


def fail(message):
    sys.stderr.write("sync-models: %s\n" % message)
    raise SystemExit(1)


def shown(value):
    """A URL with any userinfo removed: a base URL may carry a credential."""
    if value is None:
        return "unset"
    text = str(value)
    return re.sub(r"//[^/@]*@", "//", text)


def is_loopback(host):
    """Whether ``host`` names this machine's own loopback interface."""
    if not host:
        return False
    name = host.strip().strip("[]").lower()
    if name == "localhost" or name.endswith(".localhost"):
        return True
    try:
        address = ipaddress.ip_address(name)
    except ValueError:
        return False
    mapped = getattr(address, "ipv4_mapped", None)
    if mapped is not None:
        address = mapped
    return address.is_loopback


def is_known_endpoint(parsed):
    """Whether a parsed URL is exactly the documented NaN models endpoint."""
    if parsed.scheme != KNOWN_SCHEME or parsed.netloc != KNOWN_NETLOC:
        return False
    if parsed.path.rstrip("/") != KNOWN_PATH:
        return False
    return not parsed.query and not parsed.fragment


def url_shape(parsed):
    """The comparable shape of a parsed URL, for the exact-URL override."""
    return (
        parsed.scheme.lower(),
        parsed.netloc.lower(),
        parsed.path.rstrip("/"),
        parsed.query,
        parsed.fragment,
    )


def allowed_url_override():
    """The one exact URL the documented test-only escape was set to, if any."""
    raw = os.environ.get(ALLOW_URL_ENV_VAR)
    if raw is None or not raw.strip():
        return None
    return raw.strip()


def override_shape(allow_url):
    """The shape of the override URL, or ``None`` when it cannot be read.

    An unreadable override must never widen the guard: it is treated as absent,
    so the URL under test is refused like any other undeclared host.
    """
    try:
        return url_shape(urllib.parse.urlsplit(allow_url))
    except ValueError:
        return None


def check_relay_url(url, allow_url=None):
    """Validate the model-list URL before anything is dialled.

    Two destinations are accepted: a loopback host, which is how the
    deterministic tests serve their stub, and the known NaN models endpoint
    itself. Every other host is refused before a socket is opened, so no run can
    quietly reach a remote address nobody declared. ``allow_url`` is the
    documented test-only escape -- one exact URL, never a host pattern -- and it
    is never set by the scripts here.
    """
    try:
        parsed = urllib.parse.urlsplit(url)
    except ValueError as exc:
        raise Refusal("the model-list URL %s cannot be parsed: %s" % (shown(url), exc))
    if parsed.scheme not in ALLOWED_SCHEMES:
        raise Refusal(
            "the model-list URL %s must be an http or https URL, not %r"
            % (shown(url), parsed.scheme)
        )
    if not parsed.hostname:
        raise Refusal("the model-list URL %s names no host" % shown(url))
    if is_loopback(parsed.hostname):
        return parsed
    if is_known_endpoint(parsed):
        return parsed
    if allow_url is not None and url_shape(parsed) == override_shape(allow_url):
        return parsed
    raise Refusal(
        "the model-list URL %s is neither a loopback host nor the known NaN models "
        "endpoint %s, so this sync refused before connecting (%s overrides it for "
        "one exact URL, for tests only)"
        % (shown(url), DEFAULT_MODEL_LIST_URL, ALLOW_URL_ENV_VAR)
    )


def request_timeout():
    """The per-request timeout, or a refusal when the value is unusable."""
    raw = os.environ.get("NAN_MODEL_SYNC_TIMEOUT")
    if raw is None or not raw.strip():
        return DEFAULT_TIMEOUT
    try:
        value = float(raw)
    except ValueError:
        raise Refusal("NAN_MODEL_SYNC_TIMEOUT=%r is not a number" % raw)
    if value <= 0:
        raise Refusal("NAN_MODEL_SYNC_TIMEOUT=%r must be greater than zero" % raw)
    return value


class RefusalRedirects(urllib.request.HTTPRedirectHandler):
    """The documented endpoint answers the model list itself; no redirect is followed.

    Following one would carry the caller's ``Authorization`` header to whatever
    host the answer names, which is exactly the remote destination this sync
    refuses to talk to. The URL in the refusal has any userinfo removed.
    """

    def redirect_request(self, request, file, code, message, headers, new_url):
        raise Refusal(
            "the models endpoint answered HTTP %s with a redirect to %s; this sync "
            "does not follow redirects, nothing was written" % (code, shown(new_url))
        )


def fetch_model_list(url, api_key, timeout):
    """GET the model list from the endpoint. The key never leaves this call."""
    request = urllib.request.Request(
        url, method="GET", headers={"Accept": "application/json"}
    )
    if api_key:
        request.add_header("Authorization", "Bearer " + api_key)
    opener = urllib.request.build_opener(RefusalRedirects)
    try:
        with opener.open(request, timeout=timeout) as response:
            body = response.read(MAX_BODY_BYTES + 1)
    except urllib.error.HTTPError as exc:
        # The status is the diagnostic. The body is not echoed: it belongs to
        # the upstream and says nothing a status does not say better.
        raise Refusal(
            "the models endpoint answered HTTP %s for the model list; nothing was "
            "written" % exc.code
        )
    except (urllib.error.URLError, OSError) as exc:
        reason = getattr(exc, "reason", exc)
        raise Refusal(
            "cannot read the model list from %s: %s; nothing was written"
            % (shown(url), reason)
        )
    except ValueError:
        # An unusable header value is a refusal, never a traceback: the message
        # must not repeat the value it came from.
        raise Refusal(
            "the request for %s could not be built from this file's values; "
            "nothing was written" % shown(url)
        )
    if len(body) > MAX_BODY_BYTES:
        raise Refusal(
            "the model list from the models endpoint is larger than %d bytes; nothing "
            "was written" % MAX_BODY_BYTES
        )
    return body


def model_entries(body):
    """The usable discovered models, each carrying its raw vendor entry.

    The endpoint answers the provider's OpenAI-shaped document, so the list is
    ``{"object": "list", "data": [...]}``; a bare array or a ``models`` array is
    accepted too, because both shapes exist in the wild. Entries without a
    usable id cannot be published, so they are dropped here and counted. Entries
    the endpoint marks as a non-chat endpoint -- its ``mode``, or a documented
    non-chat id -- are dropped here too, because ``providers.nan.models`` is a
    chat catalog and a non-chat id in it is a model the chat endpoint 404s on.

    Each usable model is a small record -- ``{"id": ..., "vendor": entry}`` --
    rather than a pair, so the derivation keeps every field the vendor stated
    and no second read of the document is needed.
    """
    if not body.strip():
        # A silent answer is a malfunction, not an empty catalog:
        # --allow-empty deliberately does not cover it.
        raise Refusal("the models endpoint answered with an empty body; nothing was written")
    try:
        document = json.loads(body.decode("utf-8"))
    except (ValueError, UnicodeDecodeError) as exc:
        raise Refusal("the models endpoint's model list is not valid JSON: %s" % exc)

    if isinstance(document, dict):
        entries = document.get("data")
        if entries is None:
            entries = document.get("models")
    elif isinstance(document, list):
        entries = document
    else:
        entries = None
    if not isinstance(entries, list):
        raise Refusal("the models endpoint's model list is not a JSON array of models")

    models = []
    seen = set()
    for entry in entries:
        if not isinstance(entry, dict):
            continue
        identifier = entry.get("id")
        if not isinstance(identifier, str) or not identifier.strip():
            continue
        identifier = identifier.strip()
        if identifier in seen:
            continue
        if not is_chat_model(entry, identifier):
            continue
        seen.add(identifier)
        models.append({"id": identifier, "vendor": entry})
    return models, len(entries)


def stated_boolean(entry, field):
    """The field's value when the vendor states it as a boolean, else ``None``.

    ``None`` is the single representation of "the vendor did not state this", so
    a field the discovery omits can never become a capability here.
    """
    value = entry.get(field)
    return value if isinstance(value, bool) else None


def stated_count(entry, *fields):
    """The first of ``fields`` the vendor states as a positive integer.

    ``bool`` is an ``int`` in Python, so it is excluded explicitly: a ``true``
    where a count belongs is not a number this sync may publish.
    """
    for field in fields:
        value = entry.get(field)
        if isinstance(value, bool) or not isinstance(value, int):
            continue
        if value > 0:
            return value
    return None


def vendor_name(entry, identifier):
    """The display name the vendor states, else the id.

    ``display_name`` is the field the endpoint publishes; ``name`` is what the
    OpenAI-shaped document uses, and is accepted so a discovery in that shape is
    understood; the id is the last resort. Nothing is derived from the model
    name itself.
    """
    for field in ("display_name", "name"):
        value = entry.get(field)
        if isinstance(value, str) and value.strip():
            return value.strip()
    return identifier


def derived_entry(record):
    """The Pi entry for a model the file did not have, from stated values only.

    Every field here is derived from one vendor field with the same meaning, and
    is left out entirely when the vendor does not state it. See the module
    docstring for the mapping and for what is deliberately omitted.
    """
    identifier = record["id"]
    entry = record["vendor"]
    derived = {"id": identifier, "name": vendor_name(entry, identifier)}

    vision = stated_boolean(entry, "supports_vision")
    if vision is not None:
        derived["input"] = ["text", "image"] if vision else ["text"]

    context = stated_count(entry, "context_window", "max_input_tokens")
    output = stated_count(entry, "max_output_tokens")
    # "total" means the output cap is counted inside the window, so only that
    # stated window is reduced, and never below the stated output cap.
    if (
        entry.get("max_tokens_semantics") == "total"
        and context is not None
        and output is not None
    ):
        context = max(context - output, output)
    derived["contextWindow"] = (
        context if context is not None else DEFAULT_CONTEXT_WINDOW
    )
    derived["maxTokens"] = output if output is not None else DEFAULT_MAX_TOKENS

    reasoning = stated_boolean(entry, "supports_reasoning")
    if reasoning is not None:
        derived["reasoning"] = reasoning

    return derived


def enriched_entry(survivor, record):
    """The curated entry, with the fields it omits filled from the vendor record.

    ``survivor`` is the user's entry and every field it carries is the user's: it
    is copied through with its own value and its own key order, whatever the
    vendor says about that model. Only a field the entry does not have is filled,
    and only from a value the vendor states, so an entry an earlier refresh left
    with nothing but ``id`` and ``name`` gains ``input``, ``contextWindow``,
    ``maxTokens`` and ``reasoning`` on the next run -- and nothing else.

    The fill is in place: the curated keys keep their positions and each filled
    field is appended in ``ENRICHABLE_FIELDS`` order, which makes the result a
    function of the two inputs. Running the same discovery twice therefore
    appends nothing the second time and the file stays byte-identical.
    """
    filled = dict(survivor)
    derived = derived_entry(record)
    gained = []
    for field in ENRICHABLE_FIELDS:
        if field in filled or field not in derived:
            continue
        filled[field] = derived[field]
        gained.append(field)
    return filled, gained


def backup_path(target):
    """A backup name that cannot collide with an earlier one in the same second."""
    stamp = datetime.now().strftime("%Y%m%d%H%M%S-%f")
    candidate = "%s.bak.%s" % (target, stamp)
    counter = 1
    while os.path.exists(candidate):
        counter += 1
        candidate = "%s.bak.%s-%d" % (target, stamp, counter)
    return candidate


def load_target(path):
    """Read and validate the document; every refusal happens before a write."""
    if not os.path.exists(path):
        fail("no models.json at %s; nothing was written" % path)
    try:
        with open(path, encoding="utf-8") as handle:
            text = handle.read()
    except OSError as exc:
        fail("%s cannot be read: %s; nothing was written" % (path, exc))
    if not text.strip():
        fail("%s is empty; nothing was written" % path)
    try:
        data = json.loads(text)
    except ValueError as exc:
        fail("%s is not valid JSON: %s; nothing was written" % (path, exc))
    if not isinstance(data, dict):
        fail("%s must contain a JSON object at the top level; nothing was written" % path)
    providers = data.get("providers")
    if not isinstance(providers, dict):
        fail("%s has a non-object providers key; nothing was written" % path)
    block = providers.get("nan")
    if block is None:
        fail(
            "no providers.nan block in %s; run scripts/install-gentle-shell.sh "
            "--wire-pi first, nothing was written" % path
        )
    if not isinstance(block, dict):
        fail("%s has a non-object providers.nan entry; nothing was written" % path)
    return data, providers, block, text


def checked_key(value, source):
    """The key, once it is something this helper can put in a header.

    A control character cannot travel in a header value, and the message must not
    repeat what it came from: it names the source, never the value.
    """
    if any(ord(character) < 0x20 or ord(character) == 0x7F for character in value):
        raise Refusal(
            "%s carries a control character, so it is not a header value this sync "
            "can send; nothing was written" % source
        )
    return value


def keychain_key():
    """``(key, problem)`` from the keychain item, using a fixed argv.

    The lookup is the same one the rest of this workspace uses, and it is the
    only process this helper ever spawns. Its argument list names the service and
    nothing else, so no run can put a credential in an argv, and its stdout is
    read in-process and never echoed.
    """
    binary = shutil.which("security")
    if binary is None:
        return None, "security(1), the keychain lookup, is not on PATH"
    try:
        completed = subprocess.run(
            [binary, "find-generic-password", "-s", KEYCHAIN_SERVICE, "-w"],
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            check=False,
        )
    except OSError:
        # Nothing about a failed spawn is worth echoing: the message would only
        # repeat a path, and this sync has one actionable instruction already.
        return None, "security(1) could not be run"
    if completed.returncode != 0:
        return None, "the keychain item %s was not found" % KEYCHAIN_SERVICE
    value = completed.stdout.decode("utf-8", "replace").strip()
    if not value:
        return None, "the keychain item %s is empty" % KEYCHAIN_SERVICE
    return value, None


def resolve_api_key():
    """The credential to send: ``NAN_API_KEY``, else the ``NAN_KEY`` keychain item.

    ``models.json`` is never a credential source: its ``providers.nan.apiKey`` is
    data the merge preserves, and a ``!command`` value there is another program's
    lookup syntax this helper neither reads nor executes.
    """
    raw = os.environ.get(KEY_ENV_VAR)
    if raw is not None and raw.strip():
        return checked_key(raw.strip(), KEY_ENV_VAR)
    value, problem = keychain_key()
    if value is None:
        raise Refusal("%s (%s)" % (KEY_HINT, problem))
    return checked_key(value, "the keychain item %s" % KEYCHAIN_SERVICE)


def sync_directory(directory):
    """Make the rename durable, best effort.

    ``os.replace`` is atomic, but the directory entry it creates is only on disk
    after the directory itself is flushed. A failure here cannot corrupt the
    file: the new content is already in place, so it is not worth an error.
    """
    try:
        descriptor = os.open(directory, os.O_RDONLY)
    except OSError:
        return
    try:
        os.fsync(descriptor)
    except OSError:
        pass
    finally:
        os.close(descriptor)


def write_atomic(path, text, mode):
    """Write ``text`` to ``path`` in one step, or not at all.

    The new content is written and flushed to a temporary file in the target's
    own directory -- the same filesystem, so the final rename cannot be a copy
    -- and only then renamed over the target. A failure before the rename leaves
    the previous file untouched; the temporary file is always removed.
    """
    directory = os.path.dirname(os.path.abspath(path)) or "."
    os.makedirs(directory, exist_ok=True)
    descriptor, temporary = tempfile.mkstemp(dir=directory, prefix=".models.", suffix=".json")
    try:
        with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
            handle.write(text)
            handle.flush()
            os.fsync(handle.fileno())
        if mode is not None:
            os.chmod(temporary, mode)
        os.replace(temporary, path)
        sync_directory(directory)
    finally:
        if os.path.exists(temporary):
            os.unlink(temporary)


def merge(block, models):
    """The block with its model list replaced, every other value untouched."""
    previous = {}
    for entry in block.get("models") or []:
        if isinstance(entry, dict) and isinstance(entry.get("id"), str) and entry["id"].strip():
            previous[entry["id"]] = entry

    entries = []
    added = []
    filled = []
    for record in models:
        identifier = record["id"]
        survivor = previous.get(identifier)
        if isinstance(survivor, dict):
            # The user's curation, in their own key order: every field it has is
            # kept as it is, and only the fields it omits are filled from the
            # vendor record, so a curated value is never replaced.
            entry, gained = enriched_entry(survivor, record)
            entries.append(entry)
            if gained:
                filled.append(identifier)
        else:
            entries.append(derived_entry(record))
            added.append(identifier)
    removed = [
        identifier
        for identifier in previous
        if identifier not in {record["id"] for record in models}
    ]
    return entries, added, filled, removed


def main():
    parser = argparse.ArgumentParser(
        description="Refresh providers.nan.models in models.json from the NaN models "
        "endpoint"
    )
    parser.add_argument("--target", required=True, help="models.json to update")
    parser.add_argument(
        "--url",
        required=True,
        help="the model-list URL; the launcher's default is %s" % DEFAULT_MODEL_LIST_URL,
    )
    parser.add_argument("--dry-run", action="store_true", help="report the plan without writing")
    parser.add_argument(
        "--allow-empty",
        action="store_true",
        help="write an empty model list when the models endpoint reports no model",
    )
    args = parser.parse_args()

    # Follow symlinks: the link is the user's arrangement, the file is the data.
    args.target = os.path.realpath(args.target)

    try:
        check_relay_url(args.url, allowed_url_override())
        timeout = request_timeout()
        data, providers, block, original_text = load_target(args.target)
        api_key = resolve_api_key()
        body = fetch_model_list(args.url, api_key, timeout)
        models, reported = model_entries(body)
    except Refusal as exc:
        fail(str(exc))

    if not models and not args.allow_empty:
        if reported:
            fail(
                "the models endpoint reported no usable model id in %d entries; refusing "
                "to empty providers.nan.models (pass --allow-empty to do it on purpose)"
                % reported
            )
        fail(
            "the models endpoint reported no models; refusing to empty "
            "providers.nan.models (pass --allow-empty to do it on purpose)"
        )

    entries, added, filled, removed = merge(block, models)
    block["models"] = entries
    providers["nan"] = block

    rendered = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    count = len(entries)
    changed = rendered != original_text

    def report_changes():
        if added:
            print("  added:   " + ", ".join(added))
        if filled:
            print("  filled:  " + ", ".join(filled))
        if removed:
            print("  removed: " + ", ".join(removed))

    if args.dry_run:
        state = "would change" if changed else "no change"
        print("sync-models: dry-run, %d model(s), %s (%s)" % (count, state, args.target))
        report_changes()
        return 0

    if not changed:
        print("sync-models: unchanged %s (%d models)" % (args.target, count))
        return 0

    try:
        shutil.copy2(args.target, backup_path(args.target))
    except OSError as exc:
        fail("cannot back up %s, nothing was written: %s" % (args.target, exc))

    try:
        mode = os.stat(args.target).st_mode & 0o777
    except OSError:
        mode = None

    try:
        write_atomic(args.target, rendered, mode)
    except OSError as exc:
        fail("cannot write %s: %s" % (args.target, exc))
    print("sync-models: updated %s (%d models)" % (args.target, count))
    report_changes()
    return 0


if __name__ == "__main__":
    sys.exit(main())
