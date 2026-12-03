//! error モジュールの単体テスト。
//!
//! エラーメッセージの整形がパニックせず、内容が分かることと、
//! エラー型が `core::error::Error` として扱えることを確認する。

use shiguredo_zstd::error::Error;

#[test]
fn formats_messages_without_panic() {
    // 主要な variant のメッセージを確認する (全列挙は冗長なので代表だけ)
    assert_eq!(Error::EmptyInput.to_string(), "input is empty");
    assert_eq!(
        Error::ChecksumMismatch.to_string(),
        "content checksum mismatch"
    );
    assert_eq!(
        Error::DictionaryMismatch.to_string(),
        "dictionary id does not match the frame"
    );
    assert_eq!(Error::BadDictionary.to_string(), "invalid dictionary");
    // Debug 経由でも整形できること
    assert!(format!("{:?}", Error::BadOffset).contains("BadOffset"));
}

#[test]
fn implements_core_error_and_works_as_std_error() {
    // core の Error トレイトを実装していること
    fn require_core_error<T: core::error::Error>() {}
    require_core_error::<Error>();

    // std の Error は core の Error の再エクスポートなので、
    // std を使う利用者からも同じ型として扱える
    let error = Error::ChecksumMismatch;
    let as_std: &dyn std::error::Error = &error;
    assert_eq!(as_std.to_string(), "content checksum mismatch");

    // Box に入れて返すような使い方もできる
    let boxed: Box<dyn std::error::Error> = Box::new(error);
    assert!(boxed.source().is_none());
}
