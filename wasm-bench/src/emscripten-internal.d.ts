// Emscripten の内部モジュールのうち、ベンチマークで使う部分だけを宣言する。
declare module "@bokuweb-internal/module" {
  export const Module: {
    readonly HEAPU8?: Uint8Array;
    readonly init?: (path: string) => void;
  };
  export function waitInitialized(): Promise<void>;
}

declare module "@bokuweb-internal/compress" {
  export function compress(data: Uint8Array, level?: number): Uint8Array;
}

declare module "@bokuweb-internal/decompress" {
  export function decompress(data: Uint8Array): Uint8Array;
}
