//! ベンチマーク用の zstd-rs WebAssembly バインディング。
//!
//! wasm-bindgen で `Uint8Array` を入出力する薄いラッパーである。
//! 圧縮・復号の実装は `shiguredo_zstd` 側にあり、ここではエラーを
//! JavaScript の例外へ変換するだけにしている。

#[cfg(feature = "compare-ruzstd")]
use ruzstd::{
    decoding::StreamingDecoder,
    encoding::{CompressionLevel, compress_to_vec},
    io::Read,
};
use wasm_bindgen::prelude::*;

/// 入力を Zstandard フレームへ圧縮する。
#[wasm_bindgen]
pub fn compress(input: &[u8]) -> Result<Vec<u8>, JsValue> {
    shiguredo_zstd::encoder::encode(input)
        .map_err(|error| JsValue::from_str(&format!("compression failed: {error}")))
}

/// Zstandard フレームを復号する。
#[wasm_bindgen]
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, JsValue> {
    shiguredo_zstd::decoder::decode(input)
        .map_err(|error| JsValue::from_str(&format!("decompression failed: {error}")))
}

// サイズ計測では辞書を使う操作も API に含める。

/// 辞書を使って入力を Zstandard フレームに圧縮する。
#[cfg(not(feature = "compare-ruzstd"))]
#[wasm_bindgen]
pub fn compress_using_dictionary(input: &[u8], dictionary: &[u8]) -> Result<Vec<u8>, JsValue> {
    shiguredo_zstd::encoder::encode_using_dictionary(input, dictionary)
        .map_err(|error| JsValue::from_str(&format!("compression failed: {error}")))
}

/// 圧縮時と同じ辞書を使って Zstandard フレームを復号する。
#[cfg(not(feature = "compare-ruzstd"))]
#[wasm_bindgen]
pub fn decompress_using_dictionary(input: &[u8], dictionary: &[u8]) -> Result<Vec<u8>, JsValue> {
    shiguredo_zstd::decoder::decode_using_dictionary(input, dictionary)
        .map_err(|error| JsValue::from_str(&format!("decompression failed: {error}")))
}

/// このバインディングのバージョンを返す。
#[cfg(feature = "compare-ruzstd")]
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 比較対象の ruzstd で、最も軽い設定として Fastest で圧縮する。
#[cfg(feature = "compare-ruzstd")]
#[wasm_bindgen]
pub fn compress_ruzstd(input: &[u8]) -> Vec<u8> {
    compress_to_vec(input, CompressionLevel::Fastest)
}

/// 比較対象の ruzstd で復号する。
#[cfg(feature = "compare-ruzstd")]
#[wasm_bindgen]
pub fn decompress_ruzstd(input: &[u8]) -> Result<Vec<u8>, JsValue> {
    let mut decoder = StreamingDecoder::new(input)
        .map_err(|error| JsValue::from_str(&format!("ruzstd header failed: {error}")))?;
    let mut output = Vec::new();
    decoder
        .read_to_end(&mut output)
        .map_err(|error| JsValue::from_str(&format!("ruzstd decompression failed: {error}")))?;
    Ok(output)
}

/// 比較対象の ruzstd のバージョンを返す。
#[cfg(feature = "compare-ruzstd")]
#[wasm_bindgen]
pub fn ruzstd_version() -> String {
    "0.9.1".to_string()
}
