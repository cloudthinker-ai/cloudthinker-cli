import { getSubagentHost, createSubagentSession } from "./host.ts";

import { getCurrentSystemMessage, type Model } from "@earendil-works/pi-ai";
import {
  createAgentSession,
  type ExtensionContext,
  SessionManager,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { runInChildSessionContext } from "./child-context.ts";
import { agentMentionReminder } from "./mention.ts";
import type { SubagentType, ThinkingLevel } from "./types.ts";
import { errorText } from "./error-text.ts";

export interface MentionCloneOptions {
  ctx: ExtensionContext;
  type: SubagentType;
  message: string;
  agentTool: ToolDefinition;
}

export interface MentionCloneResult {
  spawned: boolean;
  error?: string;
}

export async function runMentionClone(opts: MentionCloneOptions): Promise<MentionCloneResult> {
  const { ctx, type, message, agentTool } = opts;

  let spawned = false;
  const cloneAgentTool: ToolDefinition = {
    ...agentTool,
    execute: (_cloneToolCallId, params, signal, onUpdate, cloneCtx) => {
      if (spawned) {
        return Promise.resolve({
          content: [{ type: "text" as const, text: "Already started an agent for this mention. Stop here." }],
          details: undefined,
          isError: true,
        });
      }
      spawned = true;
      return agentTool.execute(
        undefined as never,
        { ...(params as Record<string, unknown>), run_in_background: true } as typeof params,
        signal,
        onUpdate,
        Object.assign(Object.create(ctx) as ExtensionContext, { tools: cloneCtx.tools, executeTool: cloneCtx.executeTool }),
      );
    },
  };

  let session: Awaited<ReturnType<typeof createAgentSession>>["session"] | undefined;
  try {
    const parentModelRuntime = (ctx.modelRegistry as unknown as { runtime?: unknown }).runtime;
    const header = ctx.sessionManager.getHeader();
    const conversation = [...(header ? [header] : []), ...ctx.sessionManager.getBranch()];
    const thinkingLevel = (ctx as { thinkingLevel?: ThinkingLevel }).thinkingLevel;
    const created = await runInChildSessionContext(() =>
      createSubagentSession({
        cwd: ctx.cwd,
        sessionManager: SessionManager.inMemory(ctx.cwd, undefined, conversation),
        model: ctx.model as Model<never> | undefined,
        ...(thinkingLevel && { thinkingLevel }),
        modelRegistry: ctx.modelRegistry,
        ...(parentModelRuntime !== undefined && { modelRuntime: parentModelRuntime as never }),
        tools: [cloneAgentTool.name],
        customTools: [cloneAgentTool],
      } as NonNullable<Parameters<typeof createAgentSession>[0]>, ctx),
    );
    session = created.session;

    const systemPrompt = ctx.getSystemPrompt?.();
    if (systemPrompt) {
      const transform = session.agent.transformContext;
      session.agent.transformContext = async (messages, signal) => {
        const transformed = transform ? await transform(messages, signal) : messages;
        const current = getCurrentSystemMessage(transformed);
        return [
          { role: "system", content: systemPrompt, ...(current?.toolsAdded && { toolsAdded: current.toolsAdded }), timestamp: current?.timestamp ?? Date.now() },
          ...transformed.filter((message) => message.role !== "system"),
        ];
      };
    }

    await session.prompt(`${message}\n\n${agentMentionReminder(type)}`);
  } catch (err) {
    return { spawned, error: errorText(err) };
  } finally {
    if (getSubagentHost() && session) await session.extensionRunner.emit({ type: "session_shutdown", reason: "quit" });
    session?.dispose?.();
  }

  return spawned
    ? { spawned: true }
    : { spawned: false, error: "the conversation clone did not start it" };
}
