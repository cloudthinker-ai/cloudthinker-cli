import assert from "node:assert/strict";
import test from "node:test";

import { readKittyImage } from "../src/ssh-paste.ts";

function makeUi() {
	let listener: ((data: string) => { consume?: boolean } | undefined) | undefined;
	return {
		addInputListener(fn: (data: string) => { consume?: boolean } | undefined) {
			listener = fn;
			return () => {
				if (listener === fn) listener = undefined;
			};
		},
		requestRender() {},
		emit(data: string) {
			return listener?.(data);
		},
	};
}

function kittyData(chunk: Buffer, mime = "image/png"): string {
	const encodedMime = Buffer.from(mime).toString("base64");
	const payload = chunk.toString("base64");
	return `\x1b]5522;type=read:status=DATA:mime=${encodedMime};${payload}\x1b\\`;
}

const KITTY_OK = "\x1b]5522;type=read:status=OK\x1b\\";
const KITTY_DONE = "\x1b]5522;type=read:status=DONE\x1b\\";
const KITTY_EPERM = "\x1b]5522;type=read:status=EPERM\x1b\\";

test("readKittyImage reassembles multi-chunk base64 payloads without truncating at padding", async () => {
	const ui = makeUi();
	const chunk1 = Buffer.alloc(4096, 0xab);
	const chunk2 = Buffer.alloc(4096, 0xcd);
	const chunk3 = Buffer.from("tail-bytes-12345");
	const expected = Buffer.concat([chunk1, chunk2, chunk3]);

	assert.ok(chunk1.toString("base64").endsWith("=="));
	assert.ok(chunk2.toString("base64").endsWith("=="));

	const pending = readKittyImage(ui, () => {}, 5_000);
	ui.emit(KITTY_OK);
	ui.emit(kittyData(chunk1));
	ui.emit(kittyData(chunk2));
	ui.emit(kittyData(chunk3));
	ui.emit(KITTY_DONE);

	const result = await pending;
	assert.equal(result.kind, "image");
	if (result.kind === "image") {
		assert.equal(result.bytes.length, expected.length);
		assert.deepEqual(result.bytes, expected);
	}
});

test("readKittyImage returns empty on DONE with no data and refused on EPERM", async () => {
	const emptyUi = makeUi();
	const emptyPending = readKittyImage(emptyUi, () => {}, 5_000);
	emptyUi.emit(KITTY_OK);
	emptyUi.emit(KITTY_DONE);
	assert.deepEqual(await emptyPending, { kind: "empty" });

	const refusedUi = makeUi();
	const refusedPending = readKittyImage(refusedUi, () => {}, 5_000);
	refusedUi.emit(KITTY_EPERM);
	assert.deepEqual(await refusedPending, { kind: "refused" });
});
