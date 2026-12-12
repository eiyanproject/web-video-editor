// eslint for the shared homelab CI: the recommended JavaScript and
// TypeScript rules plus React's hooks rules, fitted to this code's style
// (owner's call, 2026-12-12). Types are checked by tsc -b.
//   - `any` (caught errors, API JSON) and missing hook dependencies are
//     warnings: shown, but they do not fail the build.
//   - `cond ? a() : b()` as a statement is house style, and so is dropping
//     fields with `{ dropped, ...rest }`.
import js from "@eslint/js";
import reactHooks from "eslint-plugin-react-hooks";
import globals from "globals";
import tseslint from "typescript-eslint";

export default tseslint.config(
  { ignores: ["dist/", "node_modules/"] },
  js.configs.recommended,
  ...tseslint.configs.recommended,
  {
    languageOptions: { globals: globals.browser },
    plugins: { "react-hooks": reactHooks },
    rules: {
      "react-hooks/rules-of-hooks": "error",
      "react-hooks/exhaustive-deps": "warn",
      "@typescript-eslint/no-explicit-any": "warn",
      "@typescript-eslint/no-unused-expressions": ["error", { allowTernary: true, allowShortCircuit: true }],
      "@typescript-eslint/no-unused-vars": ["error", { ignoreRestSiblings: true }],
    },
  },
  {
    // The unit tests run under node's test runner.
    files: ["tests/**"],
    languageOptions: { globals: globals.node },
  },
);
