import { adapterOas } from "@kubb/adapter-oas";
import { pluginTs } from "@kubb/plugin-ts";
import { pluginZod } from "@kubb/plugin-zod";
import { defineConfig } from "kubb";

export default defineConfig({
  input: "schemas/openapi.json",
  adapter: adapterOas({ integerType: "number" }),
  output: { path: "typescript-client/src/generated" },
  plugins: [
    pluginTs({
      include: [{ type: "schemaName", pattern: /^(Event|Frame)$/ }],
      enum: { type: "inlineLiteral" },
      output: { path: "api-wire-types.ts", mode: "file" },
    }),
    pluginZod({
      exclude: [{ type: "operationId", pattern: /.*/ }],
      inferred: true,
      meta: { description: "schema" },
      oneOfType: "xor",
      output: {
        path: "api-schemas.ts",
        mode: "file",
      },
    }),
  ],
});
