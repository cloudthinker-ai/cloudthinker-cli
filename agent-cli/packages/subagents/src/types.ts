import type { ThinkingLevel } from "@earendil-works/pi-ai";
import type { AgentSession } from "@earendil-works/pi-coding-agent";
import type { LifetimeUsage } from "./usage.ts";

export type { ThinkingLevel };

export type SubagentType = string;

export type MemoryScope = "user" | "project" | "local";

export type IsolationMode = "worktree" | "off";

export interface AgentConfig {
  name: string;
  displayName?: string;
  color?: string;
  description: string;
  builtinToolNames?: string[];
  extSelectors?: string[];
  disallowedTools?: string[];
  extensions: true | string[] | false;
  excludeExtensions?: string[];
  skills: true | string[] | false;
  model?: string;
  thinking?: ThinkingLevel;
  maxTurns?: number;
  persistSession?: boolean;
  outputTranscript?: boolean;
  sessionDir?: string;
  allowedSubagents?: "all" | string[];
  systemPrompt: string;
  promptMode: "replace" | "append";
  inheritContext?: boolean;
  runInBackground?: boolean;
  isolated?: boolean;
  memory?: MemoryScope;
  isolation?: IsolationMode;
  isDefault?: boolean;
  enabled?: boolean;
  source?: "default" | "project" | "global";
  sourcePath?: string;
}

export type JoinMode = 'async' | 'group' | 'smart';

export type WidgetMode = 'all' | 'background' | 'off';

export type ViewerMarkdownMode = 'off' | 'assistant' | 'all';

export type AgentMentionMode = 'model' | 'direct' | 'off';

export interface AgentTombstone {
  handle: string;
  alias?: string;
  id: string;
  type: SubagentType;
  description: string;
  sessionFile: string;
  completedAt: number;
}

export type MentionResolution =
  | { kind: "live"; record: AgentRecord }
  | { kind: "tombstone"; entry: AgentTombstone };

export interface AgentRecord {
  id: string;
  type: SubagentType;
  handle?: string;
  alias?: string;
  description: string;
  status: "queued" | "running" | "completed" | "steered" | "aborted" | "stopped" | "error";
  result?: string;
  error?: string;
  toolUses: number;
  startedAt: number;
  completedAt?: number;
  session?: AgentSession;
  abortController?: AbortController;
  promise?: Promise<string>;
  blocking?: boolean;
  startGate?: Promise<void>;
  groupId?: string;
  joinMode?: JoinMode;
  resultConsumed?: boolean;
  pendingSteers?: string[];
  worktree?: { path: string; branch: string; baseSha: string; workPath: string };
  worktreeResult?: { hasChanges: boolean; branch?: string; path?: string; error?: string };
  toolCallId?: string;
  outputFile?: string;
  sessionFile?: string;
  outputCleanup?: () => void;
  lifetimeUsage: LifetimeUsage;
  compactionCount: number;
  isBackground?: boolean;
  invocation?: AgentInvocation;
  depth?: number;
  structuredJson?: string;
  structuredRetried?: boolean;
  parentAgentId?: string;
  workflowId?: string;
  maxSubagentDepth?: number;
  rootSessionId?: string;
}

export type EffectiveThinkingLevel = ThinkingLevel | "off";

export interface AgentInvocation {
  modelName?: string;
  modelId?: string;
  thinking?: EffectiveThinkingLevel;
  requestedThinking?: EffectiveThinkingLevel;
  requestedModel?: string;
  maxTurns?: number;
  isolated?: boolean;
  inheritContext?: boolean;
  runInBackground?: boolean;
  isolation?: IsolationMode;
}

export interface NotificationDetails {
  id: string;
  description: string;
  status: string;
  toolUses: number;
  turnCount: number;
  maxTurns?: number;
  totalTokens: number;
  totalCost?: number;
  durationMs: number;
  outputFile?: string;
  error?: string;
  resultPreview: string;
  others?: NotificationDetails[];
}

export interface EnvInfo {
  isGitRepo: boolean;
  branch: string;
  platform: string;
}

export interface ScheduledSubagent {
  id: string;
  name: string;
  description: string;
  schedule: string;
  scheduleType: "cron" | "once" | "interval";
  intervalMs?: number;

  subagent_type: SubagentType;
  prompt: string;
  model?: string;
  thinking?: ThinkingLevel;
  max_turns?: number;
  isolated?: boolean;
  isolation?: IsolationMode;

  enabled: boolean;
  createdAt: string;
  lastRun?: string;
  lastStatus?: "success" | "error" | "running";
  nextRun?: string;
  runCount: number;
}

export interface ScheduleStoreData {
  version: 1;
  jobs: ScheduledSubagent[];
}
