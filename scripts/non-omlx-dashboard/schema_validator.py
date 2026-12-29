#!/usr/bin/env python3
"""Minimal JSON-schema (draft-07 subset) validator, stdlib only.

Implements exactly the keywords used by local-model-stats-v1.schema.json:
$ref (#/definitions/...), type (string or list), const, enum, pattern,
minLength, minProperties, required, properties, additionalProperties
(boolean or schema), propertyNames, items and anyOf.
"""

import re

_TYPES = {
    "object": lambda v: isinstance(v, dict),
    "array": lambda v: isinstance(v, list),
    "string": lambda v: isinstance(v, str),
    "boolean": lambda v: isinstance(v, bool),
    "null": lambda v: v is None,
    "integer": lambda v: isinstance(v, int) and not isinstance(v, bool),
    "number": lambda v: isinstance(v, (int, float)) and not isinstance(v, bool),
}


def _resolve_ref(root, ref):
    if not ref.startswith("#/"):
        raise ValueError("unsupported $ref: %s" % ref)
    node = root
    for part in ref[2:].split("/"):
        node = node[part]
    return node


def validate(instance, schema, root=None, path="$"):
    """Return the list of validation errors for instance against schema."""
    if root is None:
        root = schema
    errors = []
    _validate(instance, schema, root, path, errors)
    return errors


def _validate(instance, schema, root, path, errors):
    if "$ref" in schema:
        _validate(instance, _resolve_ref(root, schema["$ref"]), root, path, errors)
        return

    if "anyOf" in schema:
        matched = False
        for branch in schema["anyOf"]:
            trial = []
            _validate(instance, branch, root, path, trial)
            if not trial:
                matched = True
                break
        if not matched:
            errors.append("%s: does not match any allowed shape" % path)
            return

    if "type" in schema:
        types = schema["type"] if isinstance(schema["type"], list) else [schema["type"]]
        if not any(_TYPES.get(t, lambda v: False)(instance) for t in types):
            errors.append("%s: expected type %s, got %s"
                          % (path, "/".join(types), type(instance).__name__))
            return

    if "const" in schema and instance != schema["const"]:
        errors.append("%s: expected const %r" % (path, schema["const"]))
    if "enum" in schema and instance not in schema["enum"]:
        errors.append("%s: %r is not one of %s" % (path, instance, schema["enum"]))

    if isinstance(instance, str):
        if "pattern" in schema and re.search(schema["pattern"], instance) is None:
            errors.append("%s: does not match pattern %s" % (path, schema["pattern"]))
        if "minLength" in schema and len(instance) < schema["minLength"]:
            errors.append("%s: shorter than %d character(s)" % (path, schema["minLength"]))

    if isinstance(instance, dict):
        if "minProperties" in schema and len(instance) < schema["minProperties"]:
            errors.append("%s: fewer than %d properties" % (path, schema["minProperties"]))
        for key in schema.get("required", []):
            if key not in instance:
                errors.append("%s: missing required property %r" % (path, key))
        properties = schema.get("properties", {})
        for key, value in instance.items():
            child_path = "%s.%s" % (path, key)
            if "propertyNames" in schema:
                _validate(key, schema["propertyNames"], root, child_path, errors)
            if key in properties:
                _validate(value, properties[key], root, child_path, errors)
                continue
            additional = schema.get("additionalProperties", True)
            if additional is False:
                errors.append("%s: additional property %r is not allowed" % (path, key))
            elif isinstance(additional, dict):
                _validate(value, additional, root, child_path, errors)

    if isinstance(instance, list) and "items" in schema:
        for index, item in enumerate(instance):
            _validate(item, schema["items"], root, "%s[%d]" % (path, index), errors)

    return errors
