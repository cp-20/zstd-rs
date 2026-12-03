//! decoder::decode のファズターゲット。
//!
//! 任意バイト列を入力してパニックしないことを確認する。
//! エラーが返ること自体は正常系である。

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    // パニックせず Ok / Err のどちらかで返ることだけを確認する
    let _ = shiguredo_zstd::decoder::decode(data);
});
