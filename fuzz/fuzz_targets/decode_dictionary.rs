//! 辞書あり復号のファズターゲット。
//!
//! 入力の先頭 64 バイトまでを辞書、残りをフレームとして、
//! 任意の辞書と任意のフレームの組み合わせでパニックしないことを確認する。

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let split = data.len().min(64);
    let (dictionary, frame) = data.split_at(split);
    let _ = shiguredo_zstd::decoder::decode_using_dictionary(frame, dictionary);
});
