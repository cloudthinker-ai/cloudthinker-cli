import assert from "node:assert/strict";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { readAsUtf8, registerUtf16Files, writeKeepingEncoding } from "../src/utf16.ts";

const bigEndian = (text: string) => Buffer.from(text, "utf16le").swap16();
const littleEndian = (text: string) => Buffer.from(text, "utf16le");
const utf8 = (text: string) => Buffer.from(text, "utf-8");

function registeredTools(platform: NodeJS.Platform): string[] {
	const names: string[] = [];
	registerUtf16Files({ registerTool: (tool: { name: string }) => { names.push(tool.name); } }, platform);
	return names;
}

test("UTF-16 and UTF-8 files read as text and keep their encoding when written", async () => {
	const root = await mkdtemp(join(tmpdir(), "ct-utf16-"));
	const file = join(root, "log.txt");
	try {
		for (const [encode, mark] of [[littleEndian, "\ufeff"], [bigEndian, "\ufeff"], [utf8, ""]] as const) {
			await writeFile(file, encode(`${mark}dự án\r\nstate=old\r\n`));
			const text = (await readAsUtf8(file)).toString("utf-8");
			assert.equal(text, `${mark}dự án\r\nstate=old\r\n`);
			await writeKeepingEncoding(file, text.replace("state=old", "state=new"));
			assert.deepEqual(await readFile(file), encode(`${mark}dự án\r\nstate=new\r\n`));
		}
	} finally {
		await rm(root, { recursive: true, force: true });
	}
});

test("only Windows replaces the built-in read and edit tools", () => {
	assert.deepEqual(registeredTools("win32"), ["read", "edit"]);
	assert.deepEqual(registeredTools("linux"), []);
});
