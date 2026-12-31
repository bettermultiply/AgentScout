/**
 * Pi workspace extension exposing τ²-Bench Airline & Retail tools as real host tools.
 *
 * Registered tools live outside `filesystemToolSelection.tools`, so AScout's Pi driver
 * natively supports both:
 *   1. Speculative `effect: simulate` routing through `tau2_eec_adapter.py`, and
 *   2. Authority execution & EEC commit `replayEffect` against `tau2_server.py`.
 *
 * Also hides Pi's built-in coding tools (`read`, `bash`, `edit`, `write`, ...) via
 * `pi.setActiveTools(...)` and replaces the default coding system prompt with the
 * official τ²-Bench customer-service prompt + domain `policy.md`.
 */
import { existsSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

export interface Tau2ToolSpec {
	name: string;
	mutating?: boolean;
	description: string;
	parameters: Record<string, unknown>;
}

export interface Tau2Manifest {
	serverUrl?: string;
	domain?: string;
	tools?: Tau2ToolSpec[];
	systemPromptFile?: string;
}

export interface PiToolResult {
	content: Array<{ type: "text"; text: string }>;
	details?: Record<string, unknown>;
	isError?: boolean;
}

export interface PiExtensionApi {
	registerTool(tool: {
		name: string;
		label: string;
		description: string;
		promptSnippet?: string;
		parameters: Record<string, unknown>;
		execute(
			toolCallId: string,
			params: Record<string, unknown>,
			signal?: AbortSignal,
		): Promise<PiToolResult>;
	}): void;
	setActiveTools(toolNames: string[]): void;
	on(event: string, handler: (...args: unknown[]) => unknown): void;
}

const THIS_DIR = dirname(fileURLToPath(import.meta.url));
const MANIFEST_PATH = join(THIS_DIR, "tau2-tools-manifest.json");
const DEFAULT_SYSTEM_PROMPT_PATH = join(THIS_DIR, "tau2-system-prompt.md");

function loadManifest(): Tau2Manifest {
	if (!existsSync(MANIFEST_PATH)) {
		return {};
	}
	try {
		const raw = JSON.parse(readFileSync(MANIFEST_PATH, "utf8"));
		return raw && typeof raw === "object" ? (raw as Tau2Manifest) : {};
	} catch {
		return {};
	}
}

function resolveServerUrl(manifest: Tau2Manifest): string {
	const raw = process.env.TAU2_SERVER_URL || manifest.serverUrl || "";
	return raw.replace(/\/+$/, "");
}

function loadSystemPrompt(manifest: Tau2Manifest): string | undefined {
	const path =
		process.env.TAU2_SYSTEM_PROMPT_FILE ||
		manifest.systemPromptFile ||
		(existsSync(DEFAULT_SYSTEM_PROMPT_PATH) ? DEFAULT_SYSTEM_PROMPT_PATH : undefined);
	if (!path || !existsSync(path)) {
		return undefined;
	}
	const text = readFileSync(path, "utf8").trim();
	return text || undefined;
}

function formatToolText(value: unknown): string {
	return typeof value === "string" ? value : JSON.stringify(value);
}

export async function invokeTau2Tool(
	serverUrl: string,
	toolName: string,
	params: Record<string, unknown>,
	signal?: AbortSignal,
): Promise<PiToolResult> {
	if (!serverUrl) {
		throw new Error("TAU2_SERVER_URL is not configured for tau2-tools extension");
	}
	const response = await fetch(`${serverUrl}/tools/${encodeURIComponent(toolName)}`, {
		method: "POST",
		headers: { "Content-Type": "application/json" },
		body: JSON.stringify(params ?? {}),
		signal,
	});
	const bodyText = await response.text();
	let payload: Record<string, unknown>;
	try {
		payload = JSON.parse(bodyText) as Record<string, unknown>;
	} catch {
		throw new Error(`Invalid JSON from tau2 server (${response.status}): ${bodyText.slice(0, 200)}`);
	}
	if (payload.ok === true) {
		return {
			content: [{ type: "text", text: formatToolText(payload.result) }],
			details: {
				tool: toolName,
				mutating: Boolean(payload.mutating),
				latency_ms: payload.latency_ms,
				value: payload.result,
			},
			isError: false,
		};
	}
	const errorMessage = typeof payload.error === "string" ? payload.error : `HTTP ${response.status}`;
	return {
		content: [{ type: "text", text: `Error: ${errorMessage}` }],
		details: {
			tool: toolName,
			mutating: Boolean(payload.mutating),
			error: errorMessage,
		},
		isError: true,
	};
}

export default function tau2ToolsExtension(pi: PiExtensionApi): void {
	const manifest = loadManifest();
	const serverUrl = resolveServerUrl(manifest);
	const systemPrompt = loadSystemPrompt(manifest);
	const registered = new Set<string>();

	const registerSpec = (spec: Tau2ToolSpec): void => {
		if (!spec?.name || registered.has(spec.name)) {
			return;
		}
		registered.add(spec.name);
		pi.registerTool({
			name: spec.name,
			label: spec.name,
			description: spec.description,
			promptSnippet: spec.description,
			parameters: spec.parameters ?? { type: "object", properties: {}, required: [] },
			async execute(_toolCallId, params, signal) {
				return invokeTau2Tool(serverUrl, spec.name, params ?? {}, signal);
			},
		});
	};

	const activateDomainToolsOnly = (): void => {
		if (registered.size > 0) {
			pi.setActiveTools(Array.from(registered));
		}
	};

	// Register synchronously from manifest when available so candidate branches
	// see the complete domain toolset before `session_start`.
	for (const spec of manifest.tools ?? []) {
		registerSpec(spec);
	}

	pi.on("session_start", async () => {
		if (registered.size === 0 && serverUrl) {
			const response = await fetch(`${serverUrl}/tools`);
			if (!response.ok) {
				throw new Error(`Failed to fetch τ²-Bench tools from ${serverUrl}/tools (HTTP ${response.status})`);
			}
			const data = (await response.json()) as { tools?: Tau2ToolSpec[] };
			for (const spec of data.tools ?? []) {
				registerSpec(spec);
			}
		}
		activateDomainToolsOnly();
	});

	pi.on("before_agent_start", () => {
		activateDomainToolsOnly();
		if (systemPrompt) {
			return { systemPrompt };
		}
		return undefined;
	});
}
