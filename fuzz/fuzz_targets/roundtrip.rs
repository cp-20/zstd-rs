//! エンコード → 復号のラウンドトリップ・ファズターゲット。
//!
//! 任意バイト列を encode して decode で元に戻ることを確認する。
//! パニックや不一致があれば libFuzzer が停止する。

#![no_main]

use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Ok(compressed) = shiguredo_zstd::encoder::encode(data) else {
        // encode は入力によらず成功するはずだが、エラーでもパニックしない
        return;
    };
    let decoded = shiguredo_zstd::decoder::decode(&compressed)
        .expect("エンコード出力は必ず復号できるはず");
    assert_eq!(decoded, data, "ラウンドトリップで元データに戻らない");
});
