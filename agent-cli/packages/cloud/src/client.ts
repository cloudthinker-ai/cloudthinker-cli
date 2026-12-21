import { execFile } from "node:child_process";
import { promisify } from "node:util";

import { conversationPathSegment } from "./conversation-id.ts";

export const DEFAULT_BASE_URL = "https://app.cloudthinker.io";
const TOKEN_COMMAND_TIMEOUT_MS = 120_000;
const SAFE_BINARY_PATH = /^(?:\/|[A-Za-z]:[\\/])[A-Za-z0-9._\\\/+-]+$/;

export class CloudThinkerApiError extends Error {
	readonly status: number;
	readonly code: string | undefined;
	readonly context: Record<string, unknown> | undefined;

	constructor(
		status: number,
		message: string,
		options: { code?: string; context?: Record<string, unknown> } = {},
	) {
		super(message);
		this.name = "CloudThinkerApiError";
		this.status = status;
		this.code = options.code;
		this.context = options.context;
	}
}

export interface CommandResult {
	status: number | null;
	stdout: string;
}

export type CommandRunner = (command: string, args: string[]) => Promise<CommandResult>;

const execFileAsync = promisify(execFile);
export const runCommand: CommandRunner = async (command, args) => {
	try {
		const result = await execFileAsync(command, args, { encoding: "utf8", timeout: TOKEN_COMMAND_TIMEOUT_MS });
		return { status: 0, stdout: result.stdout };
	} catch (error) {
		const code = error && typeof error === "object" && "code" in error ? error.code : null;
		const stdout = error && typeof error === "object" && "stdout" in error ? error.stdout : "";
		return {
			status: typeof code === "number" ? code : null,
			stdout: typeof stdout === "string" ? stdout : "",
		};
	}
};

export function tokenBinary(env: NodeJS.ProcessEnv = process.env): string {
	const configured = env.CLOUDTHINKER_BIN?.trim();
	return configured && SAFE_BINARY_PATH.test(configured) ? configured : "cloudthinker";
}

export function tokenCommand(env: NodeJS.ProcessEnv = process.env): string {
	return `${tokenBinary(env)} auth token`;
}

export function tokenCommandArgs(env: NodeJS.ProcessEnv = process.env): string[] {
	const workspace = env.CLOUDTHINKER_WORKSPACE?.trim();
	return workspace ? ["auth", "token", "--workspace", workspace] : ["auth", "token"];
}

export function resolveBaseUrl(env: NodeJS.ProcessEnv = process.env): string {
	const configured = env.CLOUDTHINKER_URL?.trim();
	const origin = configured && configured.length > 0 ? configured : DEFAULT_BASE_URL;
	return origin.replace(/\/+$/, "");
}

export interface CommandTool {
	name: string;
	title: string;
	description: string;
	kind: "read" | "write" | "run";
	input_schema: Record<string, unknown>;
}

export interface CommandToolResult {
	text: string;
	structured?: Record<string, unknown> | null;
	error?: { code: string; message: string; next_action?: string | null } | null;
}

export class TokenSource {
	private cachedFor: string | undefined;
	private cachedToken: string | undefined;
	private pending: { commandKey: string; generation: number; promise: Promise<string> } | undefined;
	private generation = 0;
	private readonly env: NodeJS.ProcessEnv;
	private readonly run: CommandRunner;

	constructor(env: NodeJS.ProcessEnv = process.env, run: CommandRunner = runCommand) {
		this.env = env;
		this.run = run;
	}

	private get commandKey(): string {
		return [tokenBinary(this.env), ...tokenCommandArgs(this.env)].join(" ");
	}

	private cache(token: string | undefined, commandKey: string): void {
		this.cachedFor = token === undefined ? undefined : commandKey;
		this.cachedToken = token;
	}

	private get cached(): string | undefined {
		return this.cachedFor === this.commandKey ? this.cachedToken : undefined;
	}

	get fromEnvironment(): boolean {
		return (this.env.CLOUDTHINKER_TOKEN?.trim() ?? "").length > 0;
	}

	async resolve(): Promise<string> {
		const configured = this.env.CLOUDTHINKER_TOKEN?.trim();
		if (configured) return configured;
		if (this.cached) return this.cached;
		const commandKey = this.commandKey;
		const pendingCommand = this.pending;
		if (pendingCommand?.commandKey === commandKey && pendingCommand.generation === this.generation) {
			return pendingCommand.promise;
		}
		const generation = this.generation;
		const args = tokenCommandArgs(this.env);
		const binary = tokenBinary(this.env);
		const pending = (async () => {
			const result = await this.run(binary, args);
			const token = result.stdout.trim();
			if (result.status !== 0 || token.length === 0) {
				throw new CloudThinkerApiError(
					401,
					`\`cloudthinker ${args.join(" ")}\` exited with code ${result.status ?? "null"}. Run \`cloudthinker login\`.`,
				);
			}
			if (this.generation === generation && this.commandKey === commandKey) {
				this.cache(token, commandKey);
			}
			return token;
		})();
		const pendingRecord = { commandKey, generation, promise: pending };
		this.pending = pendingRecord;
		try {
			return await pending;
		} finally {
			if (this.pending === pendingRecord) this.pending = undefined;
		}
	}

	invalidate(rejectedToken?: string): void {
		if (rejectedToken === undefined || this.cached === rejectedToken) {
			this.generation += 1;
			this.cache(undefined, this.commandKey);
			this.pending = undefined;
		}
	}
}

const processTokens = new TokenSource();

export interface AutoModeStatus {
	enabled: boolean;
	can_edit: boolean;
}

export interface SessionCreated {
	conversation_id: string;
	workspace_id: string;
	web_url: string;
	auto_mode: AutoModeStatus;
	selected_agent_reference?: string;
}


export interface MirrorEntryInput {
	entry_id: string;
	parent_id: string | null;
	entry_type: string;
	payload: unknown;
}

export interface EntriesAppended {
	stored: number;
	last_seq: number;
}

export interface MirrorEntry extends MirrorEntryInput {
	seq: number;
}

export interface EntryPage {
	entries: MirrorEntry[];
	last_seq: number;
}

export interface ExecutionRequest {
	conversation_id: string;
	connection_list: string[];
	script: string;
	timeout: number;
	run_in_background: boolean;
}

export type ExecutionResult =
	| { status: "completed"; return_code: number; stdout: string; stderr: string }
	| { status: "running"; task_id: string };

export type WriteStatus =
	| "required_approval"
	| "approved"
	| "declined"
	| "denied"
	| "outcome_unknown"
	| "executed"
	| "failed";

export interface WriteRequest {
	conversation_id: string;
	tool_call_id: string;
	connection_list: string[];
	script: string;
	reasoning: string;
	timeout: number;
	run_in_background: boolean;
	recent_user_messages: string[];
}

export type WriteVerdict = "allow" | "require_approval" | "escalate" | "hard_deny";

export interface CloudWrite {
	id: string;
	conversation_id: string;
	tool_call_id: string;
	connection_list: string[];
	script: string;
	reasoning: string;
	verdict: WriteVerdict;
	verdict_reason: string;
	status: WriteStatus;
	decided_by_name: string | null;
	decline_reason: string | null;
	task_id: string | null;
	return_code: number | null;
	expires_at: string;
	web_url: string;
	can_respond?: boolean | null;
	approval_instructions?: string | null;
}

export interface WriteOutcome {
	write: CloudWrite;
	execution: ExecutionResult | null;
}

export type ExecutionOutputStatus = "running" | "done" | "error" | "cancelled" | "unknown";

export interface ExecutionOutput {
	status: ExecutionOutputStatus;
	output: string;
	next_cursor: number;
	truncated: boolean;
	exit_code?: number | null;
	termination_reason?: string | null;
}

export interface GatewayModel {
	id: string;
	name: string;
	reasoning: boolean;
	contextWindow: number;
	maxTokens: number;
	input: ("text" | "image")[];
}

export interface AgentCliWorkspace {
	workspace_id: string;
	workspace_name: string;
	organization_id: string | null;
	organization_name: string | null;
	current: boolean;
}

export interface SessionCredits {
	credits_used: number;
	tokens_consumed: number;
}

export interface Identity {
	user_email: string;
	workspace_id: string;
	workspace_name: string;
	organization_id: string | null;
}

export interface ConnectionEntry {
	prefix: string;
	alias: string;
	execution_method: "cli" | "sdk";
	description: string;
}

export interface ConnectionsContext {
	xml: string;
	prefixes: string[];
	connections?: ConnectionEntry[];
}

interface ConnectionContent {
	content: string;
}

interface ToolSearchRequest {
	conversation_id: string;
	query: string;
	limit?: number;
}

interface LoadConnectionSkillRequest {
	conversation_id: string;
	connection_prefix: string;
	skill_names?: string[];
}

export interface WorkspaceAutoMode {
	enabled: boolean;
}

export type SkillContentStatus = "available" | "missing" | "invalid" | "unknown";

export interface WorkspaceSkill {
	name: string;
	description: string;
	enabled: boolean;
	updated_at: string;
	content_status: SkillContentStatus;
}

export type RunStatus =
	| "pending"
	| "running"
	| "succeeded"
	| "failed"
	| "required_approval";

export interface RunSubmitted {
	run_id: string;
	conversation_id: string;
	status: RunStatus;
	web_url: string;
}

export interface RunState {
	run_id: string;
	conversation_id: string | null;
	status: RunStatus;
	answer: string | null;
	message: string | null;
	failure_kind: string | null;
	web_url: string | null;
}

export interface RunPendingApproval {
	tool_call_id: string;
	tool_name: string;
	reason: string;
	arguments: string;
	decidable: boolean;
}

export interface RunApproval {
	run_id: string;
	status: RunStatus;
	web_url: string | null;
	pending: RunPendingApproval | null;
}

export interface RunDecision {
	run_id: string;
	decision: "approve" | "decline";
}

interface CallOptions {
	method: string;
	path: string;
	body?: unknown;
	query?: Record<string, string | number | undefined>;
	timeoutMs: number;
	signal?: AbortSignal;
}

const DEFAULT_TIMEOUT_MS = 30_000;
const SESSION_CREATE_TIMEOUT_MS = 90_000;

export class CloudThinkerClient {
	readonly baseUrl: string;
	private readonly tokens: TokenSource;
	private readonly fetchImpl: typeof fetch;

	constructor(options: {
		baseUrl?: string;
		tokens?: TokenSource;
		fetchImpl?: typeof fetch;
	} = {}) {
		this.baseUrl = options.baseUrl ?? resolveBaseUrl();
		this.tokens = options.tokens ?? processTokens;
		this.fetchImpl = options.fetchImpl ?? fetch;
	}

	invalidateTokens(): void {
		this.tokens.invalidate();
	}

	get apiUrl(): string {
		return `${this.baseUrl}/api/v1`;
	}

	async createSession(body: {
		cwd: string;
		title?: string;
		source_conversation_id?: string;
		selected_agent_reference?: string;
		skip_sandbox_warmup?: boolean;
	}): Promise<SessionCreated> {
		if (body.source_conversation_id !== undefined) {
			conversationPathSegment(body.source_conversation_id);
		}
		const created = await this.json<SessionCreated>({
			method: "POST",
			path: "/agent-cli/sessions",
			body,
			timeoutMs: SESSION_CREATE_TIMEOUT_MS,
		});
		conversationPathSegment(created.conversation_id);
		return created;
	}

	appendEntries(
		conversationId: string,
		entries: MirrorEntryInput[],
	): Promise<EntriesAppended> {
		return this.json({
			method: "PUT",
			path: `/agent-cli/sessions/${conversationPathSegment(conversationId)}/entries`,
			body: { entries },
			timeoutMs: 60_000,
		});
	}

	listEntries(
		conversationId: string,
		query: { after_seq?: number; limit?: number } = {},
	): Promise<EntryPage> {
		return this.json({
			method: "GET",
			path: `/agent-cli/sessions/${conversationPathSegment(conversationId)}/entries`,
			query,
			timeoutMs: DEFAULT_TIMEOUT_MS,
		});
	}

	execute(body: ExecutionRequest, signal?: AbortSignal): Promise<ExecutionResult> {
		conversationPathSegment(body.conversation_id);
		return this.json({
			method: "POST",
			path: "/agent-cli/executions",
			body,
			timeoutMs: body.timeout * 1000 + 30_000,
			signal,
		});
	}

	readExecution(
		taskId: string,
		query: { conversation_id: string; since?: number },
		signal?: AbortSignal,
	): Promise<ExecutionOutput> {
		conversationPathSegment(query.conversation_id);
		return this.json({
			method: "GET",
			path: `/agent-cli/executions/${encodeURIComponent(taskId)}`,
			query,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	requestWrite(body: WriteRequest, signal?: AbortSignal): Promise<WriteOutcome> {
		conversationPathSegment(body.conversation_id);
		return this.json({
			method: "POST",
			path: "/agent-cli/writes",
			body,
			timeoutMs: body.timeout * 1000 + 60_000,
			signal,
		});
	}

	getWrite(writeId: string, signal?: AbortSignal): Promise<CloudWrite> {
		return this.json({
			method: "GET",
			path: `/agent-cli/writes/${encodeURIComponent(writeId)}`,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	getRunApproval(runId: string, signal?: AbortSignal): Promise<RunApproval> {
		return this.json({
			method: "GET",
			path: `/agent-cli/runs/${encodeURIComponent(runId)}/approval`,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	decideRun(
		runId: string,
		body: { tool_call_id: string; decision: "approve" | "decline"; reason?: string },
		signal?: AbortSignal,
	): Promise<RunDecision> {
		return this.json({
			method: "POST",
			path: `/agent-cli/runs/${encodeURIComponent(runId)}/decision`,
			body,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	decideWrite(
		writeId: string,
		body: { decision: "approve" | "decline"; reason?: string },
		signal?: AbortSignal,
	): Promise<CloudWrite> {
		return this.json({
			method: "POST",
			path: `/agent-cli/writes/${encodeURIComponent(writeId)}/decision`,
			body,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	runWrite(
		writeId: string,
		timeoutSeconds: number,
		signal?: AbortSignal,
	): Promise<WriteOutcome> {
		return this.json({
			method: "POST",
			path: `/agent-cli/writes/${encodeURIComponent(writeId)}/run`,
			timeoutMs: timeoutSeconds * 1000 + 30_000,
			signal,
		});
	}

	readCredits(conversationId: string): Promise<SessionCredits> {
		return this.json({
			method: "GET",
			path: `/agent-cli/sessions/${conversationPathSegment(conversationId)}/credits`,
			timeoutMs: DEFAULT_TIMEOUT_MS,
		});
	}

	async listModels(): Promise<GatewayModel[]> {
		const page = await this.json<{ models: GatewayModel[] }>({
			method: "GET",
			path: "/agent-cli/models",
			timeoutMs: 15_000,
		});
		return page.models;
	}

	async listWorkspaces(): Promise<AgentCliWorkspace[] | undefined> {
		try {
			const page = await this.json<{ workspaces: AgentCliWorkspace[] }>({
				method: "GET",
				path: "/agent-cli/workspaces",
				timeoutMs: 15_000,
			});
			return page.workspaces;
		} catch (error) {
			if (error instanceof CloudThinkerApiError && (error.status === 404 || error.status === 405)) return undefined;
			throw error;
		}
	}

	async listCommandTools(): Promise<CommandTool[] | undefined> {
		try {
			const page = await this.json<{ tools: CommandTool[] }>({
				method: "GET",
				path: "/agent-cli/tools",
				timeoutMs: 15_000,
			});
			return page.tools;
		} catch (error) {
			if (error instanceof CloudThinkerApiError && (error.status === 404 || error.status === 405)) return undefined;
			throw error;
		}
	}

	callCommandTool(
		name: string,
		args: Record<string, unknown>,
		signal?: AbortSignal,
	): Promise<CommandToolResult> {
		return this.json({
			method: "POST",
			path: `/agent-cli/tools/${encodeURIComponent(name)}`,
			body: { arguments: args },
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	whoami(): Promise<Identity> {
		return this.json({
			method: "GET",
			path: "/cli/whoami",
			timeoutMs: 15_000,
		});
	}

	getConnectionsContext(): Promise<ConnectionsContext> {
		return this.json({
			method: "GET",
			path: "/agent-cli/connections",
			timeoutMs: 15_000,
		});
	}

	searchConnectionTools(body: ToolSearchRequest, signal?: AbortSignal): Promise<ConnectionContent> {
		conversationPathSegment(body.conversation_id);
		return this.json({
			method: "POST",
			path: "/agent-cli/tools/search",
			body,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	loadConnectionSkill(body: LoadConnectionSkillRequest, signal?: AbortSignal): Promise<ConnectionContent> {
		conversationPathSegment(body.conversation_id);
		return this.json({
			method: "POST",
			path: "/agent-cli/skills/load",
			body,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	setWorkspaceAutoMode(workspaceId: string, enabled: boolean): Promise<WorkspaceAutoMode> {
		return this.json({
			method: "PATCH",
			path: `/workspaces/${encodeURIComponent(workspaceId)}/auto-mode`,
			body: { enabled },
			timeoutMs: 15_000,
		});
	}

	async resendInterruptNotification(conversationId: string): Promise<void> {
		conversationPathSegment(conversationId);
		await this.send({
			method: "POST",
			path: "/notifications/interrupt/resend",
			query: { conversation_id: conversationId },
			timeoutMs: 15_000,
		});
	}

	listSkills(): Promise<WorkspaceSkill[]> {
		return this.json({
			method: "GET",
			path: "/custom-skills/",
			timeoutMs: 30_000,
		});
	}

	async downloadSkill(name: string): Promise<Uint8Array> {
		const response = await this.send({
			method: "GET",
			path: `/custom-skills/${encodeURIComponent(name)}/download`,
			timeoutMs: 60_000,
		});
		return new Uint8Array(await response.arrayBuffer());
	}

	submitRun(
		body: {
			prompt: string;
			selection: { option_id: string; thinking_effort?: string | null };
			conversation_id?: string;
			source_conversation_id?: string;
			selected_agent_reference?: string;
		},
		signal?: AbortSignal,
	): Promise<RunSubmitted> {
		if (body.conversation_id !== undefined) {
			conversationPathSegment(body.conversation_id);
		}
		if (body.source_conversation_id !== undefined) {
			conversationPathSegment(body.source_conversation_id);
		}
		return this.json({
			method: "POST",
			path: "/cli/runs",
			body,
			timeoutMs: 60_000,
			signal,
		});
	}

	getRun(runId: string, signal?: AbortSignal): Promise<RunState> {
		return this.json({
			method: "GET",
			path: `/cli/runs/${encodeURIComponent(runId)}`,
			timeoutMs: DEFAULT_TIMEOUT_MS,
			signal,
		});
	}

	private async json<T>(options: CallOptions): Promise<T> {
		const response = await this.send(options);
		return (await response.json()) as T;
	}

	private async send(options: CallOptions): Promise<Response> {
		const token = await this.tokens.resolve();
		const response = await this.attempt(options, token);
		if (response.status === 401 && !this.tokens.fromEnvironment) {
			this.tokens.invalidate(token);
			return this.checked(await this.attempt(options, await this.tokens.resolve()));
		}
		return this.checked(response);
	}

	private async attempt(options: CallOptions, token: string): Promise<Response> {
		const url = new URL(`${this.apiUrl}${options.path}`);
		for (const [key, value] of Object.entries(options.query ?? {})) {
			if (value !== undefined) url.searchParams.set(key, String(value));
		}
		const headers: Record<string, string> = {
			Authorization: `Bearer ${token}`,
			Accept: "application/json",
		};
		if (options.body !== undefined) headers["Content-Type"] = "application/json";
		const timeout = AbortSignal.timeout(options.timeoutMs);
		try {
			return await this.fetchImpl(url, {
				method: options.method,
				headers,
				body: options.body === undefined ? undefined : JSON.stringify(options.body),
				signal: options.signal ? AbortSignal.any([timeout, options.signal]) : timeout,
			});
		} catch (error) {
			throw new CloudThinkerApiError(0, describeTransportFailure(error, url));
		}
	}

	private async checked(response: Response): Promise<Response> {
		if (response.ok) return response;
		const error = await readError(response);
		throw new CloudThinkerApiError(response.status, error.message, error);
	}
}

function describeTransportFailure(error: unknown, url: URL): string {
	const reason = error instanceof Error ? error.message : String(error);
	return `Could not reach ${url.origin}: ${reason}`;
}

async function readError(response: Response): Promise<{
	message: string;
	code?: string;
	context?: Record<string, unknown>;
}> {
	const fallback = `${response.status} ${response.statusText}`.trim();
	let body: unknown;
	try {
		body = JSON.parse(await response.text());
	} catch {
		return { message: fallback };
	}
	if (typeof body !== "object" || body === null) return { message: fallback };
	const envelope = body as {
		error?: { code?: unknown; message?: unknown; context?: unknown };
		detail?: unknown;
	};
	const message = envelope.error?.message;
	const code = envelope.error?.code;
	const context = envelope.error?.context;
	const details = {
		...(typeof code === "string" && code.length > 0 ? { code } : {}),
		...(typeof context === "object" && context !== null ? { context: context as Record<string, unknown> } : {}),
	};
	if (typeof message === "string" && message.length > 0) return { message, ...details };
	const detail = envelope.detail;
	if (typeof detail === "string" && detail.length > 0) return { message: detail, ...details };
	if (detail !== undefined && detail !== null) return { message: JSON.stringify(detail), ...details };
	return { message: fallback, ...details };
}
