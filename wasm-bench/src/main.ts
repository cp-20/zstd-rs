import {
  runAdapterMemoryBenchmark,
  runBenchmark,
  runFirstDecompressionMemoryBenchmark,
} from "./benchmark.ts";
import type { AdapterMemoryResult, BenchmarkResult, FileResult } from "./types.ts";

const output = document.querySelector<HTMLPreElement>("#output");

/// 1 ファイル分の表の行を作る。
function formatFileRow(file: FileResult): string {
  const zstdRsCompress = file.compression.find((item) => item.name === "zstd-rs"),
    em1 = file.compression.find((item) => item.name === "zstd-emscripten-1"),
    ruzstd = file.compression.find((item) => item.name === "ruzstd"),
    zstdRsDecompress = file.decompression.find((item) => item.name === "zstd-rs"),
    emDecompress = file.decompression.find((item) => item.name === "zstd-emscripten-1"),
    ruzstdDecompress = file.decompression.find((item) => item.name === "ruzstd");
  if (
    zstdRsCompress === undefined ||
    em1 === undefined ||
    ruzstd === undefined ||
    zstdRsDecompress === undefined ||
    emDecompress === undefined ||
    ruzstdDecompress === undefined
  ) {
    throw new Error(`measurement is missing for ${file.file}`);
  }
  return [
    file.file,
    String(file.bytes),
    zstdRsCompress.mibPerSecond.toFixed(1),
    zstdRsCompress.ratio.toFixed(3),
    em1.mibPerSecond.toFixed(1),
    em1.ratio.toFixed(3),
    ruzstd.mibPerSecond.toFixed(1),
    ruzstd.ratio.toFixed(3),
    zstdRsDecompress.mibPerSecond.toFixed(1),
    emDecompress.mibPerSecond.toFixed(1),
    ruzstdDecompress.mibPerSecond.toFixed(1),
  ].join(" | ");
}

/// 計測結果を表示用の表に変換する。
function formatResult(result: BenchmarkResult): string {
  const lines: string[] = [
    `zstd-rs: ${result.versions.zstdRs}`,
    `Emscripten: ${result.versions.emscripten}`,
    `ruzstd: ${result.versions.ruzstd}`,
    `wasm load: zstd-rs ${result.wasmLoadMilliseconds.zstdRs.toFixed(1)} ms, Emscripten ${result.wasmLoadMilliseconds.emscripten.toFixed(1)} ms`,
    `wasm memory (zstd-rs/ruzstd module): ${(result.wasmMemoryBytes / 1024 / 1024).toFixed(1)} MiB`,
    `wasm memory (Emscripten): ${(result.emscriptenMemoryBytes / 1024 / 1024).toFixed(1)} MiB`,
    `wasm binary (zstd-rs+ruzstd): ${(result.wasmBinaryBytes.zstdRs / 1024).toFixed(1)} KiB`,
    `wasm binary (Emscripten): ${(result.wasmBinaryBytes.emscripten / 1024).toFixed(1)} KiB`,
    "",
    "file | bytes | zstd-rs MiB/s | ratio | emscripten-1 MiB/s | ratio | ruzstd MiB/s | ratio | zstd-rs decode MiB/s | emscripten decode MiB/s | ruzstd decode MiB/s",
  ];
  for (const file of result.files) {
    lines.push(formatFileRow(file));
  }
  lines.push("");
  for (const item of result.aggregate) {
    let decompress = "-";
    if (item.decompressMibPerSecond !== null) {
      decompress = `${item.decompressMibPerSecond.toFixed(1)} MiB/s`;
    }
    lines.push(
      `${item.name}: compress ${item.compressMibPerSecond.toFixed(1)} MiB/s, ratio ${item.compressRatio.toFixed(3)}, decompress ${decompress}`,
    );
  }
  return lines.join("\n");
}

/// 画面を更新する。
function update(message: string): void {
  if (output !== null) {
    output.textContent = message;
  }
}

window.runZstdBenchmark = runBenchmark;
window.runZstdFirstDecompressionMemoryBenchmark = runFirstDecompressionMemoryBenchmark;

/// 同じ実装のメモリ計測を重複して実行しないようにする。
const adapterMemoryBenchmarks = new Map<string, Promise<AdapterMemoryResult>>();
window.runZstdAdapterMemoryBenchmark = (name: string): Promise<AdapterMemoryResult> => {
  let benchmark = adapterMemoryBenchmarks.get(name);
  if (benchmark === undefined) {
    benchmark = runAdapterMemoryBenchmark(name);
    adapterMemoryBenchmarks.set(name, benchmark);
  }
  return benchmark;
};

/// エラーを画面表示用の文字列にする。
function errorMessage(error: unknown): string {
  if (error instanceof Error) {
    return error.message;
  }
  return String(error);
}

const query = new URLSearchParams(window.location.search),
  adapterMemoryName = query.get("adapterMemory");
if (adapterMemoryName !== null) {
  update(`adapter memory: ${adapterMemoryName} を計測中`);
  try {
    const result = await window.runZstdAdapterMemoryBenchmark(adapterMemoryName);
    update(
      `adapter memory: ${result.name} ${(result.wasmMemoryBytes / 1024 / 1024).toFixed(1)} MiB`,
    );
  } catch (error: unknown) {
    update(`error: ${errorMessage(error)}`);
  }
} else if (query.get("firstDecompression") === "1") {
  try {
    const result = await runFirstDecompressionMemoryBenchmark();
    if (!result.outputsMatch) {
      throw new Error("zstd-rs failed to decode the aggregate frame");
    }
    update(
      `first decompression memory: zstd-rs ${(result.wasmMemoryBytesAfter / 1024 / 1024).toFixed(1)} MiB`,
    );
  } catch (error: unknown) {
    update(`error: ${errorMessage(error)}`);
  }
} else {
  try {
    const result = await runBenchmark();
    update(formatResult(result));
  } catch (error: unknown) {
    update(`benchmark failed: ${errorMessage(error)}`);
    throw error;
  }
}
