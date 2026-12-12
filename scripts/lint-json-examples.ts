import { Ajv2020 } from "ajv/dist/2020.js";
import type { Rule } from "markdownlint";
import robotTools from "../schemas/robot-tools.json" with { type: "json" };

// WHY: The catalog uses anyOf for nullable numbers with bounds on the parent schema.
const validator = new Ajv2020({ strictTypes: false });
const toolValidators = new Map(
  robotTools.map(({ name, parameters }) => [
    name,
    validator.compile(parameters),
  ]),
);

export default {
  names: ["rua-json-examples"],
  description: "JSON examples must parse and match the specified robot tool",
  tags: ["code"],
  parser: "markdownit",
  function({ parsers }, report) {
    for (const token of parsers.markdownit.tokens) {
      if (token.type !== "fence") continue;
      const [language, ...attributes] = token.info.trim().split(/\s+/);
      if (language !== "json") continue;
      const { lineNumber } = token;
      let example: unknown;
      try {
        example = JSON.parse(token.content);
      } catch (error) {
        report({ lineNumber, detail: String(error) });
        continue;
      }
      const attribute = attributes.find((value) => value.startsWith("tool="));
      if (!attribute) continue;
      const toolName = attribute.slice("tool=".length);
      const validate = toolValidators.get(toolName);
      if (!validate) {
        report({ lineNumber, detail: `Unknown robot tool "${toolName}"` });
      } else if (!validate(example)) {
        report({
          lineNumber,
          detail: validator.errorsText(validate.errors, { dataVar: toolName }),
        });
      }
    }
  },
} satisfies Rule;
