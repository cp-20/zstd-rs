import { defineConfig } from "@playwright/test";

// Wasm のビルドとコーパスの取得はテストの前提として別途実行する
export default defineConfig({
  fullyParallel: false,
  reporter: "list",
  testDir: "./tests",
  timeout: 300_000,
  use: {
    baseURL: "http://127.0.0.1:4173",
    trace: "retain-on-failure",
  },
  webServer: {
    command: "./node_modules/.bin/vp dev --host 127.0.0.1 --port 4173 --strictPort",
    reuseExistingServer: true,
    timeout: 120_000,
    url: "http://127.0.0.1:4173",
  },
  workers: 1,
});
