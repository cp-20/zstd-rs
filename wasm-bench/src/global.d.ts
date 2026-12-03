import type {
  AdapterMemoryResult,
  BenchmarkResult,
  FirstDecompressionMemoryResult,
} from "./types.ts";

declare global {
  interface Window {
    runZstdBenchmark: () => Promise<BenchmarkResult>;
    runZstdAdapterMemoryBenchmark: (name: string) => Promise<AdapterMemoryResult>;
    runZstdFirstDecompressionMemoryBenchmark: () => Promise<FirstDecompressionMemoryResult>;
  }
}
