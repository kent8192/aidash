import js from "@eslint/js";
import tseslint from "typescript-eslint";
import hooks from "eslint-plugin-react-hooks";
import jsxA11y from "eslint-plugin-jsx-a11y";
import globals from "globals";
export default tseslint.config(
  {
    ignores: [
      "dist/**",
      "**/generated/**",
      "node_modules/**",
      "test-results/**",
      "playwright-report/**",
    ],
  },
  {
    files: ["**/*.{ts,tsx}"],
    extends: [js.configs.recommended, ...tseslint.configs.recommended],
    languageOptions: { globals: { ...globals.browser, ...globals.node } },
    plugins: { "react-hooks": hooks, "jsx-a11y": jsxA11y },
    // Form primitives render native controls; let jsx-a11y treat them as such.
    settings: {
      "jsx-a11y": {
        components: {
          Input: "input",
          Textarea: "textarea",
          NativeSelect: "select",
        },
      },
    },
    rules: {
      ...hooks.configs.recommended.rules,
      ...jsxA11y.configs.recommended.rules,
    },
  },
  {
    files: ["**/*.{js,mjs}"],
    extends: [js.configs.recommended],
    languageOptions: { globals: globals.node },
  },
  {
    // `scripts/arrow_functions_codemod.mjs` rewrites what this reports.
    files: ["**/*.{ts,tsx,js,mjs}"],
    // The root configuration lints the whole repository with this file; the
    // rule covers the clients, not the sources of these other components.
    ignores: [
      "crates/**",
      "deploy/**",
      "enterprise/auth/**",
      "runner/**",
      "server/**",
    ],
    rules: {
      "func-style": ["error", "expression", { allowArrowFunctions: true }],
      "prefer-arrow-callback": "error",
      "no-restricted-syntax": [
        "error",
        // A method is a FunctionExpression too, and stays one.
        ...[
          ':not(MethodDefinition, Property[method=true], Property[kind!="init"]) > FunctionExpression[generator=false]',
          // `func-style` leaves a default export alone.
          "ExportDefaultDeclaration > FunctionDeclaration",
        ].map((selector) => ({
          selector,
          message:
            "Use an arrow function expression (`const name = (...) => { ... }`) instead of `function`.",
        })),
      ],
    },
  },
  {
    // The preview renderer supplies these two constants to its browser template.
    files: ["crates/aidash-integrations/src/preview/bridge.js"],
    languageOptions: {
      globals: {
        ...globals.browser,
        __ALLOWED_ORIGIN__: "readonly",
        __NAMED_EVENTS__: "readonly",
      },
    },
  },
);
