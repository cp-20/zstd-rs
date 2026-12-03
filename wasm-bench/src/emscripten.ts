// Emscripten 版 zstd のうち、wasm メモリも取得できる形で再輸出する。
//
// 公開 API の init は Module を返さないため、内部モジュールを直接使う。
// compress / decompress / Module が同じモジュールインスタンスを参照するよう、
// ここで一括して読み込む。
import { Module, waitInitialized } from "@bokuweb-internal/module";

// Emscripten の wasm の場所。初期化とサイズ計測の両方で使う。
const emscriptenWasmUrl = new URL(
  "../node_modules/@bokuweb/zstd-wasm/dist/web/zstd.wasm",
  import.meta.url,
).href;

/// Emscripten の wasm を初期化する。
export async function init(): Promise<void> {
  const initialize = Module.init;
  if (initialize === undefined) {
    throw new Error("Emscripten Module.init is not defined");
  }
  initialize(emscriptenWasmUrl);
  await waitInitialized();
}

export { compress } from "@bokuweb-internal/compress";
export { decompress } from "@bokuweb-internal/decompress";
export { Module } from "@bokuweb-internal/module";
export { emscriptenWasmUrl as EMSCRIPTEN_WASM_URL };
