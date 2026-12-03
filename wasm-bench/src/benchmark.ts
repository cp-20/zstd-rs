import {
  compress as compressEmscripten,
  decompress as decompressEmscripten,
  init as initEmscripten,
  Module as EmscriptenModule,
  EMSCRIPTEN_WASM_URL,
} from "./emscripten.ts";
import initZstdRs, {
  compress as compressZstdRs,
  compress_ruzstd as compressRuzstd,
  decompress as decompressZstdRs,
  decompress_ruzstd as decompressRuzstd,
  ruzstd_version as ruzstdVersion,
  version as zstdRsVersion,
} from "../pkg/zstd_rs_wasm.js";
import type {
  AdapterMemoryResult,
  AggregateMeasurement,
  BenchmarkResult,
  CompressionMeasurement,
  DecompressionMeasurement,
  FileResult,
  FirstDecompressionMemoryResult,
  MemoryPhaseSample,
} from "./types.ts";

/// ブラウザで計測するコーパス。Silesia コーパスの 6 ファイルを使う。
const CORPUS_FILES = ["dickens", "xml", "ooffice", "nci", "mozilla", "samba"] as const,
  /// 本計測の前に実行するウォームアップ回数。
  WARMUP_ITERATIONS = 2,
  /// 中央値を取るための計測回数。
  MEASUREMENT_ITERATIONS = 10,
  /// 1 MiB のバイト数。
  MIB = 1024 * 1024;

/// 独立ページで観測するメモリの段階名。
const COMMON_FRAME_PHASE = "common-frame",
  FILE_COMPRESSION_PHASE = "file-compression",
  AGGREGATE_DECOMPRESSION_PHASE = "aggregate-decompression",
  /// 共有ページで観測するメモリの段階名。
  FILES_PHASE = "files",
  AGGREGATE_WARMUP_PHASE = "aggregate-decompression-warmup";

/// 圧縮・復号の実装を表す。
interface CompressionAdapter {
  name: string;
  compress: (data: Uint8Array) => Uint8Array;
  decompress: (data: Uint8Array) => Uint8Array;
}

/// コーパス 1 ファイル。
interface CorpusFile {
  name: string;
  data: Uint8Array;
}

/// 圧縮結果と計測時間。
interface TimedCompression {
  name: string;
  milliseconds: number;
  output: Uint8Array;
}

/// 復号の計測時間。
interface TimedDecompression {
  name: string;
  milliseconds: number;
}

/// Emscripten 版 zstd のパッケージ情報。
const EMSCRIPTEN_PACKAGE = "@bokuweb/zstd-wasm 0.0.27";

/// zstd-rs と ruzstd を含む wasm の場所。
const ZSTD_RS_WASM_URL = new URL("../pkg/zstd_rs_wasm_bg.wasm", import.meta.url).href;

/// 最適化で消されないように出力を消費するための値。
let benchmarkSink = 0;

/// 出力を消費して、計測処理が最適化で消えないようにする。
function consume(data: Uint8Array): void {
  benchmarkSink = (benchmarkSink + data.byteLength + (data[0] ?? 0)) >>> 0;
}

/// Emscripten モジュールの wasm メモリサイズを返す。
function emscriptenMemoryBytes(): number {
  const heap = EmscriptenModule.HEAPU8;
  if (heap === undefined) {
    throw new Error(
      `Emscripten heap is not initialized (keys=${Object.keys(EmscriptenModule).length})`,
    );
  }
  return heap.buffer.byteLength;
}

/// wasm バイナリのサイズをバイト単位で返す。
async function wasmBinaryBytes(url: string): Promise<number> {
  const response = await fetch(url);
  if (!response.ok) {
    throw new Error(`failed to fetch wasm binary: HTTP ${response.status}`);
  }
  const buffer = await response.arrayBuffer();
  return buffer.byteLength;
}

/// 2 つのバイト列が一致するか確認する。
function arraysEqual(left: Uint8Array, right: Uint8Array): boolean {
  if (left.byteLength !== right.byteLength) {
    return false;
  }
  for (let index = 0; index < left.byteLength; index += 1) {
    if (left[index] !== right[index]) {
      return false;
    }
  }
  return true;
}

/// 中央値を求める。
function median(values: number[]): number {
  const sorted = values.toSorted((left, right) => left - right);
  const middle = Math.floor(sorted.length / 2);
  const value = sorted[middle];
  if (value === undefined) {
    throw new Error("cannot compute the median of an empty sample");
  }
  return value;
}

/// コーパスを読み込む。
function loadCorpus(): Promise<CorpusFile[]> {
  return Promise.all(
    CORPUS_FILES.map(async (name) => {
      const response = await fetch(`/corpus/${name}`);
      if (!response.ok) {
        throw new Error(`failed to load corpus file ${name}: HTTP ${response.status}`);
      }
      return {
        data: new Uint8Array(await response.arrayBuffer()),
        name,
      };
    }),
  );
}

/// コーパスを 1 つのバイト列に連結する。
function concatenate(files: CorpusFile[]): Uint8Array {
  let totalBytes = 0;
  for (const file of files) {
    totalBytes += file.data.byteLength;
  }
  const result = new Uint8Array(totalBytes);
  let offset = 0;
  for (const file of files) {
    result.set(file.data, offset);
    offset += file.data.byteLength;
  }
  return result;
}

const zstdRsAdapter: CompressionAdapter = {
    compress: compressZstdRs,
    decompress: decompressZstdRs,
    name: "zstd-rs",
  },
  emscriptenLevel1Adapter: CompressionAdapter = {
    compress: (data) => compressEmscripten(data, 1),
    decompress: decompressEmscripten,
    name: "zstd-emscripten-1",
  },
  ruzstdAdapter: CompressionAdapter = {
    compress: compressRuzstd,
    decompress: decompressRuzstd,
    name: "ruzstd",
  },
  /// 圧縮を比較する実装。
  compressionAdapters: readonly CompressionAdapter[] = [
    zstdRsAdapter,
    emscriptenLevel1Adapter,
    ruzstdAdapter,
  ],
  /// 復号を比較する実装。
  decompressionAdapters: readonly CompressionAdapter[] = [
    zstdRsAdapter,
    emscriptenLevel1Adapter,
    ruzstdAdapter,
  ];

/// 圧縮時間を交互に計測する。
function measureCompression(data: Uint8Array): TimedCompression[] {
  for (const adapter of compressionAdapters) {
    for (let index = 0; index < WARMUP_ITERATIONS; index += 1) {
      consume(adapter.compress(data));
    }
  }

  const samples = new Map<string, number[]>(),
    outputs = new Map<string, Uint8Array>();
  for (const adapter of compressionAdapters) {
    samples.set(adapter.name, []);
  }

  for (let round = 0; round < MEASUREMENT_ITERATIONS; round += 1) {
    for (let offset = 0; offset < compressionAdapters.length; offset += 1) {
      const adapter = compressionAdapters[(round + offset) % compressionAdapters.length];
      if (adapter === undefined) {
        throw new Error("compression adapter is missing");
      }
      const start = performance.now(),
        output = adapter.compress(data),
        elapsed = performance.now() - start;
      consume(output);
      outputs.set(adapter.name, output);
      const sampleList = samples.get(adapter.name);
      if (sampleList === undefined) {
        throw new Error(`samples are missing for ${adapter.name}`);
      }
      sampleList.push(elapsed);
    }
  }

  return compressionAdapters.map((adapter) => {
    const sampleList = samples.get(adapter.name),
      output = outputs.get(adapter.name);
    if (sampleList === undefined || output === undefined) {
      throw new Error(`measurement is missing for ${adapter.name}`);
    }
    return {
      milliseconds: median(sampleList),
      name: adapter.name,
      output,
    };
  });
}

/// 復号のウォームアップを行い、各回の後で観測関数を呼ぶ。
function warmUpDecompression(
  compressed: Uint8Array,
  original: Uint8Array,
  observeWarmup?: (adapterName: string, warmupIteration: number) => void,
): void {
  for (const adapter of decompressionAdapters) {
    for (let index = 0; index < WARMUP_ITERATIONS; index += 1) {
      const output = adapter.decompress(compressed);
      if (!arraysEqual(output, original)) {
        throw new Error(`${adapter.name} failed to decode the warmup frame`);
      }
      consume(output);
      observeWarmup?.(adapter.name, index + 1);
    }
  }
}

/// 復号時間を交互に計測する。
function measureDecompression(
  compressed: Uint8Array,
  original: Uint8Array,
  observeWarmup?: (adapterName: string, warmupIteration: number) => void,
): TimedDecompression[] {
  warmUpDecompression(compressed, original, observeWarmup);

  const samples = new Map<string, number[]>();
  for (const adapter of decompressionAdapters) {
    samples.set(adapter.name, []);
  }

  for (let round = 0; round < MEASUREMENT_ITERATIONS; round += 1) {
    for (let offset = 0; offset < decompressionAdapters.length; offset += 1) {
      const adapter = decompressionAdapters[(round + offset) % decompressionAdapters.length];
      if (adapter === undefined) {
        throw new Error("decompression adapter is missing");
      }
      const start = performance.now(),
        output = adapter.decompress(compressed),
        elapsed = performance.now() - start;
      if (!arraysEqual(output, original)) {
        throw new Error(`${adapter.name} failed to decode the frame`);
      }
      consume(output);
      const sampleList = samples.get(adapter.name);
      if (sampleList === undefined) {
        throw new Error(`samples are missing for ${adapter.name}`);
      }
      sampleList.push(elapsed);
    }
  }

  return decompressionAdapters.map((adapter) => {
    const sampleList = samples.get(adapter.name);
    if (sampleList === undefined) {
      throw new Error(`measurement is missing for ${adapter.name}`);
    }
    return {
      milliseconds: median(sampleList),
      name: adapter.name,
    };
  });
}

/// 速度を MiB/s に変換する。
function toMibPerSecond(bytes: number, milliseconds: number): number {
  return bytes / MIB / (milliseconds / 1000);
}

/// 1 ファイルを計測する。
function benchmarkFile(file: CorpusFile): FileResult {
  const compression = measureCompression(file.data),
    compressedByAdapter = new Map<string, Uint8Array>();
  for (const measurement of compression) {
    compressedByAdapter.set(measurement.name, measurement.output);
  }

  const commonCompressed = compressedByAdapter.get(emscriptenLevel1Adapter.name);
  if (commonCompressed === undefined) {
    throw new Error("emscripten level 1 output is missing");
  }

  for (const measurement of compression) {
    for (const adapter of decompressionAdapters) {
      // bokuweb のデコーダは ruzstd のフレームを ZSTD_error -70 で拒否する。
      // 公式 zstd は復号できるため、この組み合わせだけ相互運用の確認から外す。
      const canDecode = !(measurement.name === "ruzstd" && adapter.name === "zstd-emscripten-1");
      if (canDecode) {
        const decoded = adapter.decompress(measurement.output);
        if (!arraysEqual(decoded, file.data)) {
          throw new Error(
            `${adapter.name} failed to decode ${measurement.name} output for ${file.name}`,
          );
        }
      }
    }
  }

  const decompression = measureDecompression(commonCompressed, file.data);
  return {
    bytes: file.data.byteLength,
    compression: compression.map((measurement): CompressionMeasurement => ({
      mibPerSecond: toMibPerSecond(file.data.byteLength, measurement.milliseconds),
      name: measurement.name,
      ratio: measurement.output.byteLength / file.data.byteLength,
    })),
    decompression: decompression.map((measurement): DecompressionMeasurement => ({
      mibPerSecond: toMibPerSecond(file.data.byteLength, measurement.milliseconds),
      name: measurement.name,
    })),
    file: file.name,
  };
}

/// wasm の読み込み時間。
interface InitializationResult {
  wasmLoadMilliseconds: {
    zstdRs: number;
    emscripten: number;
  };
  zstdRsMemory: WebAssembly.Memory;
}

/// wasm を初期化する。2 回目以降は同じ Promise を返す。
let initialization: Promise<InitializationResult> | null = null;

function initialize(): Promise<InitializationResult> {
  initialization ??= (async (): Promise<InitializationResult> => {
    const zstdRsStart = performance.now();
    const zstdRsInstance = await initZstdRs();
    const zstdRsMilliseconds = performance.now() - zstdRsStart;
    const emscriptenStart = performance.now();
    await initEmscripten();
    const emscriptenMilliseconds = performance.now() - emscriptenStart;

    return {
      wasmLoadMilliseconds: {
        emscripten: emscriptenMilliseconds,
        zstdRs: zstdRsMilliseconds,
      },
      zstdRsMemory: zstdRsInstance.memory,
    };
  })();
  return initialization;
}

/// 集計結果を作る。
function aggregateResults(
  files: FileResult[],
  aggregateDecompression: TimedDecompression[],
): AggregateMeasurement[] {
  return compressionAdapters.map((adapter) => {
    let compressedBytes = 0,
      totalBytes = 0,
      totalMilliseconds = 0;
    for (const file of files) {
      const measurement = file.compression.find((item) => item.name === adapter.name);
      if (measurement === undefined) {
        throw new Error(`compression result is missing for ${adapter.name}`);
      }
      totalBytes += file.bytes;
      compressedBytes += measurement.ratio * file.bytes;
      totalMilliseconds += (file.bytes / MIB / measurement.mibPerSecond) * 1000;
    }
    const decompression = aggregateDecompression.find((item) => item.name === adapter.name);
    let decompressMibPerSecond: number | null = null;
    if (decompression !== undefined) {
      decompressMibPerSecond = toMibPerSecond(totalBytes, decompression.milliseconds);
    }
    return {
      compressMibPerSecond: toMibPerSecond(totalBytes, totalMilliseconds),
      compressRatio: compressedBytes / totalBytes,
      decompressMibPerSecond,
      name: adapter.name,
    };
  });
}

/// 段階ごとの wasm メモリ観測値を作る。
function memoryPhaseSample(phase: string, wasmMemoryBytes: number): MemoryPhaseSample {
  return { adapterName: null, phase, warmupIteration: null, wasmMemoryBytes };
}

/// 集約復号のウォームアップ後にその時点の wasm メモリを記録する関数を作る。
function createWarmupObserver(
  memoryPhases: MemoryPhaseSample[],
  memory: WebAssembly.Memory,
): (adapterName: string, warmupIteration: number) => void {
  return (adapterName, warmupIteration) => {
    memoryPhases.push({
      adapterName,
      phase: AGGREGATE_WARMUP_PHASE,
      warmupIteration,
      wasmMemoryBytes: memory.buffer.byteLength,
    });
  };
}

/// ベンチマークを実行する。
async function executeBenchmark(): Promise<BenchmarkResult> {
  const initialized = await initialize(),
    corpus = await loadCorpus(),
    files = corpus.map((file) => benchmarkFile(file)),
    // ファイル計測が終わった直後のメモリを記録する。集約復号の
    // ウォームアップ後の値と比べることで、集約の段差を切り分けられる。
    memoryPhases: MemoryPhaseSample[] = [
      memoryPhaseSample(FILES_PHASE, initialized.zstdRsMemory.buffer.byteLength),
    ],
    concatenated = concatenate(corpus),
    aggregateCompressed = emscriptenLevel1Adapter.compress(concatenated),
    aggregateDecompression = measureDecompression(
      aggregateCompressed,
      concatenated,
      // 共有ページでは zstd-rs と ruzstd が同じ wasm モジュールを使うため、
      // 集約復号のウォームアップごとにそのモジュールのメモリを記録する。
      createWarmupObserver(memoryPhases, initialized.zstdRsMemory),
    ),
    wasmBinarySizes = await Promise.all([
      wasmBinaryBytes(ZSTD_RS_WASM_URL),
      wasmBinaryBytes(EMSCRIPTEN_WASM_URL),
    ]);

  return {
    aggregate: aggregateResults(files, aggregateDecompression),
    emscriptenMemoryBytes: emscriptenMemoryBytes(),
    files,
    memoryPhases,
    versions: {
      emscripten: EMSCRIPTEN_PACKAGE,
      ruzstd: ruzstdVersion(),
      zstdRs: zstdRsVersion(),
    },
    wasmBinaryBytes: {
      emscripten: wasmBinarySizes[1],
      zstdRs: wasmBinarySizes[0],
    },
    wasmLoadMilliseconds: initialized.wasmLoadMilliseconds,
    wasmMemoryBytes: initialized.zstdRsMemory.buffer.byteLength,
  };
}

/// 独立ページで 1 実装だけを動かし、段階ごとの wasm メモリを記録する。
///
/// 共通フレームは Emscripten レベル 1 が作るため、比較を始める前の
/// メモリを記録し、6 ファイル圧縮後・集約復号後と区別できるようにする。
function collectAdapterMemoryPhases(
  adapter: CompressionAdapter,
  corpus: CorpusFile[],
  readWasmMemoryBytes: () => number,
): MemoryPhaseSample[] {
  const concatenated = concatenate(corpus),
    memoryPhases: MemoryPhaseSample[] = [],
    aggregateCompressed = emscriptenLevel1Adapter.compress(concatenated);

  memoryPhases.push(memoryPhaseSample(COMMON_FRAME_PHASE, readWasmMemoryBytes()));

  // 圧縮はファイルごとに行い、出力を保持せずに捨てる
  for (const file of corpus) {
    consume(adapter.compress(file.data));
  }
  memoryPhases.push(memoryPhaseSample(FILE_COMPRESSION_PHASE, readWasmMemoryBytes()));

  // 復号は集約フレームで行い、大きな出力バッファを確保させる
  consume(adapter.decompress(aggregateCompressed));
  memoryPhases.push(memoryPhaseSample(AGGREGATE_DECOMPRESSION_PHASE, readWasmMemoryBytes()));

  return memoryPhases;
}

/// 指定した実装だけを新しいページで動かし、wasm メモリサイズを測る。
///
/// zstd-rs と ruzstd は同じ wasm モジュールを使うため、
/// 同じページで両方を動かすとピークメモリを分離できない。
/// この関数は 1 実装だけを実行し、その実装の割り当てによる
/// メモリのピークを測るために使う。
async function runAdapterMemoryBenchmark(name: string): Promise<AdapterMemoryResult> {
  const adapter = compressionAdapters.find((item) => item.name === name);
  if (adapter === undefined) {
    throw new Error(`unknown adapter: ${name}`);
  }
  const initialized = await initialize(),
    corpus = await loadCorpus(),
    // 独立ページでは計測する実装が使う wasm モジュールのメモリを観測する。
    readWasmMemoryBytes = (): number => {
      if (name === emscriptenLevel1Adapter.name) {
        return emscriptenMemoryBytes();
      }
      return initialized.zstdRsMemory.buffer.byteLength;
    },
    memoryPhases = collectAdapterMemoryPhases(adapter, corpus, readWasmMemoryBytes);

  let wasmMemoryBytes = initialized.zstdRsMemory.buffer.byteLength;
  if (name === emscriptenLevel1Adapter.name) {
    wasmMemoryBytes = emscriptenMemoryBytes();
  }
  return { memoryPhases, name, wasmMemoryBytes };
}

/// zstd-rs の初手復号だけを独立したページで測る。
///
/// 共有ページではファイル計測のあとに集約復号を行うため、
/// 集約フレームを初手で復号したときのメモリを分離できない。
/// この関数は zstd-rs を 1 回も圧縮せずに、Emscripten レベル 1 が作った
/// 同じ集約フレームを復号し、復号前後の wasm メモリを記録する。
/// 復号結果は元のコーパスとバイト単位で一致することを確認する。
async function measureFirstDecompressionMemory(): Promise<FirstDecompressionMemoryResult> {
  const initialized = await initialize(),
    corpus = await loadCorpus(),
    concatenated = concatenate(corpus),
    // 共通フレームは Emscripten レベル 1 が作る。zstd-rs のページでも
    // 比較条件を揃えるため、同じ実装で同じ入力から作る。
    aggregateCompressed = emscriptenLevel1Adapter.compress(concatenated),
    wasmMemoryBytesBefore = initialized.zstdRsMemory.buffer.byteLength;

  // zstd-rs の復号だけを 1 回実行し、圧縮を一切挟まない
  const output = decompressZstdRs(aggregateCompressed),
    wasmMemoryBytesAfter = initialized.zstdRsMemory.buffer.byteLength;

  consume(output);
  return {
    compressedBytes: aggregateCompressed.byteLength,
    decompressedBytes: output.byteLength,
    outputsMatch: arraysEqual(output, concatenated),
    wasmMemoryBytesAfter,
    wasmMemoryBytesBefore,
  };
}

/// ベンチマークの Promise。2 回目以降は同じ Promise を返す。
let benchmarkResult: Promise<BenchmarkResult> | null = null;

/// ブラウザ上でベンチマークを実行する。
function runBenchmark(): Promise<BenchmarkResult> {
  benchmarkResult ??= executeBenchmark();
  return benchmarkResult;
}

/// 初手復号のメモリ計測の Promise。2 回目以降は同じ Promise を返す。
let firstDecompressionMemoryResult: Promise<FirstDecompressionMemoryResult> | null = null;

/// zstd-rs の初手復号だけを独立したページで測る。
function runFirstDecompressionMemoryBenchmark(): Promise<FirstDecompressionMemoryResult> {
  firstDecompressionMemoryResult ??= measureFirstDecompressionMemory();
  return firstDecompressionMemoryResult;
}

export { runAdapterMemoryBenchmark, runBenchmark, runFirstDecompressionMemoryBenchmark };
