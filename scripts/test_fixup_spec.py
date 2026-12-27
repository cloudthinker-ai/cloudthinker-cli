import unittest

from fixup_spec import fixup


class FixupSpecTests(unittest.TestCase):
    def test_nullable_integer_or_number_keeps_one_number_type(self):
        schema = {
            "title": "Timeout",
            "anyOf": [{"type": "integer"}, {"type": "number"}, {"type": "null"}],
        }
        self.assertEqual(fixup(schema), {
            "title": "Timeout",
            "type": "number",
            "nullable": True,
        })

    def test_distinct_inline_bounds_do_not_share_generated_type(self):
        schemas = {
            "Large": {"type": "object", "properties": {"content": {"type": "string", "title": "Content", "maxLength": 200}}},
            "Small": {"type": "object", "properties": {"content": {"type": "string", "title": "Content", "maxLength": 20}}},
        }
        paths = {f"/{name}": {"get": {"responses": {"200": {"content": {"application/json": {"schema": {"$ref": f"#/components/schemas/{name}"}}}}}}} for name in schemas}
        result = fixup({"paths": paths, "components": {"schemas": schemas}})
        schemas = result["components"]["schemas"]
        self.assertEqual(schemas["Large"]["properties"]["content"]["title"], "Large_content")
        self.assertEqual(schemas["Small"]["properties"]["content"]["title"], "Small_content")
        self.assertEqual(schemas["Large"]["properties"]["content"]["maxLength"], 200)
        self.assertEqual(schemas["Small"]["properties"]["content"]["maxLength"], 20)
        self.assertEqual(fixup(result), result)

    def test_top_level_discriminator_requires_variant_tag_and_drops_default(self):
        schemas = {
            "StopRule": {
                "discriminator": {
                    "propertyName": "kind",
                    "mapping": {
                        "completion": "#/components/schemas/CompletionStopRule",
                        "duration": "#/components/schemas/DurationStopRule",
                    },
                },
                "oneOf": [
                    {"$ref": "#/components/schemas/CompletionStopRule"},
                    {"$ref": "#/components/schemas/DurationStopRule"},
                ],
            },
            "CompletionStopRule": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["completion"], "default": "completion"},
                    "max_hours": {"type": "integer", "nullable": True},
                },
            },
            "DurationStopRule": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["duration"], "default": "duration"},
                    "hours": {"type": "integer"},
                },
                "required": ["hours"],
            },
        }
        paths = {
            "/run": {
                "get": {
                    "responses": {
                        "200": {
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/StopRule"}
                                }
                            }
                        }
                    }
                }
            }
        }

        result = fixup({"paths": paths, "components": {"schemas": schemas}})
        out = result["components"]["schemas"]
        self.assertNotIn("default", out["CompletionStopRule"]["properties"]["kind"])
        self.assertIn("kind", out["CompletionStopRule"]["required"])
        self.assertNotIn("default", out["DurationStopRule"]["properties"]["kind"])
        self.assertEqual(out["DurationStopRule"]["required"], ["hours", "kind"])
        self.assertEqual(fixup(result), result)

    def test_discriminator_without_mapping_requires_oneof_variant_tags(self):
        schemas = {
            "Rule": {
                "discriminator": {"propertyName": "kind"},
                "oneOf": [
                    {"$ref": "#/components/schemas/RuleA"},
                    {"$ref": "#/components/schemas/RuleB"},
                ],
            },
            "RuleA": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["a"], "default": "a"},
                },
            },
            "RuleB": {
                "type": "object",
                "properties": {
                    "kind": {"type": "string", "enum": ["b"], "default": "b"},
                },
            },
        }
        paths = {
            "/rule": {
                "get": {
                    "responses": {
                        "200": {
                            "content": {
                                "application/json": {
                                    "schema": {"$ref": "#/components/schemas/Rule"}
                                }
                            }
                        }
                    }
                }
            }
        }

        result = fixup({"paths": paths, "components": {"schemas": schemas}})
        out = result["components"]["schemas"]
        self.assertNotIn("default", out["RuleA"]["properties"]["kind"])
        self.assertEqual(out["RuleA"]["required"], ["kind"])
        self.assertNotIn("default", out["RuleB"]["properties"]["kind"])
        self.assertEqual(out["RuleB"]["required"], ["kind"])
        self.assertEqual(fixup(result), result)


if __name__ == "__main__":
    unittest.main()
