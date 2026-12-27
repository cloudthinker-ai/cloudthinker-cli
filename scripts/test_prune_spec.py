import unittest

from prune_spec import ALLOWED_PATHS, prune


class PruneSpecTests(unittest.TestCase):
    def test_context_read_allowlist_drops_multipart_upload_operation(self):
        context_path = "/api/v1/cyber/apps/{app_id}/context"
        spec = {
            "paths": {
                path: (
                    {
                        "get": {"responses": {"200": {"description": "ok"}}},
                        "post": {
                            "requestBody": {
                                "content": {"multipart/form-data": {"schema": {}}}
                            },
                            "responses": {"201": {"description": "created"}},
                        },
                    }
                    if path == context_path
                    else {}
                )
                for path in ALLOWED_PATHS
            },
            "components": {"schemas": {}},
        }

        result = prune(spec)

        self.assertEqual(set(result["paths"][context_path]), {"get"})

    def test_connection_paths_keep_only_cli_methods_and_drop_credential_fields(self):
        detail = "/api/v1/builtin-connection/{builtin_id}"
        retry = "/api/v1/builtin-connection/{builtin_id}/retry"
        mcp_list = "/api/v1/mcp-connection"
        mcp_detail = "/api/v1/mcp-connection/{mcp_conn_id}"
        conflict = {
            "409": {
                "content": {
                    "application/json": {
                        "schema": {"$ref": "#/components/schemas/ConnectionErrorResponse"}
                    }
                }
            }
        }

        def ok(name):
            return {
                "200": {
                    "content": {
                        "application/json": {"schema": {"$ref": f"#/components/schemas/{name}"}}
                    }
                },
                **conflict,
            }

        operations = {
            detail: {
                "get": {"responses": ok("BuiltinConnectionDetail")},
                "post": {"responses": {"202": {"description": "installed"}}},
                "delete": {"responses": {"204": {"description": "removed"}}},
            },
            retry: {"post": {"responses": ok("BuiltinConnectionDetail")}},
            mcp_list: {
                "get": {"responses": ok("MCPConnectionPublic")},
                "post": {"responses": {"201": {"description": "created"}}},
            },
            mcp_detail: {
                "patch": {"responses": {"200": {"description": "updated"}}},
                "delete": {"responses": {"202": {"description": "disconnecting"}}},
            },
        }
        spec = {
            "paths": {path: operations.get(path, {}) for path in ALLOWED_PATHS},
            "components": {
                "schemas": {
                    "BuiltinConnectionDetail": {
                        "properties": {
                            "id": {"type": "string"},
                            "env": {"type": "array"},
                            "tools": {"type": "array"},
                            "config": {"type": "object"},
                        },
                        "required": ["id", "env", "tools"],
                    },
                    "MCPConnectionPublic": {
                        "properties": {
                            "id": {"type": "string"},
                            "config": {"$ref": "#/components/schemas/ConnectionMCPConfigPublic"},
                        },
                        "required": ["id", "config"],
                    },
                    "ConnectionMCPConfigPublic": {"properties": {"headers": {"type": "object"}}},
                    "ConnectionErrorResponse": {"properties": {"error": {"type": "object"}}},
                }
            },
        }

        result = prune(spec)

        self.assertEqual(set(result["paths"][detail]), {"get", "delete"})
        self.assertEqual(set(result["paths"][mcp_list]), {"get"})
        self.assertEqual(set(result["paths"][mcp_detail]), {"delete"})
        self.assertEqual(set(result["paths"][retry]), {"post"})
        self.assertEqual(set(result["paths"][retry]["post"]["responses"]), {"200"})
        schemas = result["components"]["schemas"]
        self.assertEqual(set(schemas), {"BuiltinConnectionDetail", "MCPConnectionPublic"})
        self.assertEqual(set(schemas["BuiltinConnectionDetail"]["properties"]), {"id"})
        self.assertEqual(schemas["MCPConnectionPublic"]["required"], ["id"])

    def test_connection_enums_accept_values_this_cli_does_not_know(self):
        status_ref = {"$ref": "#/components/schemas/ConnectionTestStatus"}
        spec = {
            "paths": {
                path: (
                    {"get": {"responses": {"200": {"content": {"application/json": {"schema": status_ref}}}}}}
                    if path == "/api/v1/builtin-connection/{builtin_id}/test-status"
                    else {}
                )
                for path in ALLOWED_PATHS
            },
            "components": {
                "schemas": {
                    "ConnectionTestStatus": {
                        "properties": {"phase": {"$ref": "#/components/schemas/ConnectionTestPhase"}},
                        "required": ["phase"],
                    },
                    "ConnectionTestPhase": {
                        "enum": ["queued", "succeeded"],
                        "title": "ConnectionTestPhase",
                        "description": "Test phase.",
                        "type": "string",
                    },
                }
            },
        }

        result = prune(spec)

        self.assertEqual(
            result["components"]["schemas"]["ConnectionTestPhase"],
            {"title": "ConnectionTestPhase", "description": "Test phase.", "type": "string"},
        )

    def test_shared_response_schemas_open_while_request_worker_and_untagged_unions_stay_strict(self):
        app_path = "/api/v1/cyber/apps/"
        worker_path = "/api/v1/executor-workers/assignments"

        def json_ref(name: str) -> dict[str, object]:
            return {"content": {"application/json": {"schema": {"$ref": f"#/components/schemas/{name}"}}}}

        spec = {
            "paths": {
                path: (
                    {
                        "post": {
                            "requestBody": json_ref("CreateOnly"),
                            "responses": {"200": json_ref("AppView")},
                        }
                    }
                    if path == app_path
                    else (
                        {"get": {"responses": {"200": json_ref("WorkerPayload")}}}
                        if path == worker_path
                        else {}
                    )
                )
                for path in ALLOWED_PATHS
            },
            "components": {
                "schemas": {
                    "CreateOnly": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {
                            "prefs": {"$ref": "#/components/schemas/SharedPrefs"},
                        },
                    },
                    "AppView": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {
                            "prefs": {
                                "anyOf": [
                                    {"$ref": "#/components/schemas/SharedPrefs"},
                                    {"type": "null"},
                                ]
                            },
                            "stop_rule": {"$ref": "#/components/schemas/StopRule"},
                            "untagged": {"$ref": "#/components/schemas/UntaggedBox"},
                        },
                    },
                    "SharedPrefs": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"style": {"type": "string"}},
                    },
                    "StopRule": {
                        "discriminator": {
                            "propertyName": "kind",
                            "mapping": {
                                "a": "#/components/schemas/RuleA",
                                "b": "#/components/schemas/RuleB",
                            },
                        },
                        "oneOf": [
                            {"$ref": "#/components/schemas/RuleA"},
                            {"$ref": "#/components/schemas/RuleB"},
                        ],
                    },
                    "RuleA": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"kind": {"type": "string", "enum": ["a"]}},
                    },
                    "RuleB": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"kind": {"type": "string", "enum": ["b"]}},
                    },
                    "UntaggedBox": {
                        "anyOf": [
                            {"$ref": "#/components/schemas/VariantX"},
                            {"$ref": "#/components/schemas/VariantY"},
                        ]
                    },
                    "VariantX": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"x": {"type": "string"}},
                    },
                    "VariantY": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"y": {"type": "string"}},
                    },
                    "WorkerPayload": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"id": {"type": "string"}},
                    },
                }
            },
        }

        result = prune(spec)
        schemas = result["components"]["schemas"]
        self.assertNotIn("additionalProperties", schemas["AppView"])
        self.assertNotIn("additionalProperties", schemas["SharedPrefs"])
        self.assertNotIn("additionalProperties", schemas["RuleA"])
        self.assertNotIn("additionalProperties", schemas["RuleB"])
        self.assertFalse(schemas["CreateOnly"]["additionalProperties"])
        self.assertFalse(schemas["WorkerPayload"]["additionalProperties"])
        self.assertFalse(schemas["VariantX"]["additionalProperties"])
        self.assertFalse(schemas["VariantY"]["additionalProperties"])

    def test_inline_path_untagged_union_and_mappingless_discriminator(self):
        app_path = "/api/v1/cyber/apps/"
        runs_path = "/api/v1/cyber/apps/{app_id}/runs"
        spec = {
            "paths": {
                path: (
                    {
                        "get": {
                            "responses": {
                                "200": {
                                    "content": {
                                        "application/json": {
                                            "schema": {
                                                "anyOf": [
                                                    {"$ref": "#/components/schemas/InlineA"},
                                                    {"$ref": "#/components/schemas/InlineB"},
                                                ]
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if path == app_path
                    else (
                        {
                            "get": {
                                "responses": {
                                    "200": {
                                        "content": {
                                            "application/json": {
                                                "schema": {
                                                    "discriminator": {"propertyName": "kind"},
                                                    "oneOf": [
                                                        {"$ref": "#/components/schemas/PropDiscA"},
                                                        {"$ref": "#/components/schemas/PropDiscB"},
                                                    ],
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if path == runs_path
                        else {}
                    )
                )
                for path in ALLOWED_PATHS
            },
            "components": {
                "schemas": {
                    "InlineA": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"a": {"type": "string"}},
                    },
                    "InlineB": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"b": {"type": "string"}},
                    },
                    "PropDiscA": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"kind": {"type": "string", "enum": ["a"]}},
                    },
                    "PropDiscB": {
                        "type": "object",
                        "additionalProperties": False,
                        "properties": {"kind": {"type": "string", "enum": ["b"]}},
                    },
                }
            },
        }

        result = prune(spec)
        schemas = result["components"]["schemas"]
        self.assertFalse(schemas["InlineA"]["additionalProperties"])
        self.assertFalse(schemas["InlineB"]["additionalProperties"])
        self.assertNotIn("additionalProperties", schemas["PropDiscA"])
        self.assertNotIn("additionalProperties", schemas["PropDiscB"])


if __name__ == "__main__":
    unittest.main()
