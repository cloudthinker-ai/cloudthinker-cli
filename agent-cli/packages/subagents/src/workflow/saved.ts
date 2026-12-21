import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { isAbsolute, join } from "node:path";
import { projectRoot, userRoot, workspaceRoot } from "../roots.ts";
import { isSymlink, isUnsafeName, safeReadFile } from "../memory.ts";
import { hasMetaDeclaration } from "./meta.ts";
import { MAX_SCRIPT_LENGTH } from "./runtime.ts";
import { errorText } from "../error-text.ts";

const WORKFLOW_EXTENSION = ".js";

export function savedWorkflowRoots(cwd: string): string[] {
  return [
    projectRoot(cwd, "workflows"),
    workspaceRoot(cwd, "workflows"),
    userRoot("workflows"),
  ];
}

export type SavedWorkflow =
  | { ok: true; script: string; path: string }
  | { ok: false; message: string };

export function readSavedWorkflow(name: string, cwd: string): SavedWorkflow {
  const trimmed = name.trim();
  if (isUnsafeName(trimmed)) {
    return {
      ok: false,
      message:
        `"${name}" is not a usable workflow name. Use letters, digits, dots, hyphens and underscores only ` +
        "— a path is what `scriptPath` is for.",
    };
  }

  const roots = savedWorkflowRoots(cwd);
  for (const root of roots) {
    if (isSymlink(root)) continue;
    const path = join(root, `${trimmed}${WORKFLOW_EXTENSION}`);
    const script = safeReadFile(path);
    if (script === undefined) continue;
    if (!hasMetaDeclaration(script)) {
      return {
        ok: false,
        message:
          `"${path}" is not a workflow script — it has no \`export const meta = { name, description }\` ` +
          "declaration. Nothing was run.",
      };
    }
    return { ok: true, script, path };
  }

  const known = listSavedWorkflows(cwd);
  return {
    ok: false,
    message:
      `No saved workflow named "${trimmed}". Looked in: ${roots.join(", ")}. ` +
      (known.length > 0
        ? `Available: ${known.join(", ")}.`
        : "Save one as `<name>.js` in one of those directories, or pass `script`/`scriptPath` instead."),
  };
}

export function resolveWorkflowSource(
  ref: { name?: string; scriptPath?: string },
  cwd: string,
): SavedWorkflow {
  const path = ref.scriptPath?.trim();
  if (path !== undefined && path !== "") {
    const resolved = isAbsolute(path) ? path : join(cwd, path);
    try {
      return { ok: true, script: readFileSync(resolved, "utf-8"), path: resolved };
    } catch (err) {
      return {
        ok: false,
        message: `Could not read workflow script "${resolved}": ${errorText(err)}`,
      };
    }
  }
  const name = ref.name?.trim();
  if (name !== undefined && name !== "") return readSavedWorkflow(name, cwd);
  return { ok: false, message: "A workflow reference needs a `name` or a `scriptPath`." };
}

export function listSavedWorkflows(cwd: string): string[] {
  const names = new Set<string>();
  for (const root of savedWorkflowRoots(cwd)) {
    if (!existsSync(root) || isSymlink(root)) continue;
    let entries: string[];
    try {
      entries = readdirSync(root);
    } catch {
      continue;
    }
    for (const entry of entries) {
      if (!entry.endsWith(WORKFLOW_EXTENSION)) continue;
      const name = entry.slice(0, -WORKFLOW_EXTENSION.length);
      if (isUnsafeName(name)) continue;
      if (isWorkflowFile(join(root, entry))) names.add(name);
    }
  }
  return [...names].sort();
}

function isWorkflowFile(path: string): boolean {
  try {
    if (statSync(path).size > MAX_SCRIPT_LENGTH) return false;
  } catch {
    return false;
  }
  const source = safeReadFile(path);
  return source !== undefined && hasMetaDeclaration(source);
}

export function resolveWorkflowScript(
  params: { script?: string; scriptPath?: string; name?: string },
  cwd: string,
): { ok: true; script: string; scriptPath?: string } | { ok: false; message: string } {
  const path = params.scriptPath?.trim();
  if (path !== undefined && path !== "") {
    const resolved = resolveWorkflowSource({ scriptPath: path }, cwd);
    return resolved.ok ? { ok: true, script: resolved.script, scriptPath: resolved.path } : resolved;
  }
  const script = params.script;
  if (script !== undefined && script.trim() !== "") return { ok: true, script };

  const name = params.name?.trim();
  if (name !== undefined && name !== "") {
    const saved = resolveWorkflowSource({ name }, cwd);
    return saved.ok ? { ok: true, script: saved.script, scriptPath: saved.path } : saved;
  }

  const known = listSavedWorkflows(cwd);
  return {
    ok: false,
    message:
      "Provide `script` (inline source), `scriptPath` (a file to read), or `name` (a saved workflow). " +
      "`scriptPath` takes precedence, then `script`, then `name`." +
      (known.length > 0 ? ` Saved workflows: ${known.join(", ")}.` : ""),
  };
}
