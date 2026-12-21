import { constants } from "node:fs";
import { access, readFile, writeFile } from "node:fs/promises";
import {
	createEditToolDefinition,
	createReadToolDefinition,
	detectSupportedImageMimeTypeFromFile,
	type ExtensionAPI,
	getAgentDir,
	SettingsManager,
} from "@earendil-works/pi-coding-agent";

function utf16Encoding(bytes: Uint8Array): "utf-16le" | "utf-16be" | undefined {
	if (bytes[0] === 0xff && bytes[1] === 0xfe) return "utf-16le";
	if (bytes[0] === 0xfe && bytes[1] === 0xff) return "utf-16be";
	return undefined;
}

export async function readAsUtf8(path: string): Promise<Buffer> {
	const bytes = await readFile(path);
	const encoding = utf16Encoding(bytes);
	return encoding ? Buffer.from(new TextDecoder(encoding, { ignoreBOM: true }).decode(bytes), "utf-8") : bytes;
}

export async function writeKeepingEncoding(path: string, content: string): Promise<void> {
	const encoding = utf16Encoding(await readFile(path));
	if (!encoding) return writeFile(path, content, "utf-8");
	const bytes = Buffer.from(content, "utf16le");
	return writeFile(path, encoding === "utf-16be" ? bytes.swap16() : bytes);
}

export function registerUtf16Files(pi: Pick<ExtensionAPI, "registerTool">, platform: NodeJS.Platform = process.platform): void {
	if (platform !== "win32") return;
	const cwd = process.cwd();
	pi.registerTool(createReadToolDefinition(cwd, {
		autoResizeImages: SettingsManager.create(cwd, getAgentDir()).getImageAutoResize(),
		operations: {
			readFile: readAsUtf8,
			access: (path) => access(path, constants.R_OK),
			detectImageMimeType: detectSupportedImageMimeTypeFromFile,
		},
	}));
	pi.registerTool(createEditToolDefinition(cwd, {
		operations: {
			readFile: readAsUtf8,
			writeFile: writeKeepingEncoding,
			access: (path) => access(path, constants.R_OK | constants.W_OK),
		},
	}));
}
