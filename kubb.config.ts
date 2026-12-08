import { readFileSync } from "node:fs";
import { adapterOas } from "@kubb/adapter-oas";
import { pluginZod } from "@kubb/plugin-zod";
import { defineConfig } from "kubb";

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };

function adaptSchema(value: Json): Json {
  if (Array.isArray(value)) return value.map(adaptSchema);
  if (value === null || typeof value !== "object") return value;
  const schema = Object.fromEntries(
    Object.entries(value).map(([key, child]) => [key, adaptSchema(child)]),
  );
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
  adapter: adapterOas({ integerType: "number" }),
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
      inferred: true,
      oneOfType: "xor",
      output: {
        path: "api-schemas.ts",
        mode: "file",
      },
    }),
  ],
});
