import { createHash } from "node:crypto";
import { appendFileSync, readFileSync } from "node:fs";
import type { WorkflowExecution } from "./runtime.ts";

export interface WorkflowJournalEntry {
  execution?: WorkflowExecution;
  index: number;
  key: string;
  ok: boolean;
  text?: string;
  resumed?: true;
}

export interface JournalKeyInput {
  receipt?: boolean;
  prompt: string;
  label?: string;
  model?: string;
  agentType?: string;
  effort?: string;
  isolation?: string;
  gate?: string;
  resume?: string;
  schema?: string;
}

export function journalKey(input: JournalKeyInput): string {
  const canonical = JSON.stringify([
    input.prompt,
    input.label ?? null,
    input.model ?? null,
    input.agentType ?? null,
    input.effort ?? null,
    input.isolation ?? null,
    input.gate ?? null,
    input.resume ?? null,
    ...(input.schema !== undefined ? [input.schema] : []),
    ...(input.receipt ? ["execution-receipt-v1"] : []),
  ]);
  return createHash("sha256").update(canonical).digest("hex").slice(0, 32);
}

export function readJournal(path: string): WorkflowJournalEntry[] {
  let raw: string;
  try {
    raw = readFileSync(path, "utf-8");
  } catch {
    return [];
  }

  const entries: WorkflowJournalEntry[] = [];
  for (const line of raw.split("\n")) {
    if (line.trim() === "") continue;
    try {
      const parsed = JSON.parse(line) as unknown;
      if (!isEntry(parsed)) continue;
      entries.push(parsed);
    } catch {
      // A half-written final line, or someone editing the file. Skipping it
      // keeps what came before, and a shorter prefix is still a useful one.
    }
  }
  entries.sort((a, b) => a.index - b.index);
  return entries;
}

export function appendJournal(path: string, entry: WorkflowJournalEntry): void {
  try {
    appendFileSync(path, `${JSON.stringify(entry)}\n`, "utf-8");
  } catch {
    // A journal that cannot be written costs a future resume, nothing more.
  }
}

function isEntry(value: unknown): value is WorkflowJournalEntry {
  if (typeof value !== "object" || value === null) return false;
  const entry = value as Record<string, unknown>;
  return (
    Number.isInteger(entry.index) &&
    (entry.index as number) >= 0 &&
    typeof entry.key === "string" &&
    typeof entry.ok === "boolean" &&
    (entry.execution === undefined || isExecution(entry.execution)) &&
    (entry.text === undefined || typeof entry.text === "string") &&
    (entry.resumed === undefined || entry.resumed === true)
  );
}

function isExecution(value: unknown): value is WorkflowExecution {
  return typeof value === "object" && value !== null && "record_id" in value &&
    typeof value.record_id === "string" && value.record_id.length > 0 &&
    (!("conversation_id" in value) || typeof value.conversation_id === "string");
}
