#!/usr/bin/env python3
from __future__ import annotations

import json
import sys

_OUTPOST_PATHS = frozenset(
    {
        "/api/v1/workspaces/{workspace_id}/executor-targets",
        "/api/v1/executor-targets/{target_id}",
        "/api/v1/executor-targets/{target_id}/worker-registrations",
    }
)

_WORKER_PATHS = frozenset(
    {
        "/api/v1/executor-workers/exchange",
        "/api/v1/executor-workers/register",
        "/api/v1/executor-workers/conformance",
        "/api/v1/executor-workers/heartbeat",
        "/api/v1/executor-workers/assignments",
        "/api/v1/executor-workers/assignments/{assignment_id}/artifact-grants",
        "/api/v1/executor-workers/assignments/{assignment_id}/artifact-grants/{grant_id}",
        "/api/v1/executor-workers/assignments/{assignment_id}/claim",
        "/api/v1/executor-workers/assignments/{assignment_id}/heartbeat",
        "/api/v1/executor-workers/assignments/{assignment_id}/release",
        "/api/v1/executor-workers/assignments/{assignment_id}/operations",
        "/api/v1/executor-workers/assignments/{assignment_id}/operations/{operation_id}/start",
        "/api/v1/executor-workers/assignments/{assignment_id}/operations/{operation_id}/result",
        "/api/v1/executor-workers/connections/announce",
        "/api/v1/executor-workers/connections/{alias}/health",
    }
)

_LOGIN_PATHS = frozenset(
    {
        "/api/v1/login/cli/token",
        "/api/v1/login/cli/device/start",
        "/api/v1/login/cli/device/token",
        "/api/v1/login/refresh",
        "/api/v1/login/logout",
        "/api/v1/cli/whoami",
        "/api/v1/workspaces/",
    }
)

_CHAT_PATHS = frozenset(
    {
        "/api/v1/cli/conversations/{conversation_id}/trace",
        "/api/v1/cli/conversations/search",
    }
)

_REVIEW_PATHS = frozenset(
    {
        "/api/v1/code-review/merge-requests/lookup",
        "/api/v1/code-review/setup/loupe-conversation",
        "/api/v1/code-review/setup/loupe-target/check",
    }
)

_OPTIMIZE_PATHS = frozenset(
    {
        "/api/v1/recommendations/",
    }
)

_POLICY_PATHS = frozenset(
    {
        "/api/v1/policy/export",
        "/api/v1/policy/import",
    }
)

_CYBER_PATHS = frozenset(
    {
        "/api/v1/cyber/apps/",
        "/api/v1/cyber/apps/{app_id}",
        "/api/v1/cyber/apps/{app_id}/domain-verification",
        "/api/v1/cyber/domains",
        "/api/v1/cyber/domains/{domain_id}/check",
        "/api/v1/cyber/apps/{app_id}/runs",
        "/api/v1/cyber/runs/{run_id}",
        "/api/v1/cyber/runs/{run_id}/cancel",
        "/api/v1/cyber/runs/{run_id}/bind",
        "/api/v1/cyber/runs/{run_id}/evidence",
        "/api/v1/cyber/runs/{run_id}/settle",
        "/api/v1/cyber/runs/{run_id}/checkpoint",
        "/api/v1/cyber/runs/{run_id}/plan",
        "/api/v1/cyber/runs/{run_id}/plan/{plan_id}/observations",
        "/api/v1/cyber/runs/{run_id}/coverage",
        "/api/v1/cyber/runs/{run_id}/surface",
        "/api/v1/cyber/runs/{run_id}/partition",
        "/api/v1/agent-cli/sessions/{conversation_id}/entries",
        "/api/v1/cyber/apps/{app_id}/findings",
        "/api/v1/cyber/apps/{app_id}/surface",
        "/api/v1/cyber/apps/{app_id}/context",
        "/api/v1/cyber/apps/{app_id}/context/{source_id}/content-url",
        "/api/v1/cyber/findings/{finding_id}",
        "/api/v1/cyber/findings/{finding_id}/download-pdf",
        "/api/v1/cyber/apps/{app_id}/findings/export-pdf",
    }
)

_CONNECTIONS_PATHS = frozenset(
    {
        "/api/v1/builtin-connection",
        "/api/v1/builtin-connection/{builtin_id}",
        "/api/v1/builtin-connection/{builtin_id}/test-status",
        "/api/v1/builtin-connection/{builtin_id}/retry",
        "/api/v1/mcp-connection",
        "/api/v1/mcp-connection/{mcp_conn_id}",
        "/api/v1/mcp-connection/{mcp_conn_id}/test-status",
    }
)

_AGENTS_PATHS = frozenset(
    {
        "/api/v1/agents/",
        "/api/v1/agents/custom/{agent_id}",
    }
)

_CLOUD_PATHS = frozenset(
    {
        "/api/v1/agent-cli/sessions",
        "/api/v1/agent-cli/connections",
        "/api/v1/agent-cli/skills/load",
        "/api/v1/agent-cli/tools/search",
        "/api/v1/agent-cli/executions",
        "/api/v1/agent-cli/executions/{task_id}",
        "/api/v1/agent-cli/writes",
        "/api/v1/agent-cli/writes/{write_id}",
        "/api/v1/agent-cli/writes/{write_id}/run",
        "/api/v1/agent-cli/sessions/{conversation_id}/writes",
    }
)

_REPORT_PATHS = frozenset({"/api/v1/client-events/cli-report"})

ALLOWED_PATHS = (
    _CLOUD_PATHS
    | _OUTPOST_PATHS
    | _WORKER_PATHS
    | _LOGIN_PATHS
    | _CHAT_PATHS
    | _REVIEW_PATHS
    | _OPTIMIZE_PATHS
    | _POLICY_PATHS
    | _CYBER_PATHS
    | _CONNECTIONS_PATHS
    | _AGENTS_PATHS
    | _REPORT_PATHS
)

_HTTP_METHODS = frozenset({"get", "put", "post", "delete", "patch", "options", "head"})
_GET_ONLY_PATHS = frozenset(
    {
        "/api/v1/cyber/apps/{app_id}/context",
        "/api/v1/builtin-connection",
        "/api/v1/builtin-connection/{builtin_id}/test-status",
        "/api/v1/mcp-connection",
        "/api/v1/mcp-connection/{mcp_conn_id}/test-status",
        "/api/v1/recommendations/",
        "/api/v1/agents/",
        "/api/v1/agents/custom/{agent_id}",
        "/api/v1/policy/export",
        "/api/v1/workspaces/",
    }
)
_POST_ONLY_PATHS = frozenset(
    {
        "/api/v1/code-review/setup/loupe-conversation",
        "/api/v1/policy/import",
    }
)
_DELETE_ONLY_PATHS = frozenset({"/api/v1/mcp-connection/{mcp_conn_id}"})
_GET_DELETE_PATHS = frozenset({"/api/v1/builtin-connection/{builtin_id}"})
_ONLY_METHODS = {
    **dict.fromkeys(_GET_ONLY_PATHS, frozenset({"get"})),
    **dict.fromkeys(_POST_ONLY_PATHS, frozenset({"post"})),
    **dict.fromkeys(_DELETE_ONLY_PATHS, frozenset({"delete"})),
    **dict.fromkeys(_GET_DELETE_PATHS, frozenset({"get", "delete"})),
}

_BUILTIN_CONNECTION_UNREAD = frozenset(
    {
        "env",
        "tools",
        "config",
        "builtin_connection_type",
        "connection_env_type",
        "environment",
        "aws_auth_method",
        "aws_external_id",
        "oauth_redirect_uri",
        "category",
        "classification",
        "suggested_alias",
        "connection_template_id",
        "host_key",
        "ssh_endpoint",
    }
)

_AGENT_UNREAD = frozenset(
    {
        "role",
        "instructions",
        "soul",
        "config",
        "avatar_svg_url",
        "is_manager",
        "is_available",
        "unavailable_reason",
        "is_status_locked",
        "is_custom",
        "created_at",
        "updated_at",
    }
)

_UNREAD_PROPERTIES = {
    "BuiltinConnectionsPublic": frozenset({"categories"}),
    "BuiltinConnectionPublic": _BUILTIN_CONNECTION_UNREAD,
    "BuiltinConnectionDetail": _BUILTIN_CONNECTION_UNREAD,
    "MCPConnectionPublic": frozenset({"config", "tools"}),
    "ConnectionMCPConfigPublic": frozenset({"headers"}),
    "ConnectionTestStatus": frozenset({"classification"}),
    "AgentPublic": _AGENT_UNREAD,
    "CustomAgentPublic": _AGENT_UNREAD,
    "WorkspaceWithRolePublic": frozenset(
        {
            "approval_level",
            "approval_mode",
            "auto_mode_enabled",
            "brand_chart_colors",
            "brand_company_name",
            "brand_logo_storage_key",
            "brand_primary_color",
            "cloud_connection_prefixes",
            "created_at",
            "description",
            "is_deleted",
            "is_interrupt_approver",
            "member_count",
            "notification_additional_emails",
            "organization_id",
            "owner_id",
            "policy_enforcement_enabled",
            "policy_templates_enabled",
            "pulse_auto_subscribe",
            "updated_at",
            "workers_enabled",
        }
    ),
}

_UNTYPED_ERROR_SCHEMAS = frozenset({"ConnectionErrorResponse"})

_OPEN_ENUM_SCHEMAS = frozenset(
    {
        "ConnectionStatus",
        "ConnectionTestPhase",
        "ConnectionDisconnectPhase",
        "AuthType",
        "MCPTransportType",
        "WorkspaceRole",
    }
)


def _drop_unread_properties(schemas: dict) -> dict:
    kept = dict(schemas)
    for name, dropped in _UNREAD_PROPERTIES.items():
        schema = kept.get(name)
        if not isinstance(schema, dict):
            continue
        schema = dict(schema)
        schema["properties"] = {
            key: value for key, value in schema.get("properties", {}).items() if key not in dropped
        }
        if "required" in schema:
            schema["required"] = [key for key in schema["required"] if key not in dropped]
        kept[name] = schema
    return kept


def _open_enums(schemas: dict) -> dict:
    opened = dict(schemas)
    for name in _OPEN_ENUM_SCHEMAS & set(opened):
        schema = opened[name]
        kept = {key: schema[key] for key in ("title", "description") if key in schema}
        opened[name] = {**kept, "type": "string"}
    return opened


def _drop_typed_error_responses(operation: dict) -> dict:
    responses = operation.get("responses")
    if not isinstance(responses, dict):
        return operation
    kept: dict = {}
    for status, response in responses.items():
        refs: set[str] = set()
        _collect_refs(response, refs)
        if str(status).startswith("2") or not refs & _UNTYPED_ERROR_SCHEMAS:
            kept[status] = response
    return {**operation, "responses": kept}


def _collect_refs(node: object, out: set[str]) -> None:
    if isinstance(node, dict):
        for key, value in node.items():
            if key == "$ref" and isinstance(value, str):
                out.add(value.rsplit("/", 1)[-1])
            else:
                _collect_refs(value, out)
    elif isinstance(node, list):
        for item in node:
            _collect_refs(item, out)


def _transitive_schemas(seeds: set[str], schemas: dict[str, object]) -> set[str]:
    seen: set[str] = set()
    stack = list(seeds)
    while stack:
        name = stack.pop()
        if name in seen:
            continue
        seen.add(name)
        schema = schemas.get(name)
        if schema is None:
            raise SystemExit(f"prune_spec: dangling $ref to missing schema '{name}'")
        found: set[str] = set()
        _collect_refs(schema, found)
        stack.extend(found - seen)
    return seen


def _is_tagged_union(
    node: dict[str, object],
    non_null: list[object],
    schemas: dict[str, object],
) -> bool:
    discriminator = node.get("discriminator")
    if not isinstance(discriminator, dict):
        return False
    key = discriminator.get("propertyName")
    if not isinstance(key, str) or not key:
        return False
    mapping = discriminator.get("mapping")
    if isinstance(mapping, dict) and len(mapping) > 0:
        return True
    if not non_null:
        return False
    for member in non_null:
        if not isinstance(member, dict) or not isinstance(member.get("$ref"), str):
            return False
        variant = schemas.get(member["$ref"].rsplit("/", 1)[-1])
        properties = variant.get("properties") if isinstance(variant, dict) else None
        tag = properties.get(key) if isinstance(properties, dict) else None
        enum_values = tag.get("enum") if isinstance(tag, dict) else None
        if not isinstance(enum_values, list) or len(enum_values) != 1:
            return False
    return True


def _collect_untagged_union_refs(
    node: object,
    schemas: dict[str, object],
    out: set[str],
) -> None:
    if isinstance(node, dict):
        for combinator in ("anyOf", "oneOf"):
            members = node.get(combinator)
            if not isinstance(members, list):
                continue
            non_null = [
                member
                for member in members
                if not (isinstance(member, dict) and member.get("type") == "null")
            ]
            if len(non_null) > 1 and not _is_tagged_union(node, non_null, schemas):
                for member in non_null:
                    if isinstance(member, dict) and isinstance(member.get("$ref"), str):
                        out.add(member["$ref"].rsplit("/", 1)[-1])
        for value in node.values():
            _collect_untagged_union_refs(value, schemas, out)
    elif isinstance(node, list):
        for item in node:
            _collect_untagged_union_refs(item, schemas, out)


def _accept_new_response_fields(
    paths: dict[str, dict[str, object]],
    schemas: dict[str, object],
) -> dict[str, object]:
    received: set[str] = set()
    strict: set[str] = set()
    for path, item in paths.items():
        worker_protocol = path in _WORKER_PATHS | _OUTPOST_PATHS
        for operation in item.values():
            if not isinstance(operation, dict):
                _collect_refs(operation, strict)
                continue
            if worker_protocol:
                _collect_refs(operation, strict)
            else:
                _collect_refs(operation.get("responses"), received)
    _collect_untagged_union_refs(paths, schemas, strict)
    for schema in schemas.values():
        _collect_untagged_union_refs(schema, schemas, strict)
    response_open = _transitive_schemas(received, schemas) - _transitive_schemas(strict, schemas)
    opened = dict(schemas)
    for name in response_open:
        schema = schemas[name]
        if isinstance(schema, dict) and schema.get("additionalProperties") is False:
            opened[name] = {
                key: value for key, value in schema.items() if key != "additionalProperties"
            }
    return opened


def prune_unused_schemas(spec: dict) -> None:
    components = spec.get("components")
    if not isinstance(components, dict) or "schemas" not in components:
        return
    seeds: set[str] = set()
    _collect_refs(spec.get("paths", {}), seeds)
    schemas = components["schemas"]
    kept = _transitive_schemas(seeds, schemas)
    components["schemas"] = {name: schemas[name] for name in sorted(kept)}


def prune(spec: dict) -> dict:
    missing = ALLOWED_PATHS - set(spec.get("paths", {}))
    if missing:
        raise SystemExit(f"prune_spec: allowlisted paths absent from spec: {sorted(missing)}")

    kept_paths: dict[str, dict] = {}
    for path in ALLOWED_PATHS:
        item = dict(spec["paths"][path])
        only = _ONLY_METHODS.get(path)
        if only is not None:
            item = {
                method: operation for method, operation in item.items() if method.lower() in only
            }
        for method in list(item):
            if method.lower() in _HTTP_METHODS:
                op = dict(item[method])
                op.pop("security", None)
                item[method] = _drop_typed_error_responses(op)
        kept_paths[path] = item

    pruned = dict(spec)
    pruned["paths"] = {p: kept_paths[p] for p in sorted(kept_paths)}
    components = dict(spec.get("components", {}))
    components.pop("securitySchemes", None)
    schemas = _open_enums(_drop_unread_properties(components.get("schemas", {})))
    components["schemas"] = _accept_new_response_fields(kept_paths, schemas)
    pruned["components"] = components
    pruned.pop("security", None)
    prune_unused_schemas(pruned)
    return pruned


def main() -> None:
    if len(sys.argv) != 3:
        raise SystemExit("usage: prune_spec.py <input.json> <output.json>")
    with open(sys.argv[1]) as fh:
        spec = json.load(fh)
    pruned = prune(spec)
    with open(sys.argv[2], "w") as fh:
        json.dump(pruned, fh, indent=2, sort_keys=True)
    n_paths = len(pruned["paths"])
    n_schemas = len(pruned["components"]["schemas"])
    print(f"prune_spec: kept {n_paths} paths, {n_schemas} schemas")


if __name__ == "__main__":
    main()
