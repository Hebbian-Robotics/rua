// CONSTRAINT: json-schema-to-zod does not follow references. Recursive schemas
// have no finite inline form, so only their recursive edge becomes `{}`.

import { readFileSync } from "node:fs";

type Json = null | boolean | number | string | Json[] | { [key: string]: Json };
type JsonObject = { [key: string]: Json };

const schemaPath = process.argv[2];
if (!schemaPath)
  throw new Error("usage: inline-schema-refs.ts <schema.json>");
const root = JSON.parse(readFileSync(schemaPath, "utf8")) as JsonObject;
// CONSTRAINT: A JSON Schema keeps its definitions in `$defs`; an OpenAPI document in
// `components.schemas`, and then the output is an object with one property per
// component so the generated zod object has a `shape.<Component>` for each.
const openApiSchemas = (root.components as JsonObject | undefined)?.schemas as
  | JsonObject
  | undefined;
const definitions = (openApiSchemas ?? root.$defs ?? {}) as JsonObject;

function inline(node: Json, referencesInProgress: readonly string[]): Json {
  if (Array.isArray(node)) {
    return node.map((item) => inline(item, referencesInProgress));
  }
  if (node === null || typeof node !== "object") return node;
  const reference = node.$ref;
  if (typeof reference === "string") {
    const name = reference.replace(/^#\/(\$defs|components\/schemas)\//, "");
    if (referencesInProgress.includes(name)) return {};
    const definition = definitions[name];
    if (definition === undefined) throw new Error(`No definition ${name}`);
    const { $ref: _reference, ...siblings } = node;
    // WHY: A tagged newtype variant is the definition plus the tag beside it: the
    // properties and required lists add up rather than replace each other.
    const inlined = inline(definition, [
      ...referencesInProgress,
      name,
    ]) as JsonObject;
    const beside = inline(siblings, referencesInProgress) as JsonObject;
    return {
      ...inlined,
      ...beside,
      ...(inlined.properties || beside.properties
        ? {
            properties: {
              ...(inlined.properties as JsonObject | undefined),
              ...(beside.properties as JsonObject | undefined),
            },
          }
        : {}),
      ...(inlined.required || beside.required
        ? {
            required: [
              ...new Set([
                ...((inlined.required as Json[] | undefined) ?? []),
                ...((beside.required as Json[] | undefined) ?? []),
              ]),
            ],
          }
        : {}),
    };
  }
  return Object.fromEntries(
    Object.entries(node)
      .map(([key, value]) => [
        // CONSTRAINT: json-schema-to-zod types `oneOf` as `any`, and `anyOf` as a union.
        // The variants of a tagged enum exclude each other, so the two agree.
        key === "oneOf" ? "anyOf" : key,
        inline(value, referencesInProgress),
      ]),
  );
}

// WHY: Batch components are already expanded inside the client and server messages.
// Omitting their duplicate top-level forms keeps the generated schema manageable.
const outputNames = openApiSchemas
  ? Object.keys(openApiSchemas).filter((name) => !name.startsWith("Batch"))
  : [];

const { $defs: _definitions, ...rest } = root;
const schema = openApiSchemas
  ? {
      type: "object",
      properties: Object.fromEntries(
        outputNames.map((name) => [name, { $ref: `#/components/schemas/${name}` }]),
      ),
      required: outputNames,
    }
  : rest;
const inlined = inline(schema, []);
process.stdout.write(`${JSON.stringify(inlined, null, 2)}\n`);
