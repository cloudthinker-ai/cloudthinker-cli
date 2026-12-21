import { Editor, isKeyRelease, Key, matchesKey, truncateToWidth, visibleWidth } from "@earendil-works/pi-tui";
import { hasAgentBadge, renderAgentName } from "../agent-color.ts";
import { type AgentManager, isTopLevelAgent } from "../agent-manager.ts";
import type { AgentRecord, ViewerMarkdownMode } from "../types.ts";
import { getLifetimeCost, getLifetimeTotal } from "../usage.ts";
import { type AgentActivity, formatCost, type Theme } from "./agent-widget.ts";
import { ConversationViewer, VIEWPORT_HEIGHT_PCT } from "./conversation-viewer.ts";
import { magnitude } from "./magnitude.ts";
import { windowRange } from "./window.ts";
import { getSubagentHost, hostTickMs, type HostTask } from "../host.ts";

const FLEET_KEY = "fleet";
const MAX_AGENT_ROWS = 5;
const TICK_MS = 200;
const FINISHED_LINGER_MS = 4000;

export type FleetUICtx = {
  setWidget(
    key: string,
    content: undefined | ((tui: any, theme: Theme) => { render(width: number): string[]; invalidate(): void; dispose?(): void }),
    options?: { placement?: "aboveEditor" | "belowEditor" },
  ): void;
  onTerminalInput(handler: (data: string) => { consume?: boolean; data?: string } | undefined): () => void;
  getEditorText(): string;
  notify(message: string, type?: "info" | "warning" | "error"): void;
  custom<T>(
    factory: (tui: any, theme: Theme, keybindings: any, done: (result: T) => void) => { render(width: number): string[]; invalidate(): void; dispose?(): void },
    options?: { overlay?: boolean; overlayOptions?: unknown; onHandle?: (handle: unknown) => void },
  ): Promise<T>;
};

export interface FleetWorkflow {
  id: string;
  name: string;
  status: "running" | "completed" | "failed" | "killed" | "paused";
  doneCount: number;
  totalCount: number;
  startedAt: number;
  completedAt?: number;
  tokens: number;
}

type MainEntry = { kind: "main" };
type AgentEntry = { kind: "agent"; record: AgentRecord };
type WorkflowEntry = { kind: "workflow"; workflow: FleetWorkflow };
type TaskEntry = { kind: "task"; task: HostTask };
type FleetEntry = MainEntry | WorkflowEntry | AgentEntry | TaskEntry;

export function formatFleetElapsed(ms: number): string {
  return `${Math.max(0, Math.round(ms / 1000))}s`;
}

export function formatFleetTokens(count: number): string {
  return `↓ ${magnitude(count)} tokens`;
}

function rightAlign(left: string, right: string, width: number): string {
  const rightW = visibleWidth(right);
  const maxLeft = Math.max(0, width - rightW - 1);
  const leftClamped = truncateToWidth(left, maxLeft);
  const gap = Math.max(1, width - visibleWidth(leftClamped) - rightW);
  return truncateToWidth(leftClamped + " ".repeat(gap) + right, width);
}

export class FleetList {
  private ui: FleetUICtx | undefined;
  private tui: any | undefined;
  private inputUnsub: (() => void) | undefined;
  private widgetRegistered = false;
  private timer: ReturnType<typeof setInterval> | undefined;

  private enabled = true;
  private active = false;
  private selectedIndex = 0;
  private viewerClose: (() => void) | undefined;
  private viewingAgentId: string | undefined;
  private workflowSource: (() => readonly FleetWorkflow[]) | undefined;
  private openWorkflow: ((id: string) => Promise<void> | void) | undefined;
  private viewingWorkflowId: string | undefined;

  private manager: AgentManager;
  private agentActivity: Map<string, AgentActivity>;
  private showCost: () => boolean;
  private viewerMarkdown?: () => ViewerMarkdownMode;
  private onViewerMarkdown?: (mode: ViewerMarkdownMode) => void;
  constructor(
    manager: AgentManager,
    agentActivity: Map<string, AgentActivity>,
    showCost: () => boolean = () => false,
    viewerMarkdown?: () => ViewerMarkdownMode,
    onViewerMarkdown?: (mode: ViewerMarkdownMode) => void,
  ) {
    this.manager = manager;
    this.agentActivity = agentActivity;
    this.showCost = showCost;
    this.viewerMarkdown = viewerMarkdown;
    this.onViewerMarkdown = onViewerMarkdown;
  }


  setEnabled(enabled: boolean): void {
    if (enabled === this.enabled) return;
    this.enabled = enabled;
    if (!enabled) this.active = false;
    this.update();
  }

  setUICtx(ui: FleetUICtx): void {
    if (ui === this.ui) return;
    this.inputUnsub?.();
    this.ui = ui;
    this.widgetRegistered = false;
    this.tui = undefined;
    this.inputUnsub = ui.onTerminalInput(data => this.handleKey(data));
  }

  ensureTimer(): void {
    if (!this.timer) this.timer = setInterval(() => this.update(), Math.max(TICK_MS, hostTickMs()));
  }

  onAgentFinished(_id: string): void {
    this.update();
  }

  dispose(): void {
    if (this.timer) { clearInterval(this.timer); this.timer = undefined; }
    this.inputUnsub?.();
    this.inputUnsub = undefined;
    if (this.viewerClose) { this.viewerClose(); this.viewerClose = undefined; }
    this.viewingAgentId = undefined;
    this.viewingWorkflowId = undefined;
    if (this.ui && this.widgetRegistered) this.ui.setWidget(FLEET_KEY, undefined);
    this.widgetRegistered = false;
    this.tui = undefined;
    this.active = false;
    this.ui = undefined;
  }

  update(): void {
    if (!this.ui) return;
    const hasRows = this.enabled && this.roster().length > 1;

    if (!hasRows) {
      if (this.widgetRegistered) {
        this.ui.setWidget(FLEET_KEY, undefined);
        this.widgetRegistered = false;
        this.tui = undefined;
      }
      if (this.timer) { clearInterval(this.timer); this.timer = undefined; }
      this.active = false;
      this.selectedIndex = 0;
      return;
    }

    this.clampSelection();
    this.ensureTimer();

    if (!this.widgetRegistered) {
      this.ui.setWidget(FLEET_KEY, (tui, theme) => {
        this.tui = tui;
        return {
          render: (w: number) => this.renderBar(w, theme),
          invalidate: () => { this.widgetRegistered = false; this.tui = undefined; },
        };
      }, { placement: "belowEditor" });
      this.widgetRegistered = true;
    } else {
      this.tui?.requestRender();
    }
  }


  private agentRecords(): AgentRecord[] {
    const now = Date.now();
    return this.manager.listAgents()
      .filter(a => isTopLevelAgent(a) && a.session && (
        a.status === "running" || a.status === "queued"
        || a.id === this.viewingAgentId
        || (a.completedAt != null && now - a.completedAt < FINISHED_LINGER_MS)
      ))
      .sort((a, b) => a.startedAt - b.startedAt);
  }

  setWorkflowSource(
    source: () => readonly FleetWorkflow[],
    open: (id: string) => Promise<void> | void,
  ): void {
    this.workflowSource = source;
    this.openWorkflow = open;
  }

  private workflows(): FleetWorkflow[] {
    if (!this.workflowSource) return [];
    const now = Date.now();
    return [...this.workflowSource()]
      .filter(run =>
        run.status === "running"
        || run.status === "paused"
        || (run.completedAt != null && now - run.completedAt < FINISHED_LINGER_MS)
      )
      .sort((a, b) => a.startedAt - b.startedAt);
  }

  private roster(): FleetEntry[] {
    return [
      { kind: "main" },
      ...this.workflows().map(workflow => ({ kind: "workflow" as const, workflow })),
      ...this.agentRecords().map(record => ({ kind: "agent" as const, record })),
      ...(getSubagentHost()?.tasks?.() ?? []).map(task => ({ kind: "task" as const, task })),
    ];
  }

  private clampSelection(): void {
    const max = this.roster().length - 1;
    if (this.selectedIndex > max) this.selectedIndex = Math.max(0, max);
    if (this.selectedIndex < 0) this.selectedIndex = 0;
  }


  handleKey(data: string): { consume?: boolean; data?: string } | undefined {
    if (!this.enabled || !this.ui) return undefined;
    if (isKeyRelease(data)) return undefined;
    if (this.viewerClose || this.viewingWorkflowId) return undefined;
    if (!this.editorHasFocus()) {
      if (this.active) this.deactivate();
      return undefined;
    }

    if (!this.active) {
      const isActivator = matchesKey(data, "down") || matchesKey(data, "left");
      if (isActivator && this.roster().length > 1 && this.ui.getEditorText() === "") {
        this.active = true;
        this.selectedIndex = 1;
        this.update();
        return { consume: true };
      }
      return undefined;
    }

    if (matchesKey(data, "down")) {
      const max = this.roster().length - 1;
      this.selectedIndex = Math.min(max, this.selectedIndex + 1);
      this.update();
      return { consume: true };
    }
    if (matchesKey(data, "up")) {
      if (this.selectedIndex === 0) { this.deactivate(); return { consume: true }; }
      this.selectedIndex -= 1;
      this.update();
      return { consume: true };
    }
    if (matchesKey(data, "escape")) { this.deactivate(); return { consume: true }; }
    if (matchesKey(data, Key.enter)) { this.openSelected(); return { consume: true }; }
    if (data === "x" && getSubagentHost()?.tasks) { this.stopSelected(); return { consume: true }; }

    this.deactivate();
    return undefined;
  }

  private editorHasFocus(): boolean {
    const focused = (this.tui as { focusedComponent?: unknown } | undefined)?.focusedComponent;
    return focused == null || focused instanceof Editor;
  }

  private deactivate(): void {
    this.active = false;
    this.selectedIndex = 0;
    this.update();
  }

  private stopSelected(): void {
    const entry = this.roster()[this.selectedIndex];
    if (entry?.kind === "agent") {
      if (this.manager.abort(entry.record.id)) this.ui?.notify(`Stopped "${entry.record.description}".`, "info");
    } else if (entry?.kind === "task") {
      void getSubagentHost()?.stopTask?.(entry.task.id).then(() => this.update());
    }
    this.update();
  }

  private openSelected(): void {
    const entry = this.roster()[this.selectedIndex];
    if (!entry || entry.kind === "main") {
      this.deactivate();
      return;
    }
    if (entry.kind === "task") {
      this.viewingWorkflowId = entry.task.id;
      void Promise.resolve(getSubagentHost()?.openTask?.(entry.task.id, this.ui)).then(() => this.clearViewer(), () => this.clearViewer());
      return;
    }
    if (entry.kind === "workflow") {
      this.viewingWorkflowId = entry.workflow.id;
      void Promise.resolve(this.openWorkflow?.(entry.workflow.id)).then(
        () => this.clearViewer(),
        () => this.clearViewer(),
      );
      return;
    }
    const record = entry.record;
    if (!this.ui) return;
    if (!record.session) {
      this.ui.notify(`Agent is ${record.status} — no session available.`, "info");
      return;
    }
    const session = record.session;
    const activity = this.agentActivity.get(record.id);
    this.viewingAgentId = record.id;

    void this.ui.custom<undefined>(
      (tui, theme, keybindings, done) => {
        this.viewerClose = () => done(undefined);
        return new ConversationViewer(
          tui,
          session,
          record,
          activity,
          theme,
          done,
          () => {
            if (this.manager.abort(record.id)) this.ui?.notify(`Stopped "${record.description}".`, "info");
          },
          keybindings,
          (message: string) => this.manager.steer(record.id, message),
          this.showCost(),
          this.viewerMarkdown,
          this.onViewerMarkdown,
        );
      },
      {
        overlay: true,
        overlayOptions: { anchor: "center", width: "90%", maxHeight: `${VIEWPORT_HEIGHT_PCT}%` },
      },
    ).then(() => this.clearViewer(), () => this.clearViewer());
  }

  private clearViewer(): void {
    const viewed = this.viewingAgentId ?? this.viewingWorkflowId;
    if (viewed !== undefined) {
      const idx = this.roster().findIndex(e =>
        e.kind === "agent" ? e.record.id === viewed
        : e.kind === "workflow" ? e.workflow.id === viewed
        : e.kind === "task" ? e.task.id === viewed
        : false,
      );
      if (idx >= 0) this.selectedIndex = idx;
    }
    this.viewerClose = undefined;
    this.viewingAgentId = undefined;
    this.viewingWorkflowId = undefined;
    this.update();
  }


  private renderBar(width: number, theme: Theme): string[] {
    const rows = this.roster().slice(1) as (WorkflowEntry | AgentEntry | TaskEntry)[];
    if (rows.length === 0) return [];
    const hosted = Boolean(getSubagentHost()?.tasks);
    if (hosted && !this.active) return [];
    const sel = Math.min(this.selectedIndex, rows.length);

    const hint = this.active
      ? hosted ? "↑↓ select · enter view · x stop · esc back" : "↑↓ select · enter view · esc back"
      : "esc to interrupt · ← for agents · ↓ to manage";
    const lines: string[] = [];
    lines.push(truncateToWidth("  " + theme.fg("dim", hint), width));
    lines.push("");
    lines.push(truncateToWidth(`  ${this.bullet(0, sel, theme)} main`, width));

    const { start, end } = windowRange(Math.max(0, sel - 1), rows.length, MAX_AGENT_ROWS);
    const hiddenBelow = rows.length - end;

    if (start > 0) lines.push(this.dimTrailer(`↑ ${start} more`, width, theme));
    for (let a = start; a < end; a++) {
      const row = rows[a];
      lines.push(
        row!.kind === "workflow" ?
          this.renderWorkflowRow(a + 1, sel, row!.workflow, width, theme)
        : row!.kind === "task" ? this.renderTaskRow(a + 1, sel, row!.task, width, theme)
        : this.renderAgentRow(a + 1, sel, row!.record, width, theme),
      );
    }
    if (hiddenBelow > 0) lines.push(this.dimTrailer(`↓ ${hiddenBelow} more`, width, theme));

    return lines;
  }

  private renderTaskRow(rosterIndex: number, sel: number, task: HostTask, width: number, theme: Theme): string {
    const selected = rosterIndex === sel;
    const label = selected ? theme.fg("text", task.label) : task.label;
    return this.rowTail(rosterIndex, sel, this.leftCell(rosterIndex, sel, "command", label, theme), task.stats, width, theme);
  }

  private bullet(rosterIndex: number, sel: number, theme: Theme): string {
    return rosterIndex === sel ? theme.fg("accent", "●") : theme.fg("dim", "○");
  }

  private leftCell(rosterIndex: number, sel: number, kind: string, label: string, theme: Theme): string {
    const selected = rosterIndex === sel;
    return `  ${this.bullet(rosterIndex, sel, theme)} ${theme.fg(selected ? "text" : "muted", kind)}  ${label}`;
  }

  private rowTail(rosterIndex: number, sel: number, left: string, stats: string, width: number, theme: Theme): string {
    return rightAlign(left, rosterIndex === sel ? theme.fg("text", stats) : theme.fg("dim", stats), width);
  }

  private dimTrailer(text: string, width: number, theme: Theme): string {
    return rightAlign("", theme.fg("dim", text), width);
  }

  private renderWorkflowRow(
    rosterIndex: number,
    sel: number,
    workflow: FleetWorkflow,
    width: number,
    theme: Theme,
  ): string {
    const selected = rosterIndex === sel;
    const name = selected ? theme.fg("text", workflow.name) : workflow.name;
    const left = this.leftCell(rosterIndex, sel, "workflow", name, theme);
    const elapsed = (workflow.completedAt ?? Date.now()) - workflow.startedAt;
    const agents = `${workflow.doneCount}/${workflow.totalCount} agent${workflow.totalCount === 1 ? "" : "s"}`;
    const stats = `${agents} · ${formatFleetElapsed(elapsed)} · ${formatFleetTokens(workflow.tokens)}`;
    return this.rowTail(rosterIndex, sel, left, stats, width, theme);
  }

  private renderAgentRow(rosterIndex: number, sel: number, record: AgentRecord, width: number, theme: Theme): string {
    const selected = rosterIndex === sel;
    const name = renderAgentName(record.type, theme, selected
      ? { fallbackColor: "text", bold: hasAgentBadge(record.type) }
      : { fallbackColor: "muted" });
    const description = selected ? theme.fg("text", record.description) : record.description;
    const left = `  ${this.bullet(rosterIndex, sel, theme)} ${name}  ${description}`;
    const tokens = getLifetimeTotal(record.lifetimeUsage);
    const elapsedMs = (record.completedAt ?? Date.now()) - record.startedAt;
    const cost = this.showCost() ? formatCost(getLifetimeCost(record.lifetimeUsage)) : "";
    const stats = `${formatFleetElapsed(elapsedMs)} · ${formatFleetTokens(tokens)}${cost ? ` · ${cost}` : ""}`;
    return this.rowTail(rosterIndex, sel, left, stats, width, theme);
  }
}
