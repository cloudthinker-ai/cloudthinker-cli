import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { Cron } from "croner";
import { nanoid } from "nanoid";
import type { AgentManager } from "./agent-manager.ts";
import { normalizeMaxTurns } from "./agent-runner.ts";
import { resolveSpawnType } from "./agent-types.ts";
import { resolveModel } from "./model-resolver.ts";
import type { ScheduleStore } from "./schedule-store.ts";
import type { IsolationMode, ScheduledSubagent, SubagentType, ThinkingLevel } from "./types.ts";
import { errorText } from "./error-text.ts";

export const MAX_TIMEOUT_MS = 2_147_483_647;

export type ScheduleChangeEvent =
  | { type: "added"; job: ScheduledSubagent }
  | { type: "removed"; jobId: string }
  | { type: "updated"; job: ScheduledSubagent }
  | { type: "fired"; jobId: string; agentId: string; name: string }
  | { type: "error"; jobId: string; error: string };

export interface NewJobInput {
  name: string;
  description: string;
  schedule: string;
  subagent_type: SubagentType;
  prompt: string;
  model?: string;
  thinking?: ThinkingLevel;
  max_turns?: number;
  isolated?: boolean;
  isolation?: IsolationMode;
}

export class SubagentScheduler {
  private jobs = new Map<string, Cron>();
  private intervals = new Map<string, NodeJS.Timeout>();
  private runningJobs = new Set<string>();
  private store: ScheduleStore | undefined;
  private pi: ExtensionAPI | undefined;
  private ctx: ExtensionContext | undefined;
  private manager: AgentManager | undefined;

  start(pi: ExtensionAPI, ctx: ExtensionContext, manager: AgentManager, store: ScheduleStore): void {
    this.pi = pi;
    this.ctx = ctx;
    this.manager = manager;
    this.store = store;

    for (const job of store.list()) {
      if (job.enabled) this.scheduleJob(job);
    }
  }

  stop(): void {
    for (const cron of this.jobs.values()) cron.stop();
    this.jobs.clear();
    for (const t of this.intervals.values()) clearTimeout(t);
    this.intervals.clear();
    this.runningJobs.clear();
    this.store = undefined;
    this.pi = undefined;
    this.ctx = undefined;
    this.manager = undefined;
  }

  isActive(): boolean {
    return this.store !== undefined;
  }

  list(): ScheduledSubagent[] {
    return this.store?.list() ?? [];
  }

  buildJob(input: NewJobInput): ScheduledSubagent {
    const detected = SubagentScheduler.detectSchedule(input.schedule);
    return {
      id: nanoid(10),
      name: input.name,
      description: input.description,
      schedule: detected.normalized,
      scheduleType: detected.type,
      intervalMs: detected.intervalMs,
      subagent_type: input.subagent_type,
      prompt: input.prompt,
      model: input.model,
      thinking: input.thinking,
      max_turns: input.max_turns,
      isolated: input.isolated,
      isolation: input.isolation,
      enabled: true,
      createdAt: new Date().toISOString(),
      runCount: 0,
    };
  }

  addJob(input: NewJobInput): ScheduledSubagent {
    const store = this.requireStore();
    if (store.hasName(input.name)) {
      throw new Error(`A scheduled job named "${input.name}" already exists.`);
    }
    const job = this.buildJob(input);
    store.add(job);
    if (job.enabled) this.scheduleJob(job);
    this.emit({ type: "added", job });
    return job;
  }

  removeJob(id: string): boolean {
    const store = this.requireStore();
    if (!store.get(id)) return false;
    this.unscheduleJob(id);
    const ok = store.remove(id);
    if (ok) this.emit({ type: "removed", jobId: id });
    return ok;
  }

  updateJob(id: string, patch: Partial<ScheduledSubagent>): ScheduledSubagent | undefined {
    const store = this.requireStore();
    const updated = store.update(id, patch);
    if (!updated) return undefined;
    this.unscheduleJob(id);
    if (updated.enabled) this.scheduleJob(updated);
    this.emit({ type: "updated", job: updated });
    return updated;
  }

  getNextRun(jobId: string): string | undefined {
    const cron = this.jobs.get(jobId);
    if (cron) {
      const next = cron.nextRun();
      return next && !Number.isNaN(next.getTime()) ? next.toISOString() : undefined;
    }
    const job = this.store?.get(jobId);
    if (!job?.enabled) return undefined;
    if (job.scheduleType === "once") return job.schedule;
    if (job.scheduleType === "interval" && job.intervalMs) {
      const parsedBase = job.lastRun ? new Date(job.lastRun).getTime() : Date.now();
      const base = Number.isNaN(parsedBase) ? Date.now() : parsedBase;
      const next = new Date(base + job.intervalMs);
      return Number.isNaN(next.getTime()) ? undefined : next.toISOString();
    }
    return undefined;
  }


  private scheduleDelayed(jobId: string, delayMs: number, onFire: () => void): void {
    const remaining = Math.max(0, delayMs);
    if (remaining > MAX_TIMEOUT_MS) {
      const targetTime = Date.now() + remaining;
      const t = setTimeout(() => {
        if (!this.intervals.has(jobId)) return;
        this.intervals.delete(jobId);
        this.scheduleDelayed(jobId, targetTime - Date.now(), onFire);
      }, MAX_TIMEOUT_MS);
      this.intervals.set(jobId, t);
      return;
    }
    const t = setTimeout(() => {
      if (!this.intervals.has(jobId)) return;
      this.intervals.delete(jobId);
      onFire();
    }, remaining);
    this.intervals.set(jobId, t);
  }

  private scheduleJob(job: ScheduledSubagent): void {
    const store = this.store;
    if (!store) return;
    try {
      if (job.scheduleType === "interval" && job.intervalMs && job.intervalMs > 0) {
        const intervalMs = job.intervalMs;
        const scheduleNext = () => {
          this.scheduleDelayed(job.id, intervalMs, () => {
            if (!this.store) return;
            let shouldReschedule = true;
            try {
              const current = this.store.get(job.id);
              if (!current?.enabled) {
                shouldReschedule = false;
                return;
              }
              this.executeJob(job.id);
            } catch (err) {
              this.emit({ type: "error", jobId: job.id, error: errorText(err) });
            } finally {
              if (shouldReschedule && this.store && !this.intervals.has(job.id)) {
                let stillEnabled = true;
                try {
                  stillEnabled = Boolean(this.store.get(job.id)?.enabled);
                } catch (err) {
                  this.emit({ type: "error", jobId: job.id, error: errorText(err) });
                }
                if (stillEnabled && this.store && !this.intervals.has(job.id)) {
                  scheduleNext();
                }
              }
            }
          });
        };
        scheduleNext();
      } else if (job.scheduleType === "once") {
        const target = new Date(job.schedule).getTime();
        const delay = target - Date.now();
        if (delay > 0) {
          this.scheduleDelayed(job.id, delay, () => {
            try {
              this.executeJob(job.id);
            } catch (err) {
              this.emit({ type: "error", jobId: job.id, error: errorText(err) });
            } finally {
              try {
                store.update(job.id, { enabled: false });
                const updated = store.get(job.id);
                if (updated) this.emit({ type: "updated", job: updated });
              } catch (err) {
                this.emit({ type: "error", jobId: job.id, error: errorText(err) });
              }
            }
          });
        } else {
          store.update(job.id, { enabled: false, lastStatus: "error" });
          this.emit({ type: "error", jobId: job.id, error: `Scheduled time ${job.schedule} is in the past` });
        }
      } else {
        const cron = new Cron(job.schedule, () => this.executeJob(job.id));
        this.jobs.set(job.id, cron);
      }
    } catch (err) {
      this.emit({ type: "error", jobId: job.id, error: errorText(err) });
    }
  }

  private unscheduleJob(id: string): void {
    const cron = this.jobs.get(id);
    if (cron) {
      cron.stop();
      this.jobs.delete(id);
    }
    const t = this.intervals.get(id);
    if (t) {
      clearTimeout(t);
      clearInterval(t);
      this.intervals.delete(id);
    }
  }

  private executeJob(id: string): void {
    const store = this.store;
    const pi = this.pi;
    const ctx = this.ctx;
    const manager = this.manager;
    if (!store || !pi || !ctx || !manager) return;
    if (this.runningJobs.has(id)) return;
    const job = store.get(id);
    if (!job?.enabled) return;

    this.runningJobs.add(id);

    let agentId: string;
    try {
      store.update(id, { lastStatus: "running" });

      let resolvedModel: any | undefined;
      if (job.model) {
        const r = resolveModel(job.model, ctx.modelRegistry);
        if (typeof r !== "string") resolvedModel = r;
      }

      const dispatch = resolveSpawnType(job.subagent_type);
      if (!dispatch.ok) throw new Error(dispatch.message);
      agentId = manager.spawn(pi, ctx, dispatch.type, job.prompt, {
        description: job.description,
        isBackground: true,
        bypassQueue: true,
        model: resolvedModel,
        maxTurns: job.max_turns,
        isolated: job.isolated,
        thinkingLevel: job.thinking,
        isolation: job.isolation,
        invocation: {
          thinking: job.thinking,
          maxTurns: normalizeMaxTurns(job.max_turns),
          isolated: job.isolated,
          runInBackground: true,
          isolation: job.isolation,
        },
      });
    } catch (err) {
      this.runningJobs.delete(id);
      const error = errorText(err);
      try {
        store.update(id, { lastRun: new Date().toISOString(), lastStatus: "error" });
      } catch {}
      this.emit({ type: "error", jobId: id, error });
      return;
    }

    this.emit({ type: "fired", jobId: id, agentId, name: job.name });

    const finalize = (status: "success" | "error") => {
      this.runningJobs.delete(id);
      try {
        const next = this.getNextRun(id);
        const current = store.get(id);
        store.update(id, {
          lastRun: new Date().toISOString(),
          lastStatus: status,
          runCount: (current?.runCount ?? 0) + 1,
          nextRun: next,
        });
      } catch (err) {
        this.emit({ type: "error", jobId: id, error: errorText(err) });
      }
    };

    manager.awaitStartup(agentId)
      .then(() => manager.getRecord(agentId)?.promise)
      .then(() => {
        const r = manager.getRecord(agentId);
        const failed = r?.status === "error" || r?.status === "aborted" || r?.status === "stopped";
        finalize(failed ? "error" : "success");
      })
      .catch(() => finalize("error"));
  }

  private emit(event: ScheduleChangeEvent): void {
    if (this.pi) this.pi.events.emit("subagents:scheduled", event);
  }

  private requireStore(): ScheduleStore {
    if (!this.store) throw new Error("Scheduler not started — no active session.");
    return this.store;
  }


  static detectSchedule(s: string): { type: "cron" | "once" | "interval"; intervalMs?: number; normalized: string } {
    const trimmed = s.trim();
    const rel = SubagentScheduler.parseRelativeTime(trimmed);
    if (rel !== null) return { type: "once", normalized: rel };
    const ivl = SubagentScheduler.parseInterval(trimmed);
    if (ivl !== null) return { type: "interval", intervalMs: ivl, normalized: trimmed };
    if (/^\d{4}-\d{2}-\d{2}T/.test(trimmed)) {
      const d = new Date(trimmed);
      if (!Number.isNaN(d.getTime())) {
        if (d.getTime() <= Date.now()) {
          throw new Error(`Scheduled time ${d.toISOString()} is in the past.`);
        }
        return { type: "once", normalized: d.toISOString() };
      }
    }
    const cronCheck = SubagentScheduler.validateCronExpression(trimmed);
    if (cronCheck.valid) return { type: "cron", normalized: trimmed };
    throw new Error(
      `Invalid schedule "${s}". Use 6-field cron (e.g. "0 0 9 * * 1" — 9am every Monday), interval ("5m"/"1h"), or one-shot ("+10m" / ISO).`
    );
  }

  static validateCronExpression(expr: string): { valid: boolean; error?: string } {
    const fields = expr.trim().split(/\s+/);
    if (fields.length !== 6) {
      return {
        valid: false,
        error: `Cron must have 6 fields (second minute hour dom month dow), got ${fields.length}. Example: "0 0 9 * * 1" for 9am every Monday.`,
      };
    }
    try {
      const cron = new Cron(expr, { paused: true });
      cron.stop();
      return { valid: true };
    } catch (e) {
      return { valid: false, error: e instanceof Error ? e.message : "Invalid cron expression" };
    }
  }

  static parseRelativeTime(s: string): string | null {
    const m = s.match(/^\+(\d+)(s|m|h|d)$/);
    if (!m) return null;
    const amount = parseInt(m[1]!, 10);
    if (amount <= 0) return null;
    const ms = amount * { s: 1000, m: 60_000, h: 3_600_000, d: 86_400_000 }[m[2] as "s" | "m" | "h" | "d"];
    if (!Number.isFinite(ms)) return null;
    const target = new Date(Date.now() + ms);
    if (Number.isNaN(target.getTime())) return null;
    return target.toISOString();
  }

  static parseInterval(s: string): number | null {
    const m = s.match(/^(\d+)(s|m|h|d)$/);
    if (!m) return null;
    const amount = parseInt(m[1]!, 10);
    if (amount <= 0) return null;
    const ms = amount * { s: 1000, m: 60_000, h: 3_600_000, d: 86_400_000 }[m[2] as "s" | "m" | "h" | "d"];
    if (!Number.isFinite(ms)) return null;
    if (Number.isNaN(new Date(Date.now() + ms).getTime())) return null;
    return ms;
  }
}
