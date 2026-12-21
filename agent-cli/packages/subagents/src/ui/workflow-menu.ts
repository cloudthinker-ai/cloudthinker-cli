import type { ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import type { AgentRecord } from "../types.ts";
import { pauseWorkflowTask, resumeWorkflowTask, type WorkflowTask } from "../workflow/task.ts";
import { WorkflowDialog } from "./workflow-dialog.ts";
import { errorText } from "../error-text.ts";

export interface WorkflowMenuDeps {
  tasks: ReadonlyMap<string, WorkflowTask>;
  getRecord(id: string): AgentRecord | undefined;
  viewAgentConversation(ctx: ExtensionCommandContext, record: AgentRecord): Promise<void>;
  getCtx(): ExtensionCommandContext | undefined;
}

export async function showWorkflowDialog(
  ctx: ExtensionCommandContext,
  task: WorkflowTask,
  deps: WorkflowMenuDeps,
): Promise<void> {
  const { VIEWPORT_HEIGHT_PCT } = await import("./conversation-viewer.ts");
  let overlay: { setHidden(hidden: boolean): void } | undefined;
  await ctx.ui.custom<undefined>(
    (tui, theme, _keybindings, done) =>
      new WorkflowDialog(
        tui,
        () => ({
          progress: task.workflowProgress,
          task: {
            status: task.status,
            workflowName: task.workflowName,
            startTime: task.startTime,
            endTime: task.endTime,
            totalPausedMs: task.totalPausedMs,
          },
          meta: task.meta,
          agentCount: task.agentCount,
        }),
        theme,
        done,
        {
          onKill: () => {
            if (task.abortController.signal.aborted) return;
            task.abortController.abort();
            ctx.ui.notify(`Stopped workflow "${task.meta?.name ?? task.id}".`, "info");
          },
          onPause: () => {
            if (pauseWorkflowTask(task)) {
              ctx.ui.notify("Paused — running agents finish, no new ones start.", "info");
            }
          },
          onResume: () => {
            if (resumeWorkflowTask(task)) ctx.ui.notify("Resumed.", "info");
          },
          onSkipAgent: index => {
            if (task.control?.skip(index) !== true) {
              ctx.ui.notify("Nothing to skip — that agent has already finished.", "info");
            }
          },
          onRetryAgent: index => {
            if (task.control?.retry(index) !== true) {
              ctx.ui.notify("Only a running agent can be retried.", "info");
            }
          },
          onOpenAgent: recordId => {
            const record = deps.getRecord(recordId);
            if (record === undefined) {
              ctx.ui.notify("No conversation left — agent records are dropped ten minutes after they finish.", "info");
              return;
            }
            overlay?.setHidden(true);
            void deps.viewAgentConversation(ctx, record)
              .catch(err => ctx.ui.notify(
                `Could not open the conversation: ${errorText(err)}`,
                "warning",
              ))
              .finally(() => overlay?.setHidden(false));
          },
        },
      ),
    {
      overlay: true,
      overlayOptions: { anchor: "center", width: "90%", maxHeight: `${VIEWPORT_HEIGHT_PCT}%` },
      onHandle: handle => { overlay = handle; },
    },
  );
}

export function openWorkflowFromFleet(id: string, deps: WorkflowMenuDeps): Promise<void> | void {
  const task = deps.tasks.get(id);
  const ctx = deps.getCtx();
  if (task === undefined || ctx === undefined) return;
  return showWorkflowDialog(ctx, task, deps);
}

export async function showWorkflowsMenu(
  ctx: ExtensionCommandContext,
  deps: WorkflowMenuDeps,
): Promise<void> {
  const tasks = [...deps.tasks.values()].sort((a, b) => b.startTime - a.startTime);
  if (tasks.length === 0) {
    ctx.ui.notify("No workflows in this session.", "info");
    return;
  }
  if (tasks.length === 1) {
    await showWorkflowDialog(ctx, tasks[0]!, deps);
    return;
  }
  const labels = tasks.map(
    task =>
      `${task.meta?.name ?? task.id} — ${task.status}, ${task.agentCount} agent${
        task.agentCount === 1 ? "" : "s"
      } · ${task.id}`,
  );
  const picked = await ctx.ui.select("Workflows", labels);
  const index = picked !== undefined ? labels.indexOf(picked) : -1;
  if (index >= 0) await showWorkflowDialog(ctx, tasks[index]!, deps);
}
