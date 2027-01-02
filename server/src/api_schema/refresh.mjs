// Refresh manage openapi's client DTOs after a Workspace wire contract change.
// Run with node server/src/api_schema/refresh.mjs after installing web dependencies.
import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import { writeFileSync } from "node:fs";

const web = new URL("../../../web/", import.meta.url);
const ts = createRequire(new URL("package.json", web))("typescript");
const files = ["src/api/types.ts", "src/plan-connection-api.ts"].map((name) =>
  fileURLToPath(new URL(name, web)),
);
const program = ts.createProgram(files, {
  strict: true,
  noEmit: true,
  target: ts.ScriptTarget.ESNext,
});
const checker = program.getTypeChecker();
const definitions = new Map();
for (const name of files) {
  const source = program.getSourceFile(name);
  for (const decl of source.statements) {
    if (ts.isTypeAliasDeclaration(decl))
      definitions.set(decl.name.text, decl.type);
  }
}
const properties = (type) => {
  const props = {},
    required = [];
  for (const symbol of checker.getPropertiesOfType(type)) {
    const name = symbol.getName();
    const node = symbol.valueDeclaration ?? symbol.declarations?.[0];
    if (!node?.type) throw Error("Missing property type for " + name);
    props[name] = schema(node.type);
    if (!(symbol.flags & ts.SymbolFlags.Optional)) required.push(name);
  }
  return {
    type: "object",
    properties: props,
    ...(required.length ? { required } : {}),
  };
};
const schema = (node) => {
  const K = ts.SyntaxKind;
  switch (node.kind) {
    case K.BooleanKeyword:
      return { type: "boolean" };
    case K.StringKeyword:
      return { type: "string" };
    case K.NumberKeyword:
      return { type: "number" };
    case K.NeverKeyword:
      return false;
    case K.ParenthesizedType:
      return schema(node.type);
    case K.ArrayType:
      return { type: "array", items: schema(node.elementType) };
    case K.LiteralType:
      return { const: JSON.parse(node.literal.getText()) };
    case K.UnionType:
      return { anyOf: node.types.map(schema) };
    case K.IntersectionType:
      return { allOf: node.types.map(schema) };
    case K.TypeLiteral:
      return properties(checker.getTypeFromTypeNode(node));
    case K.TypeReference: {
      const name = node.typeName.getText();
      if (name === "Record")
        return {
          type: "object",
          additionalProperties: schema(node.typeArguments[1]),
        };
      if (name === "Json") return {};
      if (definitions.has(name))
        return { $ref: "#/components/schemas/" + name };
      if (["Partial", "Omit", "Pick"].includes(name))
        return properties(checker.getTypeFromTypeNode(node));
      if (name === "Exclude") {
        const parts = checker.getTypeFromTypeNode(node).types;
        if (parts?.every((t) => t.isStringLiteral()))
          return { enum: parts.map((t) => t.value) };
      }
    }
  }
  throw Error("Unhandled type " + node.getText());
};
const rows = [];
for (const [name, node] of definitions) {
  if (name === "Json") continue;
  const item = name === "JsonObject" ? { type: "object" } : schema(node);
  rows.push("  " + JSON.stringify(name) + ": " + JSON.stringify(item));
}
writeFileSync(
  new URL("models.json", import.meta.url),
  "{\n" + rows.join(",\n") + "\n}\n",
);
