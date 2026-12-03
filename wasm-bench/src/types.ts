export interface CompressionMeasurement {
  name: string;
  mibPerSecond: number;
  ratio: number;
}

export interface DecompressionMeasurement {
  name: string;
  mibPerSecond: number;
}

/// wasm 線形メモリを観測した計測段階。
export interface MemoryPhaseSample {
  /// 計測の段階を表す名前
  phase: string;
  /// 復号ウォームアップを実行した実装名。ウォームアップ以外の段階では null
  adapterName: string | null;
  /// 復号ウォームアップの反復番号 (1 始まり)。ウォームアップ以外の段階では null
  warmupIteration: number | null;
  /// wasm 線形メモリサイズ (バイト)
  wasmMemoryBytes: number;
}

/// zstd-rs の初手復号だけを独立したページで測った結果。
export interface FirstDecompressionMemoryResult {
  /// 共通フレームを作った直後 (復号前) の wasm メモリサイズ (バイト)
  wasmMemoryBytesBefore: number;
  /// zstd-rs で初手復号した後の wasm メモリサイズ (バイト)
  wasmMemoryBytesAfter: number;
  /// 復号した共通フレームのバイト数
  compressedBytes: number;
  /// 復号結果のバイト数
  decompressedBytes: number;
  /// 復号結果が元のコーパスと完全に一致したか
  outputsMatch: boolean;
}

export interface FileResult {
  file: string;
  bytes: number;
  compression: CompressionMeasurement[];
  decompression: DecompressionMeasurement[];
}

export interface AggregateMeasurement {
  name: string;
  compressMibPerSecond: number;
  compressRatio: number;
  decompressMibPerSecond: number | null;
}

export interface AdapterMemoryResult {
  name: string;
  /// その実装だけを動かしたときの wasm メモリサイズ (バイト)
  wasmMemoryBytes: number;
  /// 共通フレーム作成直後・6 ファイル圧縮後・集約復号後の wasm 線形メモリ
  memoryPhases: MemoryPhaseSample[];
}

export interface BenchmarkResult {
  files: FileResult[];
  aggregate: AggregateMeasurement[];
  versions: {
    zstdRs: string;
    emscripten: string;
    ruzstd: string;
  };
  wasmLoadMilliseconds: {
    zstdRs: number;
    emscripten: number;
  };
  /// 計測終了時点の wasm メモリサイズ (バイト)
  wasmMemoryBytes: number;
  /// ファイル計測後と集約復号の各ウォームアップ後の wasm 線形メモリ
  memoryPhases: MemoryPhaseSample[];
  /// Emscripten モジュールの wasm メモリサイズ (バイト)
  emscriptenMemoryBytes: number;
  /// wasm バイナリのサイズ (バイト)
  wasmBinaryBytes: {
    zstdRs: number;
    emscripten: number;
  };
}
