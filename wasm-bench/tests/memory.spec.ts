import { expect, test } from "@playwright/test";
import type { AdapterMemoryResult, FirstDecompressionMemoryResult } from "../src/types.ts";

/// メモリ計測を公開しているグローバルの型。
type MemoryGlobal = typeof globalThis & {
  runZstdAdapterMemoryBenchmark?: (name: string) => Promise<AdapterMemoryResult>;
  runZstdFirstDecompressionMemoryBenchmark?: () => Promise<FirstDecompressionMemoryResult>;
};

/// メモリを分離して測る実装。
const ADAPTER_NAMES = ["zstd-rs", "zstd-emscripten-1", "ruzstd"] as const;

/// 独立ページで観測する段階の名前。計測側が記録する順序と一致させる。
const STANDALONE_PHASES = ["common-frame", "file-compression", "aggregate-decompression"] as const;

/// 段階の名前を日本語にする。
const PHASE_LABELS: Record<string, string> = {
  "aggregate-decompression": "集約復号後",
  "common-frame": "共通フレーム作成直後",
  "file-compression": "6 ファイル圧縮後",
};

/// メモリサイズを表示する。1 MiB 未満の差も読めるようにバイト数も出す。
function formatMemory(bytes: number): string {
  return `${(bytes / 1024 / 1024).toFixed(3)} MiB (${bytes} バイト)`;
}

/// 段階ごとのメモリを日本語のログに出す。
function reportMemoryPhases(result: AdapterMemoryResult): void {
  for (const sample of result.memoryPhases) {
    const label = PHASE_LABELS[sample.phase] ?? sample.phase;
    console.log(`wasm メモリ (${result.name}) ${label}: ${formatMemory(sample.wasmMemoryBytes)}`);
  }
  console.log(`wasm メモリ (${result.name}) 最終: ${formatMemory(result.wasmMemoryBytes)}`);
}

/// 段階ごとのメモリ観測が揃っていることを確認する。
function assertMemoryPhases(result: AdapterMemoryResult): void {
  // 共通フレーム作成直後・6 ファイル圧縮後・集約復号後の 3 点をこの順で記録する
  expect(
    result.memoryPhases.map((sample) => sample.phase),
    "メモリ観測の段階が想定と違う",
  ).toEqual([...STANDALONE_PHASES]);

  // wasm の線形メモリは縮まないため、段階を追うごとに同じか増える
  let previousBytes = 0;
  for (const sample of result.memoryPhases) {
    expect(sample.wasmMemoryBytes, `${sample.phase} の wasm メモリサイズが 0`).toBeGreaterThan(0);
    expect(sample.wasmMemoryBytes, `${sample.phase} の wasm メモリサイズが不正`).toBeLessThan(
      4 * 1024 * 1024 * 1024,
    );
    expect(
      sample.wasmMemoryBytes,
      `${sample.phase} の wasm メモリサイズが前の段階より小さい`,
    ).toBeGreaterThanOrEqual(previousBytes);
    previousBytes = sample.wasmMemoryBytes;
  }
  expect(
    result.wasmMemoryBytes,
    "最終的な wasm メモリサイズが最後の段階より小さい",
  ).toBeGreaterThanOrEqual(previousBytes);
}

/// 初手復号の計測結果を日本語のログに出す。
function reportFirstDecompression(result: FirstDecompressionMemoryResult): void {
  console.log(
    `wasm メモリ (zstd-rs 初手復号) 共通フレーム作成直後: ${formatMemory(result.wasmMemoryBytesBefore)}`,
  );
  console.log(
    `wasm メモリ (zstd-rs 初手復号) 復号後: ${formatMemory(result.wasmMemoryBytesAfter)}`,
  );
  console.log(
    `wasm メモリ (zstd-rs 初手復号) 段差: ${formatMemory(result.wasmMemoryBytesAfter - result.wasmMemoryBytesBefore)}`,
  );
  console.log(
    `zstd-rs 初手復号: 入力 ${result.compressedBytes} バイト、出力 ${result.decompressedBytes} バイト`,
  );
}

/// 初手復号の入力・出力とメモリの整合性を確認する。
function assertFirstDecompression(result: FirstDecompressionMemoryResult): void {
  // 圧縮を挟まずに集約フレームを復号し、元のコーパスと完全に一致することを確認する。
  // 一致判定は復号結果と 6 ファイル連結結果の全バイト比較で行っている。
  expect(result.outputsMatch, "初手復号の出力が元のコーパスと一致しない").toBe(true);

  // 集約フレームは圧縮済みなので、復号結果は入力より大きくなる
  expect(result.compressedBytes, "共通フレームのサイズが 0").toBeGreaterThan(0);
  expect(result.decompressedBytes, "初手復号の出力サイズが入力サイズ以下").toBeGreaterThan(
    result.compressedBytes,
  );

  expect(result.wasmMemoryBytesBefore, "復号前の wasm メモリサイズが 0").toBeGreaterThan(0);
  expect(result.wasmMemoryBytesAfter, "復号後の wasm メモリサイズが 0").toBeGreaterThan(0);
  // wasm の線形メモリは縮まないため、復号後の値は復号前以上になる
  expect(
    result.wasmMemoryBytesAfter,
    "復号後の wasm メモリサイズが復号前より小さい",
  ).toBeGreaterThanOrEqual(result.wasmMemoryBytesBefore);
  expect(result.wasmMemoryBytesAfter, "復号後の wasm メモリサイズが不正").toBeLessThan(
    4 * 1024 * 1024 * 1024,
  );
}

test("measures wasm memory for each adapter", async ({ context }) => {
  // 実装ごとに独立したページを開き、他の実装の割り当てを混ぜない
  const results = await Promise.all(
    ADAPTER_NAMES.map(async (adapterName) => {
      const page = await context.newPage();
      try {
        await page.goto(`/?adapterMemory=${encodeURIComponent(adapterName)}`);
        await page.waitForFunction(() => {
          const scope = globalThis as MemoryGlobal;
          return typeof scope.runZstdAdapterMemoryBenchmark === "function";
        });

        const result = await page.evaluate<AdapterMemoryResult, string>((name) => {
          const scope = globalThis as MemoryGlobal;
          const benchmark = scope.runZstdAdapterMemoryBenchmark;
          if (benchmark === undefined) {
            throw new Error("runZstdAdapterMemoryBenchmark is not defined");
          }
          return benchmark(name);
        }, adapterName);

        reportMemoryPhases(result);
        assertMemoryPhases(result);
        expect(result.name, "計測した実装名が一致しない").toBe(adapterName);
        expect(result.wasmMemoryBytes, "wasm メモリサイズが 0").toBeGreaterThan(0);
        expect(result.wasmMemoryBytes, "wasm メモリサイズが不正").toBeLessThan(
          4 * 1024 * 1024 * 1024,
        );
        return result;
      } finally {
        await page.close();
      }
    }),
  );
  expect(results, "メモリ計測結果の数が 3 ではない").toHaveLength(ADAPTER_NAMES.length);
});

test("measures first decompression memory for zstd-rs", async ({ context }) => {
  // zstd-rs だけを動かす新しいページを開き、共有ページの集約復号と混ぜない
  const page = await context.newPage();
  try {
    await page.goto("/?firstDecompression=1");
    await page.waitForFunction(() => {
      const scope = globalThis as MemoryGlobal;
      return typeof scope.runZstdFirstDecompressionMemoryBenchmark === "function";
    });

    const result = await page.evaluate<FirstDecompressionMemoryResult>(() => {
      const scope = globalThis as MemoryGlobal;
      const benchmark = scope.runZstdFirstDecompressionMemoryBenchmark;
      if (benchmark === undefined) {
        throw new Error("runZstdFirstDecompressionMemoryBenchmark is not defined");
      }
      return benchmark();
    });

    reportFirstDecompression(result);
    assertFirstDecompression(result);
  } finally {
    await page.close();
  }
});
