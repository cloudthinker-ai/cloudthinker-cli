import assert from "node:assert/strict";
import test from "node:test";
import { CloudThinkerApiError, CloudThinkerClient, type ExecutionOutput, TokenSource } from "../src/client.ts";
import { fetchMemory, MEMORY_MARKER, MEMORY_SCRIPT, USERS_MARKER } from "../src/memory.ts";
import { startFakeServer } from "./helpers.ts";

const output = MEMORY_MARKER + "\nindex\n" + USERS_MARKER + "\nnotes";
const snapshot = { memoryIndex: "index", userNotes: "notes" };
const busy = new CloudThinkerApiError(503, "Workspace busy");
const page = (status: ExecutionOutput["status"], output: string): ExecutionOutput =>
	({ status, output, next_cursor: output.length, truncated: false });

test("memory recovers from dispatch 503 and a refused background launch", async () => {
	let starts = 0;
	const result = await fetchMemory({
		async execute(body) {
			assert.equal(body.script, MEMORY_SCRIPT);
			assert.equal(body.run_in_background, true);
			if (++starts === 1) throw busy;
			return { status: "running", task_id: String(starts) };
		},
		async readExecution(id, query) {
			assert.equal(query.since, 0);
			if (id === "2") return page("error", "[error] [failed to launch background task in sandbox]\n");
			if (id === "3") return page("error", "[failed to launch background task in sandbox]");
			return page("done", output);
		},
	}, "session", { intervalMs: 0 });
	assert.equal(starts, 4);
	assert.deepEqual(result, snapshot);
});

test("poll 503 preserves the running task, cursor and earlier output", async () => {
	let starts = 0;
	const cursors: (number | undefined)[] = [];
	const result = await fetchMemory({
		async execute() { starts++; return { status: "running", task_id: "one" }; },
		async readExecution(id, query) {
			assert.equal(id, "one");
			cursors.push(query.since);
			if (cursors.length === 1) return page("running", output.slice(0, 6));
			if (cursors.length === 2) throw busy;
			return page("done", output.slice(6));
		},
	}, "session", { intervalMs: 0 });
	assert.equal(starts, 1);
	assert.deepEqual(cursors, [0, 6, 6]);
	assert.deepEqual(result, snapshot);
});

test("authorization failures and ordinary script errors do not relaunch", async () => {
	const denied = new CloudThinkerApiError(403, "Forbidden");
	await assert.rejects(fetchMemory({
		async execute() { throw denied; },
		async readExecution() { assert.fail(); },
	}, "session"), denied);
	let calls = 0;
	assert.equal(await fetchMemory({
		async execute() { calls++; return { status: "running", task_id: "one" }; },
		async readExecution() { return page("error", "missing files"); },
	}, "session"), undefined);
	assert.equal(calls, 1);
});

test("launch and polling share one deadline", async () => {
	let clock = 0;
	let calls = 0;
	assert.equal(await fetchMemory({
		async execute() { calls++; clock += 180_000; throw busy; },
		async readExecution() { assert.fail(); },
	}, "session", { now: () => clock, intervalMs: 0 }), undefined);
	assert.equal(calls, 2);
});

test("session cancellation stops retry during backoff", async () => {
	const controller = new AbortController();
	const loading = fetchMemory({
		async execute() { throw busy; },
		async readExecution() { assert.fail(); },
	}, "session", { signal: controller.signal });
	await Promise.resolve();
	controller.abort();
	await assert.rejects(loading, /Cancelled/);
});

test("the execution API can refuse a cold start before returning a task id", async (t) => {
	let launches = 0;
	const server = await startFakeServer((request) => {
		if (request.method === "POST") {
			if (++launches === 1) return { status: 503, body: { detail: "Could not confirm the background run" } };
			return { body: { status: "running", task_id: "ready" } };
		}
		return { body: page("done", output) };
	});
	t.after(() => server.close());
	const client = new CloudThinkerClient({
		baseUrl: server.origin,
		tokens: new TokenSource({ CLOUDTHINKER_TOKEN: "test" }),
	});
	assert.deepEqual(await fetchMemory(client, "session", { intervalMs: 1 }), snapshot);
	assert.deepEqual(server.requests.map((request) => request.method), ["POST", "POST", "GET"]);
});
