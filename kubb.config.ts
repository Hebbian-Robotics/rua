import { readFileSync } from "node:fs";
import { pluginZod, resolverZod } from "@kubb/plugin-zod";
import { defineConfig } from "kubb";

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

function adaptSchema(value: Json): Json {
  if (Array.isArray(value)) return value.map(adaptSchema);
  if (value === null || typeof value !== "object") return value;
  const schema = Object.fromEntries(
    Object.entries(value).map(([key, child]) => [key, adaptSchema(child)]),
  );
  // WHY: Preserve JSON numbers and the integer bounds specified by the contract.
  if (
    schema["format"] === "int64" ||
    schema["format"] === "uint" ||
    schema["format"] === "uint8" ||
    schema["format"] === "uint32" ||
    schema["format"] === "uint64"
  ) {
    delete schema["format"];
  }
  // CONSTRAINT: Kubb handles tagged references via allOf and otherwise drops sibling fields.
  if (typeof schema["$ref"] === "string" && schema["properties"]) {
    const { $ref, ...constraints } = schema;
    return { allOf: [{ $ref }, constraints] };
  }
  return schema;
}

const document = JSON.parse(readFileSync("schemas/openapi.json", "utf8")) as {
  openapi: string;
  info: Record<string, string>;
  components: { schemas: Record<string, Json> };
};
const entries = Object.entries(document.components.schemas);

export default defineConfig({
  input: {
    ...document,
    paths: {},
    components: {
      schemas: Object.fromEntries(entries.map(([name, schema]) => [name, adaptSchema(schema)])),
    },
  },
  output: { path: "typescript-client/src/generated" },
  plugins: [
    pluginZod({
      oneOfType: "xor",
      output: {
        path: "api-schemas.ts",
        mode: "file",
        footer: [
          "export const apiSchemas = z.object({",
          ...entries
            .filter(([name]) => !name.startsWith("Batch"))
            .map(([name]) => `  ${JSON.stringify(name)}: ${resolverZod.name(name)},`),
          "});",
          "export type ApiSchemas = z.output<typeof apiSchemas>;",
        ].join("\n"),
      },
    }),
  ],
});
