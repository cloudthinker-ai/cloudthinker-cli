import { getSubagentHost } from "../host.ts";

import { stripTerminalSequences, Text, truncateToWidth, visibleWidth } from "@earendil-works/pi-tui";
import type { WorkflowEntryData } from "../workflow/entry.ts";
import type { WorkflowMeta } from "../workflow/meta.ts";
import {
  buildPhaseGroups,
  collapse,
  formatDuration,
  header,
  sizeWarning,
  stats,
  type WorkflowAgentEntry,
  type WorkflowEntry,
  type WorkflowRunStatus,
} from "../workflow/progress.ts";
import type { Theme } from "./agent-widget.ts";
import { magnitude } from "./magnitude.ts";

const LABEL_COLUMN_MAX = 28;

const DEFAULT_WIDTH = 80;


export interface WorkflowGlyphs {
  pointer: string;
  tick: string;
  cross: string;
  running: string;
  groupTop: string;
  groupMid: string;
  groupBottom: string;
  vertical: string;
  branch: string;
  lastBranch: string;
  log: string;
  warning: string;
}

export const UNICODE_GLYPHS: WorkflowGlyphs = {
  pointer: "▸",
  tick: "✔",
  cross: "✘",
  running: "⟳",
  groupTop: "╭─",
  groupMid: "├─",
  groupBottom: "╰─",
  vertical: "│",
  branch: "├─",
  lastBranch: "└─",
  log: "⎿",
  warning: "⚠",
};

export const ASCII_GLYPHS: WorkflowGlyphs = {
  pointer: ">",
  tick: "√",
  cross: "×",
  running: "*",
  groupTop: ",-",
  groupMid: "|-",
  groupBottom: "`-",
  vertical: "|",
  branch: "|-",
  lastBranch: "`-",
  log: "\\",
  warning: "!",
};


export type WorkflowCardColor = "success" | "error" | "warning" | "dim" | "muted" | "toolTitle" | "accent";

export interface WorkflowCardSegment {
  text: string;
  color?: WorkflowCardColor;
  bold?: boolean;
}

export type WorkflowCardLine = WorkflowCardSegment[];

export interface WorkflowCardTask {
  status: WorkflowRunStatus;
  workflowName?: string;
  summary?: string;
  description?: string;
  startTime: number;
  endTime?: number;
  totalPausedMs?: number;
}

export interface WorkflowCardInput {
  progress: readonly WorkflowEntry[];
  task: WorkflowCardTask;
  meta?: WorkflowMeta;
  agentCount?: number;
  totalTokens?: number;
  agentCap?: number;
  tokenCap?: number;
  now?: number;
  width?: number;
  ascii?: boolean;
  showToolTitle?: boolean;
}


export function formatCompactTokens(count: number): string {
  return magnitude(count);
}

export function formatModel(
  entry: WorkflowAgentEntry,
  opts?: { canonical?: boolean },
): string | undefined {
  const { fallbackModel, requestedModel } = entry;
  const model = opts?.canonical ? entry.modelId ?? entry.model : entry.model;
  const primary = model && fallbackModel && model !== fallbackModel ? `${model}→${fallbackModel}` : model ?? fallbackModel;
  if (primary === undefined) return undefined;
  return requestedModel !== undefined && requestedModel !== primary
    ? `${primary} (asked ${requestedModel})`
    : primary;
}

export function formatThinking(entry: WorkflowAgentEntry): string | undefined {
  if (getSubagentHost()) return undefined;
  const { thinking, requestedThinking } = entry;
  if (!thinking) return undefined;
  return requestedThinking !== undefined && requestedThinking !== thinking
    ? `thinking: ${thinking} (asked ${requestedThinking})`
    : `thinking: ${thinking}`;
}

export const REPLAYED_ANNOTATION = "from resume journal";

export function agentStatSegments(entry: WorkflowAgentEntry): string[] {
  const parts: string[] = [];
  if (entry.agentType) parts.push(entry.agentType);
  const model = formatModel(entry);
  if (model) parts.push(model);
  if (entry.tokens) parts.push(formatCompactTokens(entry.tokens));
  if (entry.toolCalls) parts.push(`${entry.toolCalls} tool call${entry.toolCalls === 1 ? "" : "s"}`);
  if (entry.durationMs) parts.push(formatDuration(entry.durationMs));
  return parts;
}

function rowGlyph(entry: WorkflowAgentEntry, glyphs: WorkflowGlyphs): WorkflowCardSegment {
  if (entry.state === "done") return { text: glyphs.tick, color: "success" };
  if (entry.state === "error") return { text: glyphs.cross, color: "error" };
  return { text: glyphs.running };
}


export function clampLine(line: WorkflowCardLine, width: number): WorkflowCardLine {
  const clamped: WorkflowCardLine = [];
  let used = 0;
  for (const segment of line) {
    const segmentWidth = visibleWidth(segment.text);
    if (used + segmentWidth <= width) {
      clamped.push(segment);
      used += segmentWidth;
      continue;
    }
    const room = width - used;
    if (room > 0) {
      clamped.push({ ...segment, text: stripTerminalSequences(truncateToWidth(segment.text, room, "…")) });
    }
    return clamped;
  }
  return clamped;
}

const lineWidth = (line: WorkflowCardLine) => line.reduce((sum, s) => sum + visibleWidth(s.text), 0);

export function layoutWorkflowCard(input: WorkflowCardInput): WorkflowCardLine[] {
  const glyphs = input.ascii ? ASCII_GLYPHS : UNICODE_GLYPHS;
  const width = Math.max(1, input.width ?? DEFAULT_WIDTH);
  const now = input.now ?? Date.now();

  const groups = buildPhaseGroups(input.progress, input.meta?.phases);
  const { agents, logs } = collapse(input.progress);
  const totals = stats(input.progress, input.agentCount ?? 0);
  const head = header(input.task, input.meta, groups, input.agentCount ?? 0, now);

  const lines: WorkflowCardLine[] = [];

  const left: WorkflowCardLine = input.showToolTitle
    ? [
        { text: `${glyphs.pointer} `, color: "toolTitle" },
        { text: "ct_workflow", color: "toolTitle", bold: true },
        { text: "  " },
        { text: head.name, color: "muted" },
      ]
    : [{ text: "  " }, { text: head.name, color: "toolTitle", bold: true }];
  const statsWidth = visibleWidth(head.stats);
  const clampedLeft = clampLine(left, Math.max(0, width - statsWidth - 1));
  const gap = Math.max(1, width - lineWidth(clampedLeft) - statsWidth);
  lines.push([...clampedLeft, { text: " ".repeat(gap) }, { text: head.stats, color: "dim" }]);

  if (head.subtext) lines.push(clampLine([{ text: `  ${head.subtext}`, color: "dim" }], width));

  const labelColumn = Math.min(
    LABEL_COLUMN_MAX,
    Math.max(0, ...groups.flatMap(group => group.agents.map(a => visibleWidth(a.label)))),
  );

  groups.forEach((group, groupIndex) => {
    const lastGroup = groupIndex === groups.length - 1;
    lines.push(
      clampLine(
        [
          { text: "  " },
          {
            text: `${
              lastGroup ? glyphs.groupBottom
              : groupIndex === 0 ? glyphs.groupTop
              : glyphs.groupMid
            } `,
            color: "dim",
          },
          { text: group.title },
        ],
        width,
      ),
    );

    const rail = lastGroup ? "  " : `${glyphs.vertical} `;
    group.agents.forEach((entry, agentIndex) => {
      const lastAgent = agentIndex === group.agents.length - 1;
      const segments: WorkflowCardLine = [
        { text: "  " },
        { text: rail, color: "dim" },
        { text: `${lastAgent ? glyphs.lastBranch : glyphs.branch} `, color: "dim" },
        rowGlyph(entry, glyphs),
        { text: " " },
      ];

      const statParts = entry.cached
        ? [REPLAYED_ANNOTATION, ...agentStatSegments(entry)]
        : agentStatSegments(entry);
      const pad = Math.max(0, labelColumn - visibleWidth(entry.label));
      segments.push({ text: statParts.length > 0 ? entry.label + " ".repeat(pad) : entry.label });
      for (const part of statParts) {
        segments.push({ text: " · ", color: "dim" }, { text: part, color: "dim" });
      }
      lines.push(clampLine(segments, width));
    });
  });

  for (const message of logs) {
    const [first, ...rest] = message.split("\n");
    lines.push(clampLine([{ text: `  ${glyphs.log}  ${first}`, color: "dim" }], width));
    for (const continuation of rest) {
      lines.push(clampLine([{ text: `     ${continuation}`, color: "dim" }], width));
    }
  }

  const totalTokens =
    input.totalTokens ?? agents.reduce((sum, entry) => sum + (entry.tokens ?? 0), 0);
  const warning = sizeWarning({
    scheduledAgents: Math.max(input.agentCount ?? 0, totals.total),
    startedAgents: totals.started,
    totalTokens,
    agentCap: input.agentCap,
    tokenCap: input.tokenCap,
  });
  if (warning) {
    lines.push(
      clampLine([{ text: `  ${glyphs.warning} Large workflow · /agents → Workflows to stop`, color: "warning" }], width),
    );
  }

  return lines;
}


export function styleWorkflowCardLines(lines: readonly WorkflowCardLine[], theme: Theme): string[] {
  return lines.map(line =>
    line
      .map(segment => {
        const text = segment.bold ? theme.bold(segment.text) : segment.text;
        return segment.color ? theme.fg(segment.color, text) : text;
      })
      .join(""),
  );
}

export function renderWorkflowCard(input: WorkflowCardInput, theme: Theme): Text {
  return new Text(styleWorkflowCardLines(layoutWorkflowCard(input), theme).join("\n"), 0, 0);
}

export function renderWorkflowEntryCard(data: WorkflowEntryData | undefined, theme: Theme): Text | undefined {
  if (!data) return undefined;
  return renderWorkflowCard(
    {
      progress: data.progress,
      task: {
        status: data.status,
        workflowName: data.name,
        startTime: data.startTime,
        endTime: data.endTime,
      },
      meta: data.meta,
      agentCount: data.agentCount,
      totalTokens: data.totalTokens,
      showToolTitle: true,
    },
    theme,
  );
}
