import assert from "node:assert/strict";
import { test } from "node:test";
import markdownIt from "markdown-it";
import { lint } from "markdownlint/sync";
import jsonExamplesRule from "./lint-json-examples.js";

function lintMarkdown(markdown: string) {
  return (
    lint({
      strings: { example: markdown },
      config: { default: false, "rua-json-examples": true },
      customRules: [jsonExamplesRule],
      markdownItFactory: () => markdownIt({ html: true }),
    })["example"] ?? []
  );
}

test("accepts valid JSON and valid robot tool arguments", () => {
  const results = lintMarkdown(
    '# Example\n\n```json\n{"hello": "world"}\n```\n\n```json tool=observe_robot\n{}\n```\n',
  );
  assert.deepEqual(results, []);
});

test("reports malformed JSON at the opening fence", () => {
  const results = lintMarkdown('# Example\n\n```json\n{"broken":}\n```\n');
  assert.equal(results.length, 1);
  assert.equal(results[0]?.lineNumber, 3);
  assert.match(results[0]?.errorDetail ?? "", /SyntaxError/);
});

test("reports unknown robot tools at the opening fence", () => {
  const results = lintMarkdown(
    "# Example\n\n```json tool=unknown_tool\n{}\n```\n",
  );
  assert.equal(results.length, 1);
  assert.equal(results[0]?.lineNumber, 3);
  assert.match(
    results[0]?.errorDetail ?? "",
    /Unknown robot tool "unknown_tool"/,
  );
});

test("reports invalid arguments against the named tool schema", () => {
  const results = lintMarkdown(
    '# Example\n\n```json tool=observe_robot\n{"source": "invalid"}\n```\n',
  );
  assert.equal(results.length, 1);
  assert.equal(results[0]?.lineNumber, 3);
  assert.match(results[0]?.errorDetail ?? "", /observe_robot/);
});
