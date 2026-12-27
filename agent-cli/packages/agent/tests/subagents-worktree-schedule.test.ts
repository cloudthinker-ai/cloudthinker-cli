import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { promisify } from "node:util";

import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { AgentManager, applyWorktreeCleanupResult } from "@cloudthinker/subagents/src/agent-manager.ts";
import { MAX_TIMEOUT_MS, SubagentScheduler } from "@cloudthinker/subagents/src/schedule.ts";
import type { ScheduleStore } from "@cloudthinker/subagents/src/schedule-store.ts";
import type { AgentRecord, ScheduledSubagent } from "@cloudthinker/subagents/src/types.ts";
import { toSpawnResult } from "@cloudthinker/subagents/src/workflow/host.ts";
import { cleanupWorktree, createWorktree } from "@cloudthinker/subagents/src/worktree.ts";

const execFileAsync = promisify(execFile);

function makeGitPi(failOn?: (args: string[]) => string | undefined): ExtensionAPI {
	return {
		exec: async (cmd: string, args: string[], opts?: { cwd?: string; timeout?: number }) => {
			if (cmd === "git" && failOn) {
				const reason = failOn(args);
				if (reason) return { code: 1, stdout: "", stderr: reason, killed: false };
			}
			try {
				const { stdout, stderr } = await execFileAsync(cmd, args, { cwd: opts?.cwd, timeout: opts?.timeout });
				return { code: 0, stdout, stderr, killed: false };
			} catch (err) {
				const e = err as { code?: number; stdout?: string; stderr?: string; killed?: boolean };
				return {
					code: typeof e.code === "number" ? e.code : 1,
					stdout: e.stdout ?? "",
					stderr: e.stderr ?? String(err),
					killed: Boolean(e.killed),
				};
			}
		},
	} as unknown as ExtensionAPI;
}

async function initTempRepo(): Promise<{ repoDir: string; dispose: () => void }> {
	const repoDir = mkdtempSync(join(tmpdir(), "ct-wt-test-"));
	await execFileAsync("git", ["init", "-q"], { cwd: repoDir });
	await execFileAsync("git", ["config", "user.name", "Test"], { cwd: repoDir });
	await execFileAsync("git", ["config", "user.email", "test@example.com"], { cwd: repoDir });
	writeFileSync(join(repoDir, "file.txt"), "initial\n");
	await execFileAsync("git", ["add", "-A"], { cwd: repoDir });
	await execFileAsync("git", ["commit", "-q", "-m", "init"], { cwd: repoDir });
	return {
		repoDir,
		dispose: () => rmSync(repoDir, { recursive: true, force: true }),
	};
}

test("cleanupWorktree preserves dirty worktree and reports error when git commit fails", async () => {
	const { repoDir, dispose } = await initTempRepo();
	const pi = makeGitPi((args) => (args[0] === "commit" ? "Author identity unknown" : undefined));
	let worktreePath: string | undefined;
	try {
		const wt = await createWorktree(pi, repoDir, "agent-commit-fail");
		assert.ok(wt);
		worktreePath = wt.path;
		writeFileSync(join(wt.path, "file.txt"), "important edits\n");

		const result = await cleanupWorktree(pi, repoDir, wt, "apply fix");
		assert.equal(result.hasChanges, true);
		assert.equal(result.branch, undefined);
		assert.equal(result.path, wt.path);
		assert.match(result.error ?? "", /Author identity unknown/);
		assert.equal(existsSync(wt.path), true);
		assert.equal(readFileSync(join(wt.path, "file.txt"), "utf8"), "important edits\n");
	} finally {
		if (worktreePath && existsSync(worktreePath)) {
			await execFileAsync("git", ["worktree", "remove", "--force", worktreePath], { cwd: repoDir }).catch(() => {});
			rmSync(worktreePath, { recursive: true, force: true });
		}
		dispose();
	}
});

test("cleanupWorktree removes clean worktree and commits dirty worktree on success", async () => {
	const { repoDir, dispose } = await initTempRepo();
	const pi = makeGitPi();
	try {
		const cleanWt = await createWorktree(pi, repoDir, "agent-clean");
		assert.ok(cleanWt);
		const cleanResult = await cleanupWorktree(pi, repoDir, cleanWt, "no-op");
		assert.deepEqual(cleanResult, { hasChanges: false });
		assert.equal(existsSync(cleanWt.path), false);

		const dirtyWt = await createWorktree(pi, repoDir, "agent-dirty");
		assert.ok(dirtyWt);
		writeFileSync(join(dirtyWt.path, "file.txt"), "committed edits\n");
		const dirtyResult = await cleanupWorktree(pi, repoDir, dirtyWt, "edit file");
		assert.equal(dirtyResult.hasChanges, true);
		assert.equal(dirtyResult.branch, dirtyWt.branch);
		assert.equal(existsSync(dirtyWt.path), false);
	} finally {
		dispose();
	}
});

function makeMemoryStore(): ScheduleStore {
	const items = new Map<string, ScheduledSubagent>();
	return {
		list: () => [...items.values()],
		get: (id: string) => items.get(id),
		hasName: (name: string) => [...items.values()].some((j) => j.name === name),
		add: (job: ScheduledSubagent) => { items.set(job.id, job); },
		remove: (id: string) => items.delete(id),
		update: (id: string, patch: Partial<ScheduledSubagent>) => {
			const existing = items.get(id);
			if (!existing) return undefined;
			const next = { ...existing, ...patch };
			items.set(id, next);
			return next;
		},
	} as unknown as ScheduleStore;
}

test("schedule parsing rejects zero intervals, zero relative offsets, and overflowing intervals and validates cron cleanly", () => {
	for (const bad of ["0s", "0m", "0h", "0d", "+0s", "+0m", "+0h", "+0d", "100000000d", "+100000000d"]) {
		assert.equal(SubagentScheduler.parseInterval(bad), null);
		assert.equal(SubagentScheduler.parseRelativeTime(bad), null);
		assert.throws(() => SubagentScheduler.detectSchedule(bad), /Invalid schedule/);
	}
	assert.equal(SubagentScheduler.parseInterval("30d"), 30 * 86_400_000);
	assert.ok(SubagentScheduler.parseRelativeTime("+30d"));
	assert.equal(SubagentScheduler.validateCronExpression("0 0 9 * * 1").valid, true);
	assert.equal(SubagentScheduler.validateCronExpression("0 9 * * 1").valid, false);
});

test("scheduler chunks timers exceeding MAX_TIMEOUT_MS and guards against overlapping runs", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
	const observedDelays: number[] = [];
	const origSetTimeout = globalThis.setTimeout;
	t.mock.method(globalThis, "setTimeout", ((fn: (...args: unknown[]) => void, delay?: number, ...args: unknown[]) => {
		observedDelays.push(delay ?? 0);
		return origSetTimeout(fn, delay, ...args);
	}) as typeof setTimeout);

	const store = makeMemoryStore();
	const events: unknown[] = [];
	const pi = { events: { emit: (_ch: string, ev: unknown) => events.push(ev) } } as unknown as ExtensionAPI;
	const ctx = { modelRegistry: {} } as unknown as ExtensionContext;

	let spawnCount = 0;
	let finishCurrent: (() => void) | undefined;
	const records = new Map<string, { status: string; promise: Promise<void> }>();
	const manager = {
		spawn: () => {
			spawnCount += 1;
			const id = `agent-${spawnCount}`;
			const promise = new Promise<void>((resolve) => { finishCurrent = resolve; });
			records.set(id, { status: "completed", promise });
			return id;
		},
		awaitStartup: async () => {},
		getRecord: (id: string) => records.get(id),
	};

	const scheduler = new SubagentScheduler();
	scheduler.start(pi, ctx, manager as never, store);
	try {
		const thirtyDays = 30 * 86_400_000;
		const longOnce = scheduler.addJob({
			name: "long-once",
			description: "once in 30d",
			schedule: "+30d",
			subagent_type: "general-purpose",
			prompt: "run once",
		});
		assert.ok(observedDelays.length > 0);
		assert.ok(observedDelays.every((d) => d <= MAX_TIMEOUT_MS));

		t.mock.timers.tick(1000);
		assert.equal(spawnCount, 0);

		t.mock.timers.tick(MAX_TIMEOUT_MS);
		assert.equal(spawnCount, 0);
		assert.ok(observedDelays.every((d) => d <= MAX_TIMEOUT_MS));

		t.mock.timers.tick(thirtyDays - MAX_TIMEOUT_MS - 1000);
		assert.equal(spawnCount, 1);
		assert.equal(store.get(longOnce.id)?.enabled, false);
		finishCurrent?.();
		await new Promise<void>((resolve) => setImmediate(resolve));

		const longInterval = scheduler.addJob({
			name: "long-interval",
			description: "every 30d",
			schedule: "30d",
			subagent_type: "general-purpose",
			prompt: "run monthly",
		});
		t.mock.timers.tick(MAX_TIMEOUT_MS);
		assert.equal(spawnCount, 1);
		t.mock.timers.tick(thirtyDays - MAX_TIMEOUT_MS);
		assert.equal(spawnCount, 2);
		assert.ok(observedDelays.every((d) => d <= MAX_TIMEOUT_MS));

		t.mock.timers.tick(thirtyDays);
		assert.equal(spawnCount, 2);

		finishCurrent?.();
		await new Promise<void>((resolve) => setImmediate(resolve));

		t.mock.timers.tick(thirtyDays);
		assert.equal(spawnCount, 3);
		scheduler.removeJob(longInterval.id);
	} finally {
		scheduler.stop();
	}
});

test("AgentManager surfaces preserved worktree and committed branch on pre-start abort cleanup", async () => {
	const { repoDir, dispose } = await initTempRepo();
	const preservedPaths: string[] = [];
	const manager = new AgentManager();
	const ctx = { cwd: repoDir } as unknown as ExtensionContext;
	try {
		for (const failCommit of [true, false]) {
			let agentId = "";
			const pi = {
				exec: async (cmd: string, args: string[], opts?: { cwd?: string; timeout?: number }) => {
					if (cmd === "git" && failCommit && args[0] === "commit") {
						return { code: 1, stdout: "", stderr: "Author identity unknown", killed: false };
					}
					const { stdout, stderr } = await execFileAsync(cmd, args, { cwd: opts?.cwd, timeout: opts?.timeout });
					if (cmd === "git" && args[0] === "worktree" && args[1] === "add") {
						const wtPath = args[3]!;
						writeFileSync(join(wtPath, "file.txt"), failCommit ? "uncommitted pre-start edit\n" : "committed pre-start edit\n");
						manager.abort(agentId);
					}
					return { code: 0, stdout, stderr, killed: false };
				},
			} as unknown as ExtensionAPI;

			agentId = manager.spawn(pi, ctx, "general-purpose", "do work", {
				description: "pre-start abort test",
				isolation: "worktree",
			});
			await manager.awaitStartup(agentId);
			const record = manager.getRecord(agentId);
			assert.ok(record);
			assert.equal(record.status, "stopped");
			assert.equal(record.worktreeResult?.hasChanges, true);

			if (failCommit) {
				assert.equal(record.worktreeResult?.branch, undefined);
				assert.ok(record.worktreeResult?.path);
				preservedPaths.push(record.worktreeResult.path);
				assert.equal(existsSync(record.worktreeResult.path), true);
				assert.match(record.error ?? "", /Author identity unknown/);
				assert.ok((record.error ?? "").includes(record.worktreeResult.path));
				assert.ok((record.result ?? "").includes(record.worktreeResult.path));
			} else {
				assert.ok(record.worktreeResult?.branch);
				assert.ok((record.result ?? "").includes(record.worktreeResult.branch));
				assert.match(record.result ?? "", /git merge/);
				assert.ok((record.error ?? "").includes(record.worktreeResult.branch));
			}
		}
	} finally {
		await manager.dispose();
		for (const wtPath of preservedPaths) {
			if (existsSync(wtPath)) {
				await execFileAsync("git", ["worktree", "remove", "--force", wtPath], { cwd: repoDir }).catch(() => {});
				rmSync(wtPath, { recursive: true, force: true });
			}
		}
		dispose();
	}
});

test("worktree cleanup failure surfaces on error channel for structured-output workflow subagents", () => {
	const preservedDir = mkdtempSync(join(tmpdir(), "ct-wt-structured-"));
	try {
		const baseRecord = (): AgentRecord => ({
			id: "agent-structured-1",
			type: "general-purpose",
			description: "structured task",
			status: "completed",
			result: "done",
			structuredJson: '{"summary":"ok"}',
			toolUses: 1,
			startedAt: Date.now() - 100,
			completedAt: Date.now(),
			lifetimeUsage: { input: 10, output: 5, cacheWrite: 0, cost: 0 },
			compactionCount: 0,
			worktree: { path: preservedDir, branch: "pi-agent-1", baseSha: "abc123", workPath: preservedDir },
		});

		const failedRecord = baseRecord();
		applyWorktreeCleanupResult(
			failedRecord,
			{ hasChanges: true, path: preservedDir, error: "Author identity unknown" },
			"/repo",
		);
		assert.equal(failedRecord.status, "error");
		assert.match(failedRecord.error ?? "", /Author identity unknown/);
		assert.ok((failedRecord.error ?? "").includes(preservedDir));

		const failedSpawn = toSpawnResult(failedRecord);
		assert.equal(failedSpawn.ok, false);
		assert.match(failedSpawn.error ?? "", /Author identity unknown/);
		assert.ok((failedSpawn.error ?? "").includes(preservedDir));
		assert.equal(failedSpawn.cwd, preservedDir);

		const guardedRecord = baseRecord();
		guardedRecord.error = `Worktree changes could not be committed. Worktree preserved at \`${preservedDir}\`.`;
		const guardedSpawn = toSpawnResult(guardedRecord);
		assert.equal(guardedSpawn.ok, false);
		assert.ok((guardedSpawn.error ?? "").includes(preservedDir));

		const okRecord = baseRecord();
		applyWorktreeCleanupResult(
			okRecord,
			{ hasChanges: true, branch: "pi-agent-1", path: preservedDir },
			"/repo",
		);
		assert.equal(okRecord.status, "completed");
		assert.equal(okRecord.error, undefined);
		const okSpawn = toSpawnResult(okRecord);
		assert.equal(okSpawn.ok, true);
		assert.equal(okSpawn.text, '{"summary":"ok"}');
	} finally {
		rmSync(preservedDir, { recursive: true, force: true });
	}
});

test("interval jobs stay alive and release runningJobs when resolveModel or store throws on a tick", async (t) => {
	t.mock.timers.enable({ apis: ["setTimeout", "setInterval", "Date"] });
	const backing = makeMemoryStore();
	let failGetRemaining = 0;
	let failUpdateRemaining = 0;
	const store = {
		list: () => backing.list(),
		get: (id: string) => {
			if (failGetRemaining > 0) {
				failGetRemaining -= 1;
				throw new Error("Failed to acquire schedule lock");
			}
			return backing.get(id);
		},
		hasName: (name: string) => backing.hasName(name),
		add: (job: ScheduledSubagent) => backing.add(job),
		remove: (id: string) => backing.remove(id),
		update: (id: string, patch: Partial<ScheduledSubagent>) => {
			if (failUpdateRemaining > 0) {
				failUpdateRemaining -= 1;
				throw new Error("Failed to acquire schedule lock");
			}
			return backing.update(id, patch);
		},
	} as unknown as ScheduleStore;

	const events: { type: string; jobId?: string; error?: string }[] = [];
	const pi = { events: { emit: (_ch: string, ev: { type: string; jobId?: string; error?: string }) => events.push(ev) } } as unknown as ExtensionAPI;

	let failResolveModel = true;
	const ctx = {
		modelRegistry: {
			getAll: () => {
				if (failResolveModel) {
					failResolveModel = false;
					throw new Error("model registry unavailable");
				}
				return [];
			},
			find: () => undefined,
		},
	} as unknown as ExtensionContext;

	let spawnCount = 0;
	const manager = {
		spawn: () => {
			spawnCount += 1;
			return `agent-${spawnCount}`;
		},
		awaitStartup: async () => {},
		getRecord: () => ({ status: "completed", promise: Promise.resolve() }),
	};

	const scheduler = new SubagentScheduler();
	scheduler.start(pi, ctx, manager as never, store);
	try {
		const job = scheduler.addJob({
			name: "resilient-interval",
			description: "every 5s",
			schedule: "5s",
			subagent_type: "general-purpose",
			prompt: "ping",
			model: "sonnet",
		});

		t.mock.timers.tick(5_000);
		assert.equal(spawnCount, 0);
		assert.ok(events.some((e) => e.type === "error" && e.jobId === job.id && /model registry unavailable/.test(e.error ?? "")));

		failUpdateRemaining = 2;
		t.mock.timers.tick(5_000);
		assert.equal(spawnCount, 0);
		assert.ok(events.some((e) => e.type === "error" && e.jobId === job.id && /Failed to acquire schedule lock/.test(e.error ?? "")));

		failGetRemaining = 2;
		t.mock.timers.tick(5_000);
		assert.equal(spawnCount, 0);

		t.mock.timers.tick(5_000);
		assert.equal(spawnCount, 1);
		await new Promise<void>((resolve) => setImmediate(resolve));

		t.mock.timers.tick(5_000);
		assert.equal(spawnCount, 2);
		scheduler.removeJob(job.id);
	} finally {
		scheduler.stop();
	}
});

test("getNextRun returns undefined instead of throwing RangeError for overflowing stored interval", () => {
	const store = makeMemoryStore();
	const pi = { events: { emit: () => {} } } as unknown as ExtensionAPI;
	const ctx = { modelRegistry: {} } as unknown as ExtensionContext;
	const scheduler = new SubagentScheduler();
	scheduler.start(pi, ctx, {} as never, store);
	try {
		store.add({
			id: "overflow-job",
			name: "overflow-job",
			description: "overflow",
			schedule: "100000000d",
			scheduleType: "interval",
			intervalMs: 100_000_000 * 86_400_000,
			subagent_type: "general-purpose",
			prompt: "noop",
			enabled: true,
			createdAt: new Date().toISOString(),
			runCount: 0,
		});
		assert.equal(scheduler.getNextRun("overflow-job"), undefined);
	} finally {
		scheduler.stop();
	}
});
