import { existsSync } from "node:fs";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import type { AgentManager } from "../agent-manager.ts";
import { getSubagentHost } from "../host.ts";
import { getAgentConfig, resolveSpawnType } from "../agent-types.ts";
import { resolveModel } from "../model-resolver.ts";
import { checkModelScope } from "../model-scope.ts";
import type { AgentRecord, ThinkingLevel } from "../types.ts";
import { getLifetimeTotal } from "../usage.ts";
import type { WorkflowGateResult, WorkflowHost, WorkflowSpawnResult } from "./runtime.ts";
import { resolveWorkflowSource } from "./saved.ts";
import { errorText } from "../error-text.ts";

export const DEFAULT_GATE_TIMEOUT_MS = 10 * 60_000;

export interface WorkflowHostOptions {
  pi: ExtensionAPI;
  ctx: ExtensionContext;
  manager: AgentManager;
  signal?: AbortSignal;
  rootSessionId?: string;
  workflowId?: string;
  gateTimeoutMs?: number;
}

function childCwd(record: AgentRecord): string | undefined {
  const path = record.worktree?.path;
  return path !== undefined && existsSync(path) ? path : undefined;
}

function succeeded(record: AgentRecord | undefined): boolean {
  return (record?.status === "completed" || record?.status === "steered") && !record?.error;
}

function resolvedInfo(record: AgentRecord | undefined) {
  const invocation = record?.invocation;
  if (invocation?.modelName === undefined) return undefined;
  return {
    modelName: invocation.modelName,
    modelId: invocation.modelId,
    thinking: invocation.thinking,
    requestedThinking: invocation.requestedThinking,
    requestedModel: invocation.requestedModel,
  };
}

export function toSpawnResult(record: AgentRecord): WorkflowSpawnResult {
  const tokens = getLifetimeTotal(record.lifetimeUsage);
  const outputTokens = record.lifetimeUsage?.output ?? 0;
  const cwd = childCwd(record);
  const conversationId = record.session === undefined ? undefined : getSubagentHost()?.conversationId?.(record.session);
  const common = {
    execution: {
      record_id: record.id,
      ...(conversationId !== undefined ? { conversation_id: conversationId } : {}),
    },
    ...(tokens > 0 ? { tokens } : {}),
    ...(outputTokens > 0 ? { outputTokens } : {}),
    ...(record.toolUses > 0 ? { toolCalls: record.toolUses } : {}),
    ...(cwd !== undefined ? { cwd } : {}),
  };

  if (succeeded(record)) {
    return {
      ...common,
      ok: true,
      text: record.structuredJson ?? record.result ?? "",
      ...(record.structuredRetried ? { structuredRetried: true } : {}),
    };
  }
  if (record.status === "stopped") {
    return { ...common, ok: false, skipped: true, error: record.error ?? "Stopped." };
  }
  return { ...common, ok: false, error: record.error ?? `Agent ${record.status}.` };
}

const GATE_SHELL: readonly [string, string] =
  process.platform === "win32" ? ["cmd", "/c"] : ["sh", "-c"];

export function createWorkflowHost(deps: WorkflowHostOptions): WorkflowHost {
  const { pi, ctx, manager } = deps;
  const records = new Map<string, string>();
  const warnedScopeMessages = new Set<string>();

  async function executeGate(command: string, cwd: string): Promise<WorkflowGateResult> {
    const result = await pi.exec(GATE_SHELL[0], [GATE_SHELL[1], command], {
      cwd,
      timeout: deps.gateTimeoutMs ?? DEFAULT_GATE_TIMEOUT_MS,
      ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
    });
    const output = [result.stdout, result.stderr]
      .map(stream => stream.trim())
      .filter(Boolean)
      .join("\n");
    if (result.killed) {
      return { ok: false, output: output || `Gate command timed out: ${command}` };
    }
    return { ok: result.code === 0, output };
  }

  return {
    async spawnAgent(request) {
      const dispatch = resolveSpawnType(request.agentType);
      if (!dispatch.ok) return { ok: false, error: dispatch.message };

      let model = ctx.model;
      const config = getAgentConfig(dispatch.type);
      const modelInput = request.model ?? config?.model;
      if (modelInput !== undefined) {
        const resolved = resolveModel(modelInput, ctx.modelRegistry);
        if (typeof resolved === "string") {
          if (request.model !== undefined) return { ok: false, error: resolved };
        } else {
          model = resolved;
        }
      }

      const scopeVerdict = checkModelScope({
        model,
        cwd: ctx.cwd,
        modelRegistry: ctx.modelRegistry,
        callerSupplied: request.model !== undefined,
        agentLabel: config?.displayName ?? dispatch.type,
        modelInput,
      });
      if (scopeVerdict.kind === "error") return { ok: false, error: scopeVerdict.message };
      if (scopeVerdict.kind === "warn" && !warnedScopeMessages.has(scopeVerdict.message)) {
        warnedScopeMessages.add(scopeVerdict.message);
        ctx.ui.notify(scopeVerdict.message, "warning");
      }

      let gate: WorkflowGateResult | undefined;
      let spawnedId: string | undefined;

      let sessionReady = false;
      const reportResolved = () => {
        if (!sessionReady || spawnedId === undefined) return;
        const info = resolvedInfo(manager.getRecord(spawnedId));
        if (info !== undefined) request.onResolved?.(info);
      };
      const command = request.gate;
      const onBeforeWorktreeCleanup =
        command === undefined
          ? undefined
          : async (worktreePath: string): Promise<void> => {
              if (spawnedId === undefined || !succeeded(manager.getRecord(spawnedId))) return;
              try {
                gate = await executeGate(command, worktreePath);
              } catch (error) {
                gate = { ok: false, output: errorText(error) };
              }
            };

      try {
        const { record } = await manager.spawnAndWait(
          pi,
          ctx,
          dispatch.type,
          request.prompt,
          {
            description: request.label,
            ...(deps.workflowId !== undefined ? { workflowId: deps.workflowId } : {}),
            ...(model !== undefined ? { model } : {}),
            ...(request.effort !== undefined ? { thinkingLevel: request.effort as ThinkingLevel } : {}),
            invocation: {
              ...(request.effort !== undefined ? { thinking: request.effort as ThinkingLevel } : {}),
            },
            onSessionCreated: () => { sessionReady = true; reportResolved(); },
            ...(request.schema !== undefined ? { structuredOutput: request.schema } : {}),
            ...(request.isolation !== undefined ? { isolation: request.isolation } : {}),
            ...(deps.signal !== undefined ? { signal: deps.signal } : {}),
            ...(deps.rootSessionId !== undefined ? { rootSessionId: deps.rootSessionId } : {}),
            ...(onBeforeWorktreeCleanup !== undefined ? { onBeforeWorktreeCleanup } : {}),
          },
          id => {
            spawnedId = id;
            records.set(request.agentId, id);
            request.onResolved?.({ recordId: id });
            reportResolved();
          },
        );
        return { ...toSpawnResult(record), ...(gate !== undefined ? { gate } : {}) };
      } catch (error) {
        return { ok: false, error: errorText(error) };
      }
    },

    abortAgent(agentId) {
      const id = records.get(agentId);
      if (id !== undefined) manager.abort(id);
    },

    async resumeAgent(agentId, prompt, onResolved) {
      const id = records.get(agentId);
      if (id === undefined) {
        return { ok: false, error: `Cannot resume "${agentId}" — it never started.` };
      }
      const record = await manager.resume(id, prompt, deps.signal);
      if (record === undefined) {
        return {
          ok: false,
          error: `Agent ${id} has no session left to resume — records are dropped ten minutes after they finish.`,
        };
      }
      onResolved?.({ recordId: id });
      const info = resolvedInfo(record);
      if (info !== undefined) onResolved?.(info);
      return toSpawnResult(record);
    },

    loadWorkflow(ref) {
      return resolveWorkflowSource(ref, ctx.cwd);
    },

    async runGate(command, gate) {
      return await executeGate(command, gate.cwd ?? ctx.cwd);
    },
  };
}
