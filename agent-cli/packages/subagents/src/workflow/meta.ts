import { createContext, Script } from "node:vm";
import { errorText } from "../error-text.ts";

export interface WorkflowPhaseMeta {
  title: string;
  detail?: string;
  model?: string;
}

export interface WorkflowMeta {
  name: string;
  description: string;
  whenToUse?: string;
  phases?: WorkflowPhaseMeta[];
}

export interface MetaExtraction {
  meta: WorkflowMeta;
  body: string;
}

export class WorkflowMetaError extends Error {}

const META_EVAL_TIMEOUT_MS = 1_000;

const PURE_LITERAL_HINT =
  "The `meta` object must be a PURE LITERAL — no variables, function calls, spreads, or template interpolation.";

const META_DECLARATION = /(^|[\r\n])[ \t]*export[ \t\r\n]+const[ \t\r\n]+meta[ \t\r\n]*=/;

export function hasMetaDeclaration(source: string): boolean {
  return META_DECLARATION.test(source);
}

interface ScanResult {
  end: number;
  sawInterpolation: boolean;
}

function scanObjectLiteral(source: string, open: number): ScanResult {
  let depth = 0;
  let i = open;
  let sawInterpolation = false;
  let mode: "code" | "line-comment" | "block-comment" | "single" | "double" | "template" | "regex" = "code";
  const templateStack: number[] = [];

  while (i < source.length) {
    const c = source[i];
    const next = source[i + 1];

    if (mode === "line-comment") {
      if (c === "\n") mode = "code";
      i++;
      continue;
    }
    if (mode === "block-comment") {
      if (c === "*" && next === "/") { mode = "code"; i += 2; continue; }
      i++;
      continue;
    }
    if (mode === "single" || mode === "double" || mode === "regex") {
      if (c === "\\") { i += 2; continue; }
      if (mode === "single" && c === "'") mode = "code";
      else if (mode === "double" && c === '"') mode = "code";
      else if (mode === "regex" && c === "/") mode = "code";
      // An unterminated regex/string can't run past a newline; bail to code so a
      // misdetected regex (see below) cannot swallow the rest of the literal.
      else if (c === "\n" && mode !== "double") mode = "code";
      i++;
      continue;
    }
    if (mode === "template") {
      if (c === "\\") { i += 2; continue; }
      if (c === "`") { mode = "code"; i++; continue; }
      if (c === "$" && next === "{") {
        sawInterpolation = true;
        templateStack.push(depth);
        depth++;
        mode = "code";
        i += 2;
        continue;
      }
      i++;
      continue;
    }

    if (c === "/" && next === "/") { mode = "line-comment"; i += 2; continue; }
    if (c === "/" && next === "*") { mode = "block-comment"; i += 2; continue; }
    if (c === "'") { mode = "single"; i++; continue; }
    if (c === '"') { mode = "double"; i++; continue; }
    if (c === "`") { mode = "template"; i++; continue; }
    if (c === "/" && isRegexPosition(source, i)) { mode = "regex"; i++; continue; }
    if (c === "{") { depth++; i++; continue; }
    if (c === "}") {
      depth--;
      i++;
      if (templateStack.length > 0 && depth === templateStack[templateStack.length - 1]) {
        templateStack.pop();
        mode = "template";
        continue;
      }
      if (depth === 0) return { end: i, sawInterpolation };
      continue;
    }
    i++;
  }
  return { end: -1, sawInterpolation };
}

function isRegexPosition(source: string, i: number): boolean {
  let j = i - 1;
  while (j >= 0 && /\s/.test(source[j]!)) j--;
  if (j < 0) return true;
  const prev = source[j];
  return !/[\w$)\]]/.test(prev!);
}

function fail(message: string): never {
  throw new WorkflowMetaError(message);
}

function assertPhases(value: unknown): WorkflowPhaseMeta[] | undefined {
  if (value === undefined) return undefined;
  if (!Array.isArray(value)) fail("`meta.phases` must be an array of { title, detail?, model? } objects.");
  return value.map((entry, index) => {
    if (!entry || typeof entry !== "object" || Array.isArray(entry)) {
      fail(`\`meta.phases[${index}]\` must be an object with a \`title\`.`);
    }
    const { title, detail, model } = entry as Record<string, unknown>;
    if (typeof title !== "string" || title.trim() === "") {
      fail(`\`meta.phases[${index}].title\` must be a non-empty string.`);
    }
    if (detail !== undefined && typeof detail !== "string") {
      fail(`\`meta.phases[${index}].detail\` must be a string.`);
    }
    if (model !== undefined && typeof model !== "string") {
      fail(`\`meta.phases[${index}].model\` must be a string.`);
    }
    return { title, ...(detail !== undefined ? { detail } : {}), ...(model !== undefined ? { model } : {}) };
  });
}

export function extractMeta(source: string): MetaExtraction {
  const declaration = META_DECLARATION.exec(source);
  if (!declaration) {
    fail(
      "A workflow script must begin with `export const meta = { name, description }`.\n" +
      PURE_LITERAL_HINT,
    );
  }

  const open = source.indexOf("{", declaration.index + declaration[0].length);
  if (open === -1) fail("`export const meta` must be assigned an object literal.\n" + PURE_LITERAL_HINT);

  const { end: close, sawInterpolation } = scanObjectLiteral(source, open);
  if (close === -1) fail("`meta` object literal is never closed — check for an unbalanced `{`.");

  if (sawInterpolation) {
    // biome-ignore lint/suspicious/noTemplateCurlyInString: quoting the syntax being rejected
    fail("`meta` must not use template interpolation (`${...}`).\n" + PURE_LITERAL_HINT);
  }

  const fragment = source.slice(open, close);
  let value: unknown;
  try {
    value = new Script(`(${fragment})`, { filename: "workflow-meta.js" })
      .runInContext(createContext({}), { timeout: META_EVAL_TIMEOUT_MS });
  } catch (error) {
    const detail = errorText(error);
    if (/timed out|Script execution/i.test(detail)) {
      fail(
        `\`meta\` did not finish evaluating within ${META_EVAL_TIMEOUT_MS}ms — it must be a literal, not a computation.\n` +
        PURE_LITERAL_HINT,
      );
    }
    fail(`\`meta\` could not be evaluated: ${detail}\n${PURE_LITERAL_HINT}`);
  }

  if (!value || typeof value !== "object" || Array.isArray(value)) {
    fail("`meta` must be an object literal.\n" + PURE_LITERAL_HINT);
  }
  const raw = value as Record<string, unknown>;

  if (typeof raw.name !== "string" || raw.name.trim() === "") {
    fail("`meta.name` is required and must be a non-empty string.");
  }
  if (typeof raw.description !== "string" || raw.description.trim() === "") {
    fail("`meta.description` is required and must be a non-empty string.");
  }
  if (raw.whenToUse !== undefined && typeof raw.whenToUse !== "string") {
    fail("`meta.whenToUse` must be a string.");
  }
  const phases = assertPhases(raw.phases);

  const meta: WorkflowMeta = {
    name: raw.name,
    description: raw.description,
    ...(raw.whenToUse !== undefined ? { whenToUse: raw.whenToUse as string } : {}),
    ...(phases !== undefined ? { phases } : {}),
  };

  const exportAt = source.indexOf("export", declaration.index);
  const body = `${source.slice(0, exportAt)}${" ".repeat(6)}${source.slice(exportAt + 6)}`;

  return { meta, body };
}

const workflowNames = new Map<string, string>();

export function workflowCallName(args: { script?: string; scriptPath?: string; name?: string }): string {
  const source = args.script;
  if (source === undefined || source === "") {
    if (args.scriptPath !== undefined) return args.scriptPath.split(/[/\\]/).pop() ?? "workflow";
    return args.name !== undefined && args.name !== "" ? args.name : "workflow";
  }
  const cached = workflowNames.get(source);
  if (cached !== undefined) return cached;
  let name = "workflow";
  try {
    name = extractMeta(source).meta.name;
  } catch {
    // An invalid script still gets a call line; `execute` reports why.
  }
  workflowNames.set(source, name);
  return name;
}
