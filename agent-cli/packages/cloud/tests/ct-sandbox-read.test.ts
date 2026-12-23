import assert from "node:assert/strict";
import test from "node:test";

import type { ExtensionAPI, ToolDefinition } from "@earendil-works/pi-coding-agent";

import type { CloudThinkerClient } from "../src/client.ts";
import { MEMORY_DIR } from "../src/memory.ts";
import { CloudThinkerRuntime } from "../src/runtime.ts";
import { registerSandboxRead } from "../src/tools/ct-sandbox-read.ts";
import { CT_SANDBOX_READ } from "../src/tools/names.ts";
import { hostVersionsFrom } from "../src/versions.ts";

function readTool(): ToolDefinition {
	const tools = new Map<string, ToolDefinition>();
	const runtime = new CloudThinkerRuntime(
		{
			registerTool: (tool: ToolDefinition) => tools.set(tool.name, tool),
			appendEntry: () => {},
		} as unknown as ExtensionAPI,
		{} as CloudThinkerClient,
		hostVersionsFrom({ version: "0.4.0", piVersion: "0.85.1" }, "0.4.0"),
	);
	registerSandboxRead(runtime);
	const tool = tools.get(CT_SANDBOX_READ);
	assert.ok(tool);
	return tool;
}

test("the description names the workspace machine as the workspace's own durable machine", () => {
	const { description, promptSnippet } = readTool();
	assert.ok(description.includes("the workspace's own machine in the cloud"));
	assert.ok(description.includes("durable machine the whole workspace shares, not a scratch shell"));
	assert.ok(!description.includes("Sandbox"));
	assert.ok(promptSnippet?.includes("workspace machine in the cloud"));
});

test("the description says a Sandbox-only read needs no Connection", () => {
	const { description } = readTool();
	assert.ok(description.includes(`memory tree at ${MEMORY_DIR}`));
	assert.ok(description.includes("Pass an empty connection_list"));
});

const theme = { fg: (_color: string, value: string) => value, bold: (value: string) => value } as never;

function callLines(params: Record<string, unknown>, expanded: boolean): string[] {
	const tool = readTool();
	assert.ok(tool.renderCall);
	return tool.renderCall(params, theme, { expanded } as never).render(200);
}

test("the schema requires a reasoning the user reads in place of the script", () => {
	const { parameters } = readTool();
	const schema = parameters as { required?: string[]; properties: Record<string, { description?: string }> };
	assert.ok(schema.required?.includes("reasoning"));
	assert.match(schema.properties.reasoning?.description ?? "", /in place of the raw command/);
});

test("the call line leads with the [C] tag and carries no cloud glyph", () => {
	const params = {
		connection_list: ["grafana"],
		reasoning: "Checking which alerts are firing.",
		script: "kubectl get pods -A",
	};
	const [line] = callLines(params, false);
	assert.match(line ?? "", /^\[C\] ct_sandbox_read/);
	assert.ok(!line?.includes("☁"));
});
