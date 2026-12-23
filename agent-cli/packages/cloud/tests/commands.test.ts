import assert from "node:assert/strict";
import test from "node:test";

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

import { type CloudThinkerClient, CloudThinkerApiError } from "../src/client.ts";
import {
	AUTO_MODE_EDITOR_HINT,
	aboutLines,
	autoCommand,
	whereLines,
} from "../src/commands.ts";
import { CloudThinkerRuntime } from "../src/runtime.ts";
import { hostVersionsFrom } from "../src/versions.ts";

interface Printed {
	message: string;
	type: string | undefined;
}

function harness(client: Partial<CloudThinkerClient>, enabled: boolean, canEdit: boolean) {
	const printed: Printed[] = [];
	const runtime = new CloudThinkerRuntime(
		{ appendEntry: () => {} } as unknown as ExtensionAPI,
		client as CloudThinkerClient,
		hostVersionsFrom({ version: "0.4.0", piVersion: "0.85.1" }, "0.4.0"),
	);
	runtime.session = {
		conversation_id: "c-1",
		workspace_id: "w-1",
		web_url: "https://web/c-1",
		auto_mode: { enabled, can_edit: canEdit },
	};
	runtime.setAutoMode({ enabled, canEdit });
	const ui = { notify: (message: string, type?: string) => printed.push({ message, type }) };
	return { runtime, ui, printed };
}

test("auto on and off patch the workspace and update the session's mode", async () => {
	const patched: { workspace: string; enabled: boolean }[] = [];
	const client = {
		setWorkspaceAutoMode: async (workspace: string, enabled: boolean) => {
			patched.push({ workspace, enabled });
			return { enabled };
		},
	};
	const editor = harness(client, false, true);
	await autoCommand(editor.runtime, editor.ui, "on");
	assert.equal(editor.runtime.autoMode?.enabled, true);
	assert.equal(editor.runtime.autoMode?.canEdit, true);
	await autoCommand(editor.runtime, editor.ui, "off");
	assert.equal(editor.runtime.autoMode?.enabled, false);
	assert.deepEqual(patched, [
		{ workspace: "w-1", enabled: true },
		{ workspace: "w-1", enabled: false },
	]);
	assert.deepEqual(
		editor.printed.map((entry) => entry.message),
		[
			"Approval mode: Auto — a cloud write runs when the workspace rule allows it",
			"Approval mode: Manual — every cloud write, local file change and local command that changes something waits for a human",
		],
	);
});

test("a 403 on the switch names the settings editor and leaves the mode alone", async () => {
	const client = {
		setWorkspaceAutoMode: async () => {
			throw new CloudThinkerApiError(403, "forbidden");
		},
	};
	const viewer = harness(client, false, false);
	await autoCommand(viewer.runtime, viewer.ui, "on");
	assert.equal(viewer.runtime.autoMode?.enabled, false);
	assert.deepEqual(viewer.printed, [{ message: AUTO_MODE_EDITOR_HINT, type: "warning" }]);
});

test("a write verdict keeps the session's mode current", () => {
	const session = harness({}, true, false);
	session.runtime.noteWriteVerdict("auto_mode_disabled");
	assert.equal(session.runtime.autoMode?.enabled, false);
	session.runtime.noteWriteVerdict("classifier_allow");
	assert.equal(session.runtime.autoMode?.enabled, true);
});

test("CA-AD-5 about exposes the build identity from the bundle", () => {
	const versions = hostVersionsFrom({ piVersion: "0.85.1", buildId: "abc123-dirty" }, "0.5.5");
	assert.ok(aboutLines(versions, "/agent", undefined).includes("Build: abc123-dirty"));
});

test("CA-AWARE-13: /where strips control sequences and line breaks from untrusted values", () => {
	const lines = whereLines({
		cwd: "/repo\u001b]0;pwned\u0007\nfake-legend",
		workspaceName: "ac\u001b[31mme",
		connectedPrefixes: ["aws"],
		cloudEnabled: true,
		linked: true,
	});
	const joined = lines.join("\n");
	assert.doesNotMatch(joined, /\u001b|pwned/);
	assert.doesNotMatch(joined, /\nfake-legend/);
	assert.equal(lines.length, 4);
	assert.match(lines[1]!, /local · \/repo fake-legend/);
});
