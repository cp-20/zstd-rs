import { defineConfig } from "vite-plus";

// Emscripten の wasm は Vite の依存最適化と相性が悪いため除外する
export default defineConfig({
  lint: {
    categories: {
      correctness: "error",
      pedantic: "error",
      perf: "error",
      restriction: "off",
      style: "error",
      suspicious: "error",
    },
    options: {
      reportUnusedDisableDirectives: "error",
      typeAware: true,
      typeCheck: true,
    },
    plugins: ["typescript", "oxc", "unicorn", "import", "promise"],
    rules: {
      eqeqeq: "error",
      "no-debugger": "error",
      "no-eval": "error",
      "no-var": "error",
      "typescript/consistent-type-exports": "error",
      "typescript/consistent-type-imports": "error",
      "typescript/no-explicit-any": "error",

      // ESM の named export をそのまま使う
      "import/group-exports": "off",
      "import/no-named-export": "off",
      "import/prefer-default-export": "off",

      // oxfmt が複数の const を 1 つの宣言にまとめるため、この 2 つは無効化する
      "one-var": "off",
      "sort-vars": "off",

      // 日本語コメントの先頭に英字の識別子が来ることがあるため無効化する
      "capitalized-comments": "off",

      // ベンチマークの定数と手続き的な計測コードを許容する
      "no-magic-numbers": "off",
      "max-statements": "off",
      "max-lines": "off",
      "func-style": "off",
      "sort-imports": "off",
      "sort-keys": "off",

      // 引数の readonly 化は計測コードには過剰なため無効化する
      "typescript/prefer-readonly-parameter-types": "off",

      // tsc の strict チェックを正とし、page.evaluate の型推論の誤検知を避ける
      "typescript/no-unsafe-argument": "off",
      "typescript/no-unsafe-assignment": "off",
      "typescript/no-unsafe-call": "off",
      "typescript/no-unsafe-member-access": "off",
      "typescript/no-unsafe-return": "off",

      // Window に宣言したベンチマーク関数へ代入するため window を使う
      "unicorn/prefer-global-this": "off",

      // キャッシュの未初期化値を null で表す
      "unicorn/no-null": "off",

      // page.evaluate のコールバックは Playwright の API 上の必然
      "promise/prefer-await-to-callbacks": "off",
    },
  },
  optimizeDeps: {
    exclude: ["@bokuweb/zstd-wasm"],
  },
  resolve: {
    // 公開 API では Emscripten の Module を取得できないため、
    // ブラウザ向けビルドの内部モジュールを同じインスタンスで参照する
    alias: {
      "@bokuweb-internal/compress": new URL(
        "node_modules/@bokuweb/zstd-wasm/dist/web/simple/compress.js",
        import.meta.url,
      ).pathname,
      "@bokuweb-internal/decompress": new URL(
        "node_modules/@bokuweb/zstd-wasm/dist/web/simple/decompress.js",
        import.meta.url,
      ).pathname,
      "@bokuweb-internal/module": new URL(
        "node_modules/@bokuweb/zstd-wasm/dist/web/module.js",
        import.meta.url,
      ).pathname,
    },
  },
});
