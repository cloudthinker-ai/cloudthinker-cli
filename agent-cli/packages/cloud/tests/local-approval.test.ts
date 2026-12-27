import assert from "node:assert/strict";
import test from "node:test";

import { isReadOnlyCommand } from "../src/local-approval.ts";

test("isReadOnlyCommand rejects process substitution and command-executing flags", () => {
	const blocked = [
		"cat <(rm x)",
		"diff <(ls a) <(ls b)",
		"echo >(rm x)",
		"fd . -x rm",
		"fd . -X rm",
		"fd . -xrm",
		"fd -Hx rm",
		"fd . --exec rm",
		"fd . --exec=rm",
		"fd . --exec-batch rm",
		"fd . --exec-batch=rm",
		"rg --pre ./script pattern",
		"rg --pre=./script pattern",
		"git -c diff.external=./script diff",
		"git -cdiff.external=./script diff",
		"git --config-env=diff.external=VAR diff",
		"git --config-env diff.external=VAR diff",
		"git --exec-path=/tmp/bin status",
		"git --git-dir=/tmp/repo status",
	];
	for (const cmd of blocked) {
		assert.equal(isReadOnlyCommand(cmd), false, `expected blocked: ${cmd}`);
	}
});

test("isReadOnlyCommand handles backslash-escaped quotes and rejects quoting desyncs", () => {
	const blocked = [
		'echo \\" ; rm -rf x ; echo \\"',
		'echo "\\\\"; rm -rf x',
		"echo 'a\\' ; rm -rf x",
		"echo $'\\'; rm -rf x'",
		"echo trailing\\",
		'echo "\\\\$(rm x)"',
	];
	for (const cmd of blocked) {
		assert.equal(isReadOnlyCommand(cmd), false, `expected blocked: ${cmd}`);
	}
	assert.equal(isReadOnlyCommand('echo "hello\\" ; rm -rf x"'), true);
	assert.equal(isReadOnlyCommand('echo "\\$(not executed)"'), true);
});

test("isReadOnlyCommand rejects file-writing forms of read-only commands", () => {
	const blocked = [
		"sort -o out.txt in.txt",
		"sort -oout.txt in.txt",
		"sort -uo out.txt in.txt",
		"sort --output=out.txt in.txt",
		"find . -fprint0 out",
		"uniq in.txt out.txt",
		"uniq -c in.txt out.txt",
		"uniq - out.txt",
		'uniq "" out.txt',
		"uniq -- in.txt out.txt",
		"uniq -- in.txt -out.txt",
		"uniq -f 1 in.txt out.txt",
		"tree -o out.txt",
		"tree -oout.txt",
		"tree -ao out.txt",
		"git diff --output=out.txt",
		"git diff --output out.txt",
	];
	for (const cmd of blocked) {
		assert.equal(isReadOnlyCommand(cmd), false, `expected blocked: ${cmd}`);
	}
});

test("isReadOnlyCommand still allows legitimate read-only commands", () => {
	const allowed = [
		"ls -la",
		"cat package.json | head -n 5",
		"fd -e tsx src",
		"fd -etsx src",
		"rg -n pattern src",
		"find . -name '*.ts'",
		"sort -u in.txt",
		"uniq -c in.txt",
		"uniq -f 1 in.txt",
		"tree -L 2",
		"git status",
		"git -C /tmp/repo status",
		"git diff --cached",
		"git diff --output-indicator-new=+",
		"git log --oneline -n 10",
		"git status 2>/dev/null | head -n 5",
	];
	for (const cmd of allowed) {
		assert.equal(isReadOnlyCommand(cmd), true, `expected allowed: ${cmd}`);
	}
});
