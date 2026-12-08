import { adapterOas } from "@kubb/adapter-oas";
import { pluginZod } from "@kubb/plugin-zod";
import { defineConfig } from "kubb";

export default defineConfig({
  input: "schemas/openapi.json",
  adapter: adapterOas({ integerType: "number" }),
  output: { path: "typescript-client/src/generated" },
  plugins: [
    pluginZod({
      exclude: [{ type: "operationId", pattern: /.*/ }],
      inferred: true,
      oneOfType: "xor",
      output: {
        path: "api-schemas.ts",
        mode: "file",
      },
    }),
  ],
});
