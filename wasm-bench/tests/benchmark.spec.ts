import { expect, test } from "@playwright/test";
import type { AggregateMeasurement, BenchmarkResult, FileResult } from "../src/types.ts";

/// 小数第 1 位までの文字列にする。
function fixed(value: number): string {
  return value.toFixed(1);
}

/// 共有ページで観測する段階の名前。計測側が記録する名前と一致させる。
const FILES_PHASE = "files",
  AGGREGATE_WARMUP_PHASE = "aggregate-decompression-warmup",
  /// 復号を比較する実装。ウォームアップの観測対象でもある。
  DECOMPRESSION_ADAPTER_NAMES = ["zstd-rs", "zstd-emscripten-1", "ruzstd"] as const;

/// 集計結果から実装を探す。
function findAggregate(result: BenchmarkResult, name: string): AggregateMeasurement {
  const measurement = result.aggregate.find((item) => item.name === name);
  if (measurement === undefined) {
    throw new Error(`${name} の集計結果がない`);
  }
  return measurement;
}

/// ファイル結果から圧縮結果を探す。
function findCompression(file: FileResult, name: string): { mibPerSecond: number; ratio: number } {
  const measurement = file.compression.find((item) => item.name === name);
  if (measurement === undefined) {
    throw new Error(`${file.file} の ${name} の圧縮結果がない`);
  }
  return { mibPerSecond: measurement.mibPerSecond, ratio: measurement.ratio };
}

/// ファイル結果から復号結果を探す。
function findDecompression(file: FileResult, name: string): number {
  const measurement = file.decompression.find((item) => item.name === name);
  if (measurement === undefined) {
    throw new Error(`${file.file} の ${name} の復号結果がない`);
  }
  return measurement.mibPerSecond;
}

/// 復号速度を文字列にする。
function formatDecompression(value: number | null): string {
  if (value === null) {
    return "-";
  }
  return `${fixed(value)} MiB/s`;
}

/// メモリサイズを表示する。1 MiB 未満の差も読めるようにバイト数も出す。
function formatMemory(bytes: number): string {
  return `${(bytes / 1024 / 1024).toFixed(3)} MiB (${bytes} バイト)`;
}

/// 計測結果を日本語の表にする。
function formatTable(result: BenchmarkResult): string {
  const lines: string[] = [
    "ファイル | バイト数 | zstd-rs 圧縮 (MiB/s) | zstd-rs 圧縮率 | Emscripten-1 圧縮 (MiB/s) | Emscripten-1 圧縮率 | ruzstd 圧縮 (MiB/s) | ruzstd 圧縮率 | zstd-rs 復号 (MiB/s) | Emscripten 復号 (MiB/s) | ruzstd 復号 (MiB/s)",
  ];
  for (const file of result.files) {
    const zstdRsCompress = findCompression(file, "zstd-rs");
    const emscripten1Compress = findCompression(file, "zstd-emscripten-1");
    const ruzstdCompress = findCompression(file, "ruzstd");
    lines.push(
      [
        file.file,
        String(file.bytes),
        fixed(zstdRsCompress.mibPerSecond),
        zstdRsCompress.ratio.toFixed(3),
        fixed(emscripten1Compress.mibPerSecond),
        emscripten1Compress.ratio.toFixed(3),
        fixed(ruzstdCompress.mibPerSecond),
        ruzstdCompress.ratio.toFixed(3),
        fixed(findDecompression(file, "zstd-rs")),
        fixed(findDecompression(file, "zstd-emscripten-1")),
        fixed(findDecompression(file, "ruzstd")),
      ].join(" | "),
    );
  }
  lines.push("");
  for (const item of result.aggregate) {
    lines.push(
      `${item.name}: 圧縮 ${fixed(item.compressMibPerSecond)} MiB/s、圧縮率 ${item.compressRatio.toFixed(3)}、復号 ${formatDecompression(item.decompressMibPerSecond)}`,
    );
  }
  return lines.join("\n");
}

/// 共有ページの段階ごとのメモリを日本語のログに出す。
function reportMemoryPhases(result: BenchmarkResult): void {
  for (const sample of result.memoryPhases) {
    let label = sample.phase;
    if (sample.phase === FILES_PHASE) {
      label = "ファイル計測後";
    } else if (sample.phase === AGGREGATE_WARMUP_PHASE) {
      label = `集約復号ウォームアップ後 (${sample.adapterName} ${sample.warmupIteration} 回目)`;
    }
    console.log(
      `wasm メモリ (zstd-rs/ruzstd module) ${label}: ${formatMemory(sample.wasmMemoryBytes)}`,
    );
  }
  console.log(`wasm メモリ (zstd-rs/ruzstd module) 最終: ${formatMemory(result.wasmMemoryBytes)}`);
}

/// ベンチマークを公開しているグローバルの型。
type BenchmarkGlobal = typeof globalThis & {
  runZstdBenchmark?: () => Promise<BenchmarkResult>;
};

/// 計測結果が揃っていることを確認する。
function assertResult(result: BenchmarkResult): void {
  expect(result.files, "コーパスのファイル数が 6 ではない").toHaveLength(6);
  expect(result.wasmMemoryBytes, "wasm メモリサイズが 0").toBeGreaterThan(0);
  expect(result.wasmMemoryBytes, "wasm メモリサイズが不正").toBeLessThan(4 * 1024 * 1024 * 1024);
  expect(result.emscriptenMemoryBytes, "Emscripten の wasm メモリサイズが 0").toBeGreaterThan(0);
  expect(result.emscriptenMemoryBytes, "Emscripten の wasm メモリサイズが不正").toBeLessThan(
    4 * 1024 * 1024 * 1024,
  );
  expect(result.wasmBinaryBytes.zstdRs, "zstd-rs の wasm サイズが 0").toBeGreaterThan(0);
  expect(result.wasmBinaryBytes.emscripten, "Emscripten の wasm サイズが 0").toBeGreaterThan(0);
  for (const file of result.files) {
    expect(file.compression, `${file.file} の圧縮結果が 3 つではない`).toHaveLength(3);
    expect(file.decompression, `${file.file} の復号結果が 3 つではない`).toHaveLength(3);
    for (const measurement of file.compression) {
      expect(
        measurement.mibPerSecond,
        `${file.file} の ${measurement.name} の圧縮速度が 0 以下`,
      ).toBeGreaterThan(0);
    }
    for (const measurement of file.decompression) {
      expect(
        measurement.mibPerSecond,
        `${file.file} の ${measurement.name} の復号速度が 0 以下`,
      ).toBeGreaterThan(0);
    }
  }
}

/// 共有ページの段階ごとのメモリ観測が揃っていることを確認する。
function assertMemoryPhases(result: BenchmarkResult): void {
  // 最初の観測は集約処理の直前、すなわち 6 ファイルの計測が終わった直後である
  expect(result.memoryPhases[0]?.phase, "最初のメモリ観測がファイル計測後ではない").toBe(
    FILES_PHASE,
  );

  // 実装ごとに 2 回のウォームアップ直後の値を記録している
  const warmupSamples = result.memoryPhases.filter(
    (sample) => sample.phase === AGGREGATE_WARMUP_PHASE,
  );
  for (const adapterName of DECOMPRESSION_ADAPTER_NAMES) {
    const iterations = warmupSamples
      .filter((sample) => sample.adapterName === adapterName)
      .map((sample) => sample.warmupIteration);
    expect(iterations, `${adapterName} のウォームアップ後の観測が 2 回分ではない`).toEqual([1, 2]);
  }

  // wasm の線形メモリは縮まないため、観測を追うごとに同じか増える
  let previousBytes = 0;
  for (const sample of result.memoryPhases) {
    expect(sample.wasmMemoryBytes, `${sample.phase} の wasm メモリサイズが 0`).toBeGreaterThan(0);
    expect(sample.wasmMemoryBytes, `${sample.phase} の wasm メモリサイズが不正`).toBeLessThan(
      4 * 1024 * 1024 * 1024,
    );
    expect(
      sample.wasmMemoryBytes,
      `${sample.phase} の wasm メモリサイズが前の観測より小さい`,
    ).toBeGreaterThanOrEqual(previousBytes);
    previousBytes = sample.wasmMemoryBytes;
  }
  expect(
    result.wasmMemoryBytes,
    "最終的な wasm メモリサイズが最後の観測より小さい",
  ).toBeGreaterThanOrEqual(previousBytes);
}

/// 集計値の比較を日本語でログに出す。
function reportComparisons(result: BenchmarkResult): void {
  const zstdRs = findAggregate(result, "zstd-rs"),
    emscripten = findAggregate(result, "zstd-emscripten-1"),
    ruzstd = findAggregate(result, "ruzstd");
  const compressionRatio = zstdRs.compressMibPerSecond / emscripten.compressMibPerSecond;
  console.log(`圧縮速度比 (zstd-rs / Emscripten レベル 1): ${compressionRatio.toFixed(2)}`);
  if (compressionRatio >= 1) {
    console.log("圧縮: zstd-rs の方が速い");
  } else {
    console.log("圧縮: Emscripten の方が速い");
  }
  if (zstdRs.decompressMibPerSecond !== null && emscripten.decompressMibPerSecond !== null) {
    const decompressionRatio = zstdRs.decompressMibPerSecond / emscripten.decompressMibPerSecond;
    console.log(`復号速度比 (zstd-rs / Emscripten レベル 1): ${decompressionRatio.toFixed(2)}`);
    if (decompressionRatio >= 1) {
      console.log("復号: zstd-rs の方が速い");
    } else {
      console.log("復号: Emscripten の方が速い");
    }
  }
  console.log(
    `圧縮速度比 (zstd-rs / ruzstd): ${(zstdRs.compressMibPerSecond / ruzstd.compressMibPerSecond).toFixed(2)}`,
  );
  if (zstdRs.decompressMibPerSecond !== null && ruzstd.decompressMibPerSecond !== null) {
    console.log(
      `復号速度比 (zstd-rs / ruzstd): ${(zstdRs.decompressMibPerSecond / ruzstd.decompressMibPerSecond).toFixed(2)}`,
    );
  }
}

test("compares zstd-rs with emscripten zstd", async ({ page }) => {
  await page.goto("/");
  await page.waitForFunction(() => {
    const scope = globalThis as BenchmarkGlobal;
    return typeof scope.runZstdBenchmark === "function";
  });

  const result = await page.evaluate<BenchmarkResult>(() => {
    const scope = globalThis as BenchmarkGlobal;
    const benchmark = scope.runZstdBenchmark;
    if (benchmark === undefined) {
      throw new Error("runZstdBenchmark is not defined");
    }
    return benchmark();
  });

  // 計測結果をテストログに日本語で出す
  console.log(formatTable(result));
  reportMemoryPhases(result);
  console.log(`wasm メモリ (Emscripten): ${formatMemory(result.emscriptenMemoryBytes)}`);
  console.log(
    `wasm バイナリ (zstd-rs+ruzstd): ${(result.wasmBinaryBytes.zstdRs / 1024).toFixed(1)} KiB`,
  );
  console.log(
    `wasm バイナリ (Emscripten): ${(result.wasmBinaryBytes.emscripten / 1024).toFixed(1)} KiB`,
  );

  assertResult(result);
  assertMemoryPhases(result);

  reportComparisons(result);

  const zstdRs = findAggregate(result, "zstd-rs"),
    emscripten = findAggregate(result, "zstd-emscripten-1"),
    ruzstd = findAggregate(result, "ruzstd");
  test.info().annotations.push({
    description: `compression ratio zstd-rs/emscripten = ${(zstdRs.compressMibPerSecond / emscripten.compressMibPerSecond).toFixed(2)}, zstd-rs/ruzstd = ${(zstdRs.compressMibPerSecond / ruzstd.compressMibPerSecond).toFixed(2)}`,
    type: "benchmark",
  });
});
