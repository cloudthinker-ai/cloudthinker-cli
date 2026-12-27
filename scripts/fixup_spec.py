#!/usr/bin/env python3
from __future__ import annotations

import json
import sys

from prune_spec import prune_unused_schemas

SPEC_TITLE = "Cloud Thinker"
DEVICE_TOKEN_PATH = "/api/v1/login/cli/device/token"
API_ERROR_REF = "#/components/schemas/ApiErrorResponse"
LEGACY_STATUS_VALUES = {
    "FindingStatus": ("open", "resolved"),
    "RunChangeKind": ("resolved",),
    "RunChangeGroup": ("resolved",),
}
LEGACY_COUNT_FIELDS = {
    "RunPublic": {"findings_fixed": ("findings_resolved", "Findings Resolved")},
}
NEWER_RESPONSE_FIELDS = {
    "LoupeSetupReadinessView": ("stage",),
}


def _fix_nullable(node: object) -> object:
    if isinstance(node, list):
        return [_fix_nullable(item) for item in node]
    if not isinstance(node, dict):
        return node

    node = {key: _fix_nullable(value) for key, value in node.items()}

    for combinator in ("anyOf", "oneOf"):
        members = node.get(combinator)
        if not isinstance(members, list):
            continue
        non_null = [m for m in members if not (isinstance(m, dict) and m.get("type") == "null")]
        has_null = len(non_null) != len(members)
        if not has_null:
            continue
        if (
            combinator == "anyOf"
            and len(non_null) == 2
            and {"type": "integer"} in non_null
            and {"type": "number"} in non_null
        ):
            non_null = [{"type": "number"}]
        if len(non_null) == 1:
            merged = dict(non_null[0])
            merged["nullable"] = True
            for key, value in node.items():
                if key != combinator:
                    merged.setdefault(key, value)
            return merged
        node[combinator] = non_null
        node["nullable"] = True
    return node


def _fix_exclusive_bounds(node: object) -> None:
    if isinstance(node, dict):
        for bound in ("exclusiveMinimum", "exclusiveMaximum"):
            value = node.get(bound)
            if isinstance(value, (int, float)) and not isinstance(value, bool):
                base = "minimum" if bound == "exclusiveMinimum" else "maximum"
                node[base] = value
                node[bound] = True
        for value in node.values():
            _fix_exclusive_bounds(value)
    elif isinstance(node, list):
        for item in node:
            _fix_exclusive_bounds(item)


def _dedupe_operation_ids(spec: dict) -> None:
    seen: set[str] = set()
    renamed: list[str] = []
    for path_item in spec.get("paths", {}).values():
        if not isinstance(path_item, dict):
            continue
        for op in path_item.values():
            if not isinstance(op, dict) or "operationId" not in op:
                continue
            op_id = op["operationId"]
            if op_id in seen:
                suffix = 2
                while f"{op_id}_{suffix}" in seen:
                    suffix += 1
                op_id = f"{op_id}_{suffix}"
                op["operationId"] = op_id
                renamed.append(op_id)
            seen.add(op_id)
    if renamed:
        print(f"fixup_spec: WARNING deduped operationIds: {renamed}", file=sys.stderr)


def _pin_title(spec: dict) -> None:
    info = spec.get("info")
    if isinstance(info, dict):
        info["title"] = SPEC_TITLE


def _keep_typed_device_poll_error(spec: dict) -> None:
    operation = spec.get("paths", {}).get(DEVICE_TOKEN_PATH, {}).get("post", {})
    responses = operation.get("responses")
    if isinstance(responses, dict):
        responses.pop("422", None)


def _response_json_schema(response: object) -> object | None:
    if not isinstance(response, dict):
        return None
    content = response.get("content")
    if not isinstance(content, dict):
        return None
    media_type = content.get("application/json")
    if not isinstance(media_type, dict):
        return None
    return media_type.get("schema")


def _is_generic_api_error(response: object) -> bool:
    return _response_json_schema(response) == {"$ref": API_ERROR_REF}


def _normalize_error_responses(spec: dict) -> None:
    for path_item in spec.get("paths", {}).values():
        if not isinstance(path_item, dict):
            continue
        for operation in path_item.values():
            if not isinstance(operation, dict):
                continue
            responses = operation.get("responses")
            if not isinstance(responses, dict):
                continue
            validation_schema = _response_json_schema(responses.get("422"))
            default_schema = _response_json_schema(responses.get("default"))
            if validation_schema is not None and validation_schema == default_schema:
                responses.pop("422")
            for status in ("default", "4XX", "5XX"):
                if _is_generic_api_error(responses.get(status)):
                    responses.pop(status)


def _require_tags_for_discriminator(schemas: dict[str, object], container: dict[str, object]) -> None:
    discriminator = container.get("discriminator")
    if not isinstance(discriminator, dict):
        return
    key = discriminator.get("propertyName")
    if not isinstance(key, str) or not key:
        return
    references: list[str] = []
    mapping = discriminator.get("mapping")
    if isinstance(mapping, dict) and mapping:
        references = [ref for ref in mapping.values() if isinstance(ref, str)]
    else:
        for combinator in ("oneOf", "anyOf"):
            members = container.get(combinator)
            if isinstance(members, list):
                references.extend(
                    member["$ref"]
                    for member in members
                    if isinstance(member, dict) and isinstance(member.get("$ref"), str)
                )
    for reference in references:
        variant = schemas.get(reference.rsplit("/", 1)[-1])
        if not isinstance(variant, dict):
            continue
        properties = variant.get("properties")
        tag = properties.get(key) if isinstance(properties, dict) else None
        if not isinstance(tag, dict):
            continue
        enum_values = tag.get("enum")
        if isinstance(enum_values, list) and len(enum_values) == 1 and tag.get("default") in enum_values:
            tag.pop("default")
            required = variant.setdefault("required", [])
            if isinstance(required, list) and key not in required:
                required.append(key)


def _require_discriminator_tags(spec: dict[str, object]) -> None:
    components = spec.get("components")
    schemas = components.get("schemas") if isinstance(components, dict) else None
    if not isinstance(schemas, dict):
        return
    for schema in schemas.values():
        if not isinstance(schema, dict):
            continue
        _require_tags_for_discriminator(schemas, schema)
        properties = schema.get("properties")
        if not isinstance(properties, dict):
            continue
        for field in properties.values():
            if isinstance(field, dict):
                _require_tags_for_discriminator(schemas, field)


_CONSTRAINT_KEYWORDS = ("enum", "pattern", "minLength", "maxLength")


def _title_constrained_properties(spec: dict) -> None:
    for name, schema in spec.get("components", {}).get("schemas", {}).items():
        for key, field in schema.get("properties", {}).items():
            if any(keyword in field for keyword in _CONSTRAINT_KEYWORDS):
                field["title"] = f"{name}_{key}"


def _drop_nullable_optional_headers(spec: dict) -> None:
    for operations in spec.get("paths", {}).values():
        for operation in operations.values():
            if not isinstance(operation, dict):
                continue
            for parameter in operation.get("parameters", []):
                if parameter.get("in") == "header" and not parameter.get("required"):
                    parameter.get("schema", {}).pop("nullable", None)


def _accept_legacy_status_values(spec: dict) -> None:
    schemas = spec.get("components", {}).get("schemas", {})
    for name, legacy in LEGACY_STATUS_VALUES.items():
        values = schemas.get(name, {}).get("enum")
        if values is not None:
            values.extend(value for value in legacy if value not in values)


def _accept_legacy_count_fields(spec: dict) -> None:
    schemas = spec.get("components", {}).get("schemas", {})
    for name, renames in LEGACY_COUNT_FIELDS.items():
        properties = schemas.get(name, {}).get("properties")
        if properties is None:
            continue
        for field, (old, title) in renames.items():
            if field not in properties:
                continue
            properties[field].pop("default", None)
            properties.setdefault(old, {"title": title, "type": properties[field]["type"]})


def _accept_missing_newer_fields(spec: dict) -> None:
    schemas = spec.get("components", {}).get("schemas", {})
    for name, fields in NEWER_RESPONSE_FIELDS.items():
        required = schemas.get(name, {}).get("required")
        if required is not None:
            required[:] = [field for field in required if field not in fields]


def fixup(spec: dict) -> dict:
    spec = _fix_nullable(spec)
    _fix_exclusive_bounds(spec)
    _dedupe_operation_ids(spec)
    _pin_title(spec)
    _keep_typed_device_poll_error(spec)
    _normalize_error_responses(spec)
    _require_discriminator_tags(spec)
    _title_constrained_properties(spec)
    _drop_nullable_optional_headers(spec)
    _accept_legacy_status_values(spec)
    _accept_legacy_count_fields(spec)
    _accept_missing_newer_fields(spec)
    prune_unused_schemas(spec)
    return spec


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: fixup_spec.py <input.json> <output.json>")
    with open(sys.argv[1]) as fh:
        spec = json.load(fh)
    spec = fixup(spec)
    with open(sys.argv[2], "w") as fh:
        json.dump(spec, fh, indent=2, sort_keys=True)
        fh.write("\n")
    print("fixup_spec: applied CLI codegen compatibility fixes")


if __name__ == "__main__":
    main()
