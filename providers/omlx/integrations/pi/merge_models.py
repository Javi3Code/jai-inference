#!/usr/bin/env python3
"""Merge live OMLX model discovery into Pi's models.json.

Only ``providers.omlx`` is rewritten. Every other provider and key in the file
survives with its value and key order intact, and fields inside the omlx block
that this script does not know about are carried over unchanged; the file itself
is re-rendered with two-space indentation. The write is atomic, keeps the
original file mode, and is skipped entirely when the result would be
byte-identical.

Only chat-capable models are mirrored: an upstream entry whose ``model_type`` is
``llm`` or ``vlm`` (compared case-insensitively, after stripping whitespace) is
published, and an entry with no usable ``model_type`` — missing, blank,
non-string — is kept because it cannot be classified. Every other model is
reported on stdout and left out.
"""

import argparse
import json
import os
import shutil
import sys
import tempfile
from datetime import datetime

DEFAULT_API_KEY = (
    "!python3 -c 'import json,os;"
    'print(json.load(open(os.path.expanduser("~/.omlx/settings.json")))["auth"]["api_key"])\''
)
DEFAULT_NAME = "oMLX (local)"
DEFAULT_API = "openai-completions"
MAX_OUTPUT_TOKENS = 32768
# The model types Pi can consume as a chat model. Anything else the server
# serves (audio_tts, embedding, ...) is not a chat model and is not published.
CHAT_MODEL_TYPES = ("llm", "vlm")


def fail(message):
    sys.stderr.write("sync-models: %s\n" % message)
    raise SystemExit(1)


def normalized_model_type(model):
    """The model type, stripped and lowercased, or None when it carries none.

    A blank string is no type at all, so it is unknown exactly like a missing
    one: ``None`` is the single representation of "cannot be classified".
    """
    value = model.get("model_type")
    if not isinstance(value, str):
        return None
    return value.strip().lower() or None


def is_chat_capable(model):
    """Whether Pi can consume this upstream model as a chat model.

    A missing, blank or non-string ``model_type`` is kept: the entry cannot be
    classified positively, so the historical behaviour stands. Only an
    explicitly non-chat type is excluded.
    """
    model_type = normalized_model_type(model)
    return model_type is None or model_type in CHAT_MODEL_TYPES


def backup_path(target):
    """A backup name that cannot collide with an earlier one in the same second."""
    stamp = datetime.now().strftime("%Y%m%d%H%M%S-%f")
    candidate = "%s.bak.%s" % (target, stamp)
    counter = 1
    while os.path.exists(candidate):
        counter += 1
        candidate = "%s.bak.%s-%d" % (target, stamp, counter)
    return candidate


def model_entry(model, previous):
    """Build one Pi model entry from an upstream model object.

    The previous entry is the starting point, so curated tuning (name,
    reasoning, or anything hand-written) keeps both its value and its position.
    """
    identifier = model.get("id")
    entry = dict(previous) if isinstance(previous, dict) else {}
    entry["id"] = identifier
    if not entry.get("name"):
        entry["name"] = identifier

    inputs = ["text"]
    if normalized_model_type(model) == "vlm":
        inputs.append("image")
    entry["input"] = inputs

    context = model.get("max_model_len")
    if isinstance(context, int) and context > 0:
        entry["contextWindow"] = context
        entry["maxTokens"] = min(context, MAX_OUTPUT_TOKENS)

    entry.setdefault("cost", {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0})
    return entry


def load_target(path):
    """Read the existing file, refusing anything that is not a usable document.

    Every refusal here happens before anything is opened for writing, so the
    file is never left in a state the user did not ask for. A read that fails
    (a directory, a permission problem) is a refusal too: an uncaught traceback
    is not a diagnostic.
    """
    if not os.path.exists(path):
        return {}, None
    try:
        with open(path, encoding="utf-8") as handle:
            text = handle.read()
    except OSError as exc:
        fail("%s cannot be read: %s; nothing was written" % (path, exc))
    if not text.strip():
        return {}, text
    try:
        data = json.loads(text)
    except ValueError as exc:
        fail("%s is not valid JSON: %s" % (path, exc))
    if not isinstance(data, dict):
        fail("%s must contain a JSON object at the top level" % path)
    return data, text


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


def main():
    parser = argparse.ArgumentParser(description="Merge OMLX discovery into models.json")
    parser.add_argument("--target", required=True, help="models.json to update")
    parser.add_argument("--models", required=True, help="JSON array written by `omlx models --json`")
    parser.add_argument("--base-url", required=True, help="base URL to record for the provider")
    parser.add_argument("--dry-run", action="store_true", help="report the plan without writing")
    parser.add_argument(
        "--allow-empty",
        action="store_true",
        help="write an empty model list when the server reports no chat models",
    )
    args = parser.parse_args()

    # Follow symlinks: the link is the user's arrangement, the file is the data.
    args.target = os.path.realpath(args.target)

    # The path here is sync-models.sh's scratch file, already gone by the time
    # anyone reads the message: name the source, not the temporary file.
    try:
        with open(args.models, encoding="utf-8") as handle:
            discovered_text = handle.read()
    except OSError as exc:
        fail("cannot read the model list from the server: %s" % exc)
    if not discovered_text.strip():
        # `omlx models --json` always prints an array, an empty one included, so
        # silence is a malfunction rather than an empty catalog: --allow-empty
        # deliberately does not cover it.
        fail("the model list from the server is empty; nothing was written")
    try:
        discovered = json.loads(discovered_text)
    except ValueError as exc:
        fail("the model list from the server is not valid JSON: %s" % exc)
    if not isinstance(discovered, list):
        fail("the model list from the server is not a JSON array of models")

    usable = [model for model in discovered if isinstance(model, dict) and model.get("id")]
    skipped = [model for model in usable if not is_chat_capable(model)]
    usable = [model for model in usable if is_chat_capable(model)]

    if skipped:
        print(
            "sync-models: skipped non-chat models: "
            + ", ".join(
                "%s (%s)" % (model["id"], normalized_model_type(model))
                for model in skipped
            )
        )

    if not usable and not args.allow_empty:
        if skipped:
            fail(
                "every model reported by the server is non-chat; refusing to empty "
                "providers.omlx (pass --allow-empty to do it on purpose)"
            )
        fail(
            "no models reported by the server; refusing to empty providers.omlx "
            "(pass --allow-empty to do it on purpose)"
        )

    data, original_text = load_target(args.target)

    providers = data.setdefault("providers", {})
    if not isinstance(providers, dict):
        fail("%s has a non-object providers key" % args.target)

    previous = providers.get("omlx")
    # A block the user wrote by hand in another shape is data, not a stale
    # cache: replacing it blindly would delete it without a trace. `null`
    # carries no data, so it still means "no block yet".
    if previous is not None and not isinstance(previous, dict):
        fail("%s has a non-object providers.omlx entry; nothing was written" % args.target)
    if not isinstance(previous, dict):
        previous = {}
    previous_models = {}
    for entry in previous.get("models") or []:
        if isinstance(entry, dict) and entry.get("id"):
            previous_models[entry["id"]] = entry

    block = dict(previous)
    block["name"] = previous.get("name") or DEFAULT_NAME
    block["baseUrl"] = args.base_url.rstrip("/")
    block["api"] = previous.get("api") or DEFAULT_API
    block["apiKey"] = previous.get("apiKey") or DEFAULT_API_KEY
    block["models"] = [
        model_entry(model, previous_models.get(model.get("id"))) for model in usable
    ]
    providers["omlx"] = block

    rendered = json.dumps(data, indent=2, ensure_ascii=False) + "\n"
    count = len(block["models"])
    changed = rendered != original_text

    new_ids = [model["id"] for model in block["models"]]
    added = [identifier for identifier in new_ids if identifier not in previous_models]
    removed = [identifier for identifier in previous_models if identifier not in new_ids]

    def report_changes():
        if added:
            print("  added:   " + ", ".join(added))
        if removed:
            print("  removed: " + ", ".join(removed))

    if args.dry_run:
        state = "would change" if changed else "no change"
        print("sync-models: dry-run, %d model(s), %s (%s)" % (count, state, args.target))
        return 0

    if not changed:
        print("sync-models: unchanged %s (%d models)" % (args.target, count))
        return 0

    if original_text is not None:
        try:
            shutil.copy2(args.target, backup_path(args.target))
        except OSError as exc:
            fail("cannot back up %s, nothing was written: %s" % (args.target, exc))

    try:
        mode = os.stat(args.target).st_mode & 0o777
    except OSError:
        mode = None

    write_atomic(args.target, rendered, mode)
    print("sync-models: updated %s (%d models)" % (args.target, count))
    report_changes()
    return 0


if __name__ == "__main__":
    sys.exit(main())
