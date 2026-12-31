#!/usr/bin/env node
// Rewrites every `function` of the repository's own TypeScript and JavaScript as
// an arrow function, and formats what it changed. A second run changes nothing.
//
//   node scripts/arrow_functions_codemod.mjs [--check] [path ...]
//
// Without a path it takes the whole repository. `--check` writes nothing and
// exits with 1 when a file would change. Generated and vendored files stay as
// they are.
//
// A `function` is hoisted and a `const` is not. So, while they are still
// declarations and may stand anywhere, functions that can run before the line
// that declares them move up first; only then does each become a `const`.
import { execFileSync } from "node:child_process";
import { readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const fromWeb = createRequire(join(root, "web/package.json"));
const ts = fromWeb("typescript");
const prettier = fromWeb("prettier");

const SOURCE = /\.[cm]?[jt]sx?$/;
const LEFT_ALONE =
  /(^|\/)(generated|node_modules|dist|vendor|test-results|playwright-report)\/|\.d\.ts$/;

const parse = (file, text) => {
  const options = {
    allowJs: true,
    jsx: ts.JsxEmit.Preserve,
    noLib: true,
    noResolve: true,
    target: ts.ScriptTarget.ESNext,
  };
  const source = ts.createSourceFile(
    file,
    text,
    { languageVersion: options.target },
    true,
  );
  if (source.parseDiagnostics.length > 0)
    throw new Error(
      `${file}: ${ts.flattenDiagnosticMessageText(source.parseDiagnostics[0].messageText, " ")}`,
    );
  const host = {
    ...ts.createCompilerHost(options),
    getSourceFile: (name) => (name === file ? source : undefined),
    fileExists: (name) => name === file,
  };
  const checker = ts.createProgram([file], options, host).getTypeChecker();
  return { file, text, source, checker };
};

const walk = (node, visit) => {
  if (visit(node) === false) return;
  ts.forEachChild(node, (child) => walk(child, visit));
};
const refuse = ({ file, source }, node, why) => {
  const { line } = source.getLineAndCharacterOfPosition(node.getStart(source));
  throw new Error(`${file}:${line + 1}: ${why}; rewrite this one by hand`);
};
const applyEdits = (text, edits) =>
  edits
    .map((edit, order) => ({ ...edit, order }))
    .sort((a, b) => b.start - a.start || b.order - a.order)
    .reduce(
      (done, { start, end = start, with: replacement }) =>
        done.slice(0, start) + replacement + done.slice(end),
      text,
    );

const isImplementation = (node) =>
  ts.isFunctionDeclaration(node) && !!node.body;
const isFunctionValue = (node) =>
  ts.isArrowFunction(node) || ts.isFunctionExpression(node);
const has = (node, kind) =>
  !!node.modifiers?.some((modifier) => modifier.kind === kind);
/** A node with a `this` and `arguments` of its own. */
const bindsThis = (node) =>
  ts.isClassLike(node) ||
  (ts.isFunctionLike(node) && !ts.isArrowFunction(node));

const declarationOf = ({ checker }, name) =>
  (ts.isShorthandPropertyAssignment(name.parent) && name.parent.name === name
    ? checker.getShorthandAssignmentValueSymbol(name.parent)
    : checker.getSymbolAtLocation(name)
  )?.declarations?.find(
    (node) => isImplementation(node) || ts.isVariableDeclaration(node),
  );

/** The function a `const name = () => {}` holds: it runs when `name` is used. */
const heldFunction = (node) => {
  if (!ts.isVariableDeclaration(node) || !node.initializer) return undefined;
  const value = ts.skipOuterExpressions(node.initializer);
  return isFunctionValue(value) ? value : undefined;
};

/**
 * Every function declaration that may run, or be read, when `statement` runs.
 * Errs on the side of too many: a callback counts as called at once.
 */
const reachedFrom = (parsed, statement) => {
  const reached = new Set();
  const seen = new Set();
  const visit = (node) => {
    if (
      ts.isTypeNode(node) ||
      ts.isInterfaceDeclaration(node) ||
      ts.isTypeAliasDeclaration(node) ||
      ts.isImportDeclaration(node) ||
      ts.isExportDeclaration(node) ||
      ts.isFunctionDeclaration(node) ||
      heldFunction(node)
    )
      return false;
    if (!ts.isIdentifier(node)) return true;
    const declaration = declarationOf(parsed, node);
    if (!declaration || seen.has(declaration)) return true;
    seen.add(declaration);
    if (isImplementation(declaration)) reached.add(declaration);
    const body = isImplementation(declaration)
      ? declaration
      : heldFunction(declaration);
    if (body) ts.forEachChild(body, (child) => walk(child, visit));
    return true;
  };
  walk(statement, visit);
  return reached;
};

/** Where a statement begins, with the comments that stand right on top of it. */
const attachedStart = ({ text, source }, statement) => {
  let start = statement.getStart(source);
  const comments = ts.getLeadingCommentRanges(text, statement.pos) ?? [];
  for (const { pos, end } of comments.toReversed()) {
    if (text.slice(end, start).split("\n").length > 2) break;
    start = pos;
  }
  return start;
};
const overloadsOf = (declaration) => {
  const { statements } = declaration.parent;
  const overloads = [];
  for (
    let index = statements.indexOf(declaration) - 1;
    index >= 0;
    index -= 1
  ) {
    const before = statements[index];
    if (
      !ts.isFunctionDeclaration(before) ||
      before.body ||
      before.name?.text !== declaration.name?.text
    )
      break;
    overloads.unshift(before);
  }
  return overloads;
};

/** Moves the functions that one statement needs, and that follow it, above it. */
const moveOnce = (parsed) => {
  const { text, source } = parsed;
  let moved;
  walk(source, (node) => {
    if (moved) return false;
    const declared = node.statements?.filter(isImplementation) ?? [];
    if (declared.length === 0) return true;
    for (const statement of node.statements) {
      if (ts.isFunctionDeclaration(statement)) continue;
      const reached = reachedFrom(parsed, statement);
      const late = declared.filter(
        (each) => each.pos > statement.pos && reached.has(each),
      );
      if (late.length === 0) continue;
      const cuts = late.map((each) => {
        const start = attachedStart(parsed, overloadsOf(each)[0] ?? each);
        const trailing = ts.getTrailingCommentRanges(text, each.end);
        return { start, end: trailing?.at(-1).end ?? each.end };
      });
      const above = cuts.map(
        ({ start, end }) => `${text.slice(start, end)}\n\n`,
      );
      moved = applyEdits(text, [
        { start: attachedStart(parsed, statement), with: above.join("") },
        ...cuts.map((cut) => ({ ...cut, with: "" })),
      ]);
      return false;
    }
    return true;
  });
  return moved;
};

const ownThis = (node) => {
  const found = [];
  const visit = (child) => {
    if (bindsThis(child)) return false;
    if (
      child.kind === ts.SyntaxKind.ThisKeyword ||
      ts.isMetaProperty(child) ||
      (ts.isIdentifier(child) &&
        child.text === "arguments" &&
        !ts.isPropertyAccessExpression(child.parent) &&
        !ts.isPropertyAssignment(child.parent) &&
        !ts.isJsxAttribute(child.parent) &&
        !ts.isBindingElement(child.parent))
    )
      found.push(child);
    return true;
  };
  ts.forEachChild(node, (child) => walk(child, visit));
  return found;
};
const mentions = (node, name) => {
  let count = 0;
  walk(node, (child) => {
    if (ts.isIdentifier(child) && child.text === name) count += 1;
  });
  return count;
};

/**
 * d3 hands the element to `selection.each` as `this`, and also as the entry at
 * `index` of `nodes`; an arrow function can only read the latter.
 */
const readElement = (parsed, node, uses) => {
  const { source } = parsed;
  const call = node.parent;
  if (
    !ts.isCallExpression(call) ||
    !ts.isPropertyAccessExpression(call.expression) ||
    call.expression.name.text !== "each" ||
    node.parameters.length !== 1 ||
    uses.some(({ kind }) => kind !== ts.SyntaxKind.ThisKeyword) ||
    ["index", "nodes", "element"].some((name) =>
      node.body.statements.some(
        (statement) =>
          ts.isVariableStatement(statement) && mentions(statement, name) > 0,
      ),
    )
  )
    refuse(parsed, node, "an arrow function has no `this` of its own");
  return [
    { start: node.parameters[0].end, with: ", index, nodes" },
    {
      start: node.body.getStart(source) + 1,
      with: "\nconst element = nodes[index];",
    },
    ...uses.map((use) => ({
      start: use.getStart(source),
      end: use.end,
      with: "element",
    })),
  ];
};

/** A function that calls itself needs a name: declares it just before its use. */
const declareBefore = (parsed, node) => {
  const { text, source } = parsed;
  let statement = node.parent;
  while (!statement.parent.statements) {
    if (ts.isFunctionLike(statement))
      refuse(parsed, node, "a function that names itself is out of reach");
    statement = statement.parent;
  }
  const name = node.name.text;
  if (mentions(statement.parent, name) > mentions(node, name))
    refuse(parsed, node, `another \`${name}\` is in scope`);
  const start = node.getStart(source);
  let declared = text.slice(start, node.end);
  // Away from the call, nothing tells the type of a parameter any more.
  const untyped = node.parameters.filter(({ type }) => !type);
  if (/\.[cm]?tsx?$/.test(parsed.file) && untyped.length > 0) {
    const callee = ts.isCallExpression(node.parent)
      ? node.parent.expression.getText(source)
      : "";
    if (!/^(window\.)?requestAnimationFrame$/.test(callee))
      refuse(parsed, node, "its parameters need types");
    const at = untyped[0].end - start;
    declared = `${declared.slice(0, at)}: number${declared.slice(at)}`;
  }
  return [
    { start: attachedStart(parsed, statement), with: `${declared}\n` },
    { start, end: node.end, with: name },
  ];
};

/** Frees one function of what an arrow function lacks: `this` and its name. */
const prepareOnce = (parsed) => {
  let edits;
  walk(parsed.source, (node) => {
    if (edits) return false;
    if (ts.isNewExpression(node) && ts.isIdentifier(node.expression)) {
      const target = declarationOf(parsed, node.expression);
      if (target && (isImplementation(target) || heldFunction(target)))
        refuse(parsed, node, "an arrow function is no constructor");
    }
    if (
      node.asteriskToken ||
      !(isImplementation(node) || ts.isFunctionExpression(node))
    )
      return true;
    const uses = ownThis(node);
    if (uses.length > 0) edits = readElement(parsed, node, uses);
    else if (
      ts.isFunctionExpression(node) &&
      node.name &&
      mentions(node.body, node.name.text) > 0
    )
      edits = declareBefore(parsed, node);
    return !edits;
  });
  return edits && applyEdits(parsed.text, edits);
};

const NEEDS_PARENTHESES = [
  ts.isBinaryExpression,
  ts.isAsExpression,
  ts.isSatisfiesExpression,
  ts.isPropertyAccessExpression,
  ts.isElementAccessExpression,
];

const convert = (parsed) => {
  const { file, text, source } = parsed;
  const edits = [];
  const signatureStart = (node) =>
    node.typeParameters
      ? text.lastIndexOf("<", node.typeParameters.pos)
      : node
          .getChildren(source)
          .find(({ kind }) => kind === ts.SyntaxKind.OpenParenToken).pos;
  const signatureEnd = (node) =>
    node.type?.end ??
    node
      .getChildren(source)
      .find(({ kind }) => kind === ts.SyntaxKind.CloseParenToken).end;
  /** The type of the `const`, for what TypeScript cannot infer from a value. */
  const annotationOf = (node) => {
    const overloads = overloadsOf(node);
    const signature = (each, arrow) => {
      const [start, end] = [signatureStart(each), signatureEnd(each)];
      if (!each.type) return text.slice(start, end);
      const parameters = text.slice(start, each.type.pos).replace(/:\s*$/, "");
      return `${parameters}${arrow}${text.slice(each.type.pos, end)}`;
    };
    if (overloads.length > 0)
      return `: { ${overloads.map((each) => `${signature(each, ":")};`).join(" ")} }`;
    // A call narrows what follows it only when its target has a written type.
    const narrows =
      node.type?.kind === ts.SyntaxKind.NeverKeyword ||
      node.type?.assertsModifier;
    if (!narrows) return "";
    const typed = signature(node, " =>");
    const offset = signatureStart(node);
    // A type has no default values: such a parameter is optional in it.
    const optional = node.parameters.flatMap(({ name, type, initializer }) => {
      if (!initializer) return [];
      const isEmptyObject =
        ts.isObjectLiteralExpression(initializer) &&
        initializer.properties.length === 0;
      if (!type && !isEmptyObject)
        refuse(parsed, node, "a parameter with a default value needs a type");
      return {
        start: name.end - offset,
        end: initializer.end - offset,
        with: `?: ${type?.getText(source) ?? "object"}`,
      };
    });
    return `: ${applyEdits(typed, optional)}`;
  };

  walk(source, (node) => {
    const declared = isImplementation(node);
    if (!declared && !ts.isFunctionExpression(node)) return;
    // A generator has no arrow form; as a `const` it reads like the others.
    if (node.asteriskToken && !declared) return;
    const start = node.getStart(source);
    const signature = signatureStart(node);
    const head = text.slice(start, signature);
    if (/\/[/*]/.test(head)) refuse(parsed, node, "a comment is in the way");

    const isAsync = has(node, ts.SyntaxKind.AsyncKeyword) ? "async " : "";
    const keyword = node.asteriskToken ? "function* " : "";
    const isDefault = has(node, ts.SyntaxKind.DefaultKeyword);
    const isExported = has(node, ts.SyntaxKind.ExportKeyword) && !isDefault;
    let before = "";
    if (declared && node.name)
      before = `${isExported ? "export " : ""}const ${node.name.text}${annotationOf(node)} = `;
    else if (declared) before = "export default ";
    const wrapped =
      !declared &&
      (NEEDS_PARENTHESES.some((test) => test(node.parent)) ||
        (ts.isCallExpression(node.parent) && node.parent.expression === node));

    for (const overload of declared ? overloadsOf(node) : [])
      edits.push({
        start: overload.getStart(source),
        end: overload.end,
        with: "",
      });
    edits.push({
      start,
      end: signature,
      with: `${before}${wrapped ? "(" : ""}${isAsync}${keyword}`,
    });
    // In TSX, `<T>(` would open an element.
    const [parameter, ...others] = node.typeParameters ?? [];
    if (
      file.endsWith("x") &&
      parameter &&
      others.length === 0 &&
      !parameter.constraint &&
      !node.typeParameters.hasTrailingComma
    )
      edits.push({ start: parameter.end, with: "," });
    if (!node.asteriskToken)
      edits.push({ start: signatureEnd(node), with: " =>" });
    if (wrapped) edits.push({ start: node.end, with: ")" });
    if (declared) {
      const exported =
        isDefault && node.name ? `\nexport default ${node.name.text};` : "";
      edits.push({ start: node.end, with: `;${exported}` });
    }
  });
  return applyEdits(text, edits);
};

const repeat = (file, text, step) => {
  for (let next = text; next !== undefined; ) {
    text = next;
    next = step(parse(file, text));
  }
  return text;
};
const rewrite = async (file, text) => {
  if (!/\bfunction\b/.test(text)) return text;
  const prepared = repeat(file, text, prepareOnce);
  const ordered = repeat(file, prepared, moveOnce);
  const converted = convert(parse(file, ordered));
  if (converted === text) return text;
  const options = await prettier.resolveConfig(file);
  return prettier.format(converted, { ...options, filepath: file });
};

const args = process.argv.slice(2);
const check = args.includes("--check");
const paths = args.filter((arg) => arg !== "--check");
const files = execFileSync(
  "git",
  [
    "ls-files",
    "-z",
    "--cached",
    "--others",
    "--exclude-standard",
    "--deduplicate",
    "--",
    ...paths.map((path) => resolve(path)),
  ],
  { cwd: root, encoding: "utf8" },
)
  .split("\0")
  .filter((name) => SOURCE.test(name) && !LEFT_ALONE.test(name));

// Writes only once every file is through, so that a refusal changes nothing.
const rewritten = [];
for (const name of files) {
  const file = join(root, name);
  const before = readFileSync(file, "utf8");
  const after = await rewrite(file, before);
  if (after !== before) rewritten.push({ name, file, after });
}
for (const { name, file, after } of rewritten) {
  console.log(name);
  if (!check) writeFileSync(file, after);
}
console.log(
  `${rewritten.length} of ${files.length} files ${check ? "would change" : "changed"}`,
);
if (check && rewritten.length > 0) process.exitCode = 1;
