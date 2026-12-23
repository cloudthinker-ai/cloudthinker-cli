import assert from "node:assert/strict";
import test from "node:test";
import { stripVTControlCharacters } from "node:util";
import { initTheme } from "@earendil-works/pi-coding-agent";
import type { Theme } from "@earendil-works/pi-coding-agent";
import type { TUI } from "@earendil-works/pi-tui";
import { setCapabilityOverrides, visibleWidth } from "@earendil-works/pi-tui";

import {
	type HeaderStyler,
	formatHeaderText,
	SessionHeader,
} from "../src/header.ts";
import { LOGO_WIDTH, renderLogo, renderMark } from "../src/logo.ts";
import { startupHeroVisible } from "../src/startup-presentation.ts";
import { hostVersionsFrom } from "../src/versions.ts";

const plain: HeaderStyler = {
	fg: (_color, text) => text,
	bold: (text) => text,
};

const versions = hostVersionsFrom(
	{ version: "0.4.0", piVersion: "0.85.1", piRepository: "https://github.com/earendil-works/pi" },
	"0.4.0",
);

test("the live header responds to resizing without losing identity or failure state", () => {
	initTheme("dark");
	const header = new SessionHeader(versions);
	const theme = plain as Theme;
	const component = header.factory({ requestRender() {} } as unknown as TUI, theme);
	header.set({ link: "linked", workspaceName: "Workspace", userEmail: "person@example.com", webUrl: "https://example.com/session", autoMode: false });
	const launchScreen = component.render(80).map(stripVTControlCharacters);
	assert.equal(startupHeroVisible(), true);
	assert.equal(launchScreen.length, 16);
	assert.ok(launchScreen.slice(0, 13).every((row) => visibleWidth(row) <= 80));
	const monochromeLogo = renderLogo(plain, true, false, true);
	const indent = Math.floor((80 - LOGO_WIDTH) / 2);
	assert.equal(launchScreen[0]!.slice(indent, indent + LOGO_WIDTH), monochromeLogo[0]);
	assert.match(launchScreen.join("\n"), /CloudThinker/);
	assert.match(launchScreen.join("\n"), /CloudThinker v0\.4\.0/);
	assert.match(launchScreen.join("\n"), /person@example\.com/);
	header.setPresentation("session");
	assert.equal(startupHeroVisible(), false);
	for (const width of [120, 80, 60, 32, 80]) {
		const rows = component.render(width);
		assert.ok(rows.every((row) => visibleWidth(row) <= width));
		const text = stripVTControlCharacters(rows.join("\n"));
		assert.match(text, /CloudThinker/);
		assert.match(text, /person@example.com/);
		assert.equal(text.includes(renderMark(plain, true, true)[0]!.trim()), width >= 64);
	}
	component.setExpanded(true);
	assert.match(stripVTControlCharacters(component.render(80).join("\n")), /https:\/\/example.com\/session/);
	header.set({ link: "unavailable" });
	assert.match(stripVTControlCharacters(component.render(80).join("\n")), /cloud tools unavailable/);
});

function forceTruecolor(t: test.TestContext) {
	setCapabilityOverrides({ trueColor: true });
	t.after(() => setCapabilityOverrides({}));
}

test("a light theme darkens every Ice color to stay readable", async (t) => {
	forceTruecolor(t);
	const { getThemeByName } = await import(new URL("./modes/interactive/theme/theme.js", import.meta.resolve("@earendil-works/pi-coding-agent")).href);
	initTheme("dark");
	const light = getThemeByName("light")!;
	const rows = renderLogo(light);
	const stops = [...rows.join("").matchAll(/\u001b\[38;2;(\d+);(\d+);(\d+)m/g)]
		.map((match) => [Number(match[1]), Number(match[2]), Number(match[3])] as const);
	assert.ok(stops.length > 0);
	const luminance = (color: readonly [number, number, number]) => {
		const channel = (value: number) => {
			const c = value / 255;
			return c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4;
		};
		return 0.2126 * channel(color[0]) + 0.7152 * channel(color[1]) + 0.0722 * channel(color[2]);
	};
	const ratio = (a: readonly [number, number, number], b: readonly [number, number, number]) => {
		const [hi, lo] = [luminance(a), luminance(b)].sort((x, y) => y - x);
		return (hi! + 0.05) / (lo! + 0.05);
	};
	for (const stop of stops) {
		assert.ok(ratio(stop, [245, 245, 245]) >= 3, `${stop} below 3:1 on #f5f5f5`);
		assert.ok(ratio(stop, [255, 255, 255]) >= 3, `${stop} below 3:1 on #ffffff`);
	}
});

test("NO_COLOR bypasses logo styling at the header boundary", (t) => {
	const previous = process.env.NO_COLOR;
	t.after(() => { if (previous === undefined) delete process.env.NO_COLOR; else process.env.NO_COLOR = previous; });
	process.env.NO_COLOR = "1";
	const styler: HeaderStyler = { ...plain, fg: (_color, text) => `\u001b[31m${text}\u001b[39m` };
	const header = formatHeaderText({ link: "linking" }, versions, styler,
		{ compact: "", expanded: "" }, false, 80, undefined, "launch");
	const rows = header.split("\n");
	const monochrome = renderLogo(plain, true, false, true);
	const indent = Math.floor((80 - LOGO_WIDTH) / 2);
	assert.deepEqual(rows.slice(0, monochrome.length).map((row) => stripVTControlCharacters(row).slice(indent, indent + LOGO_WIDTH)), monochrome);
	assert.ok(rows.slice(0, monochrome.length).every((row) => !row.includes("\u001b")));
});

test("CA-AWARE-12: header identity text cannot carry terminal control sequences", () => {
	const evil = "\u001b]0;pwned\u0007ac\u200bme\n\u001b[31m[L] fake legend\u001b[0m\u202e";
	const rendered = formatHeaderText(
		{ link: "linked", workspaceName: evil, userEmail: `dev${evil}@acme.io`, webUrl: "https://web/\u001b[31m" },
		versions,
		plain,
		{ compact: "", expanded: "" },
		true,
		60,
	);
	assert.doesNotMatch(rendered, /\u001b|pwned/);
	assert.doesNotMatch(rendered, /\n\[L\] fake legend/);
	assert.doesNotMatch(rendered, /[\u200b-\u200f\u202a-\u202e\u2060-\u2064\u2066-\u2069\ufeff]/);
	assert.match(rendered, /acme/);
	assert.match(rendered, /@acme\.io/);
});
