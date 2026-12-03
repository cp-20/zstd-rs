//! 復号・圧縮で発生しうるエラーの定義。

use core::fmt;

/// 本クレートが返すエラー。
///
/// すべての variant は RFC 8878 に基づく検証失敗、もしくは
/// 本デコーダが対応しないパラメータを表す。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// 入力が途中で切れている
    UnexpectedEof,
    /// マジックナンバーが Zstandard / skippable フレームのどちらでもない
    BadMagicNumber,
    /// フレームヘッダが不正 (予約ビットが立っている等)
    BadFrameHeader,
    /// ブロックヘッダが不正 (予約ブロック種別やサイズ超過)
    BadBlockHeader,
    /// リテラルセクションが不正
    BadLiteralsSection,
    /// シーケンスセクションが不正
    BadSequencesSection,
    /// FSE テーブル記述が不正
    BadFseTable,
    /// Huffman テーブル記述が不正
    BadHuffmanTable,
    /// シーケンス実行時のオフセットが不正 (まだ復号していない位置を指す等)
    BadOffset,
    /// ビットストリームが正確に消費されなかった
    IncompleteBitstream,
    /// 内容チェックサムが一致しない
    ChecksumMismatch,
    /// 実際の復号サイズが Frame_Content_Size と一致しない
    FrameContentSizeMismatch,
    /// フレームが要求するウィンドウサイズが本デコーダの上限を超えている
    WindowTooLarge,
    /// 展開後のデータが呼び出し側が指定した上限を超えている
    OutputTooLarge,
    /// フレームが要求する辞書と、渡された辞書の ID が一致しない
    DictionaryMismatch,
    /// 整形済み辞書の表やリピートオフセットが壊れている
    BadDictionary,
    /// 入力が空
    EmptyInput,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // エラーメッセージは英語で書く (規約)
        let message = match self {
            Self::UnexpectedEof => "unexpected end of input",
            Self::BadMagicNumber => "bad magic number",
            Self::BadFrameHeader => "bad frame header",
            Self::BadBlockHeader => "bad block header",
            Self::BadLiteralsSection => "bad literals section",
            Self::BadSequencesSection => "bad sequences section",
            Self::BadFseTable => "bad FSE table description",
            Self::BadHuffmanTable => "bad Huffman table description",
            Self::BadOffset => "bad offset in sequence execution",
            Self::IncompleteBitstream => "bitstream was not consumed exactly",
            Self::ChecksumMismatch => "content checksum mismatch",
            Self::FrameContentSizeMismatch => "decoded size does not match frame content size",
            Self::WindowTooLarge => "required window size exceeds the decoder limit",
            Self::OutputTooLarge => "decoded output exceeds the limit",
            Self::DictionaryMismatch => "dictionary id does not match the frame",
            Self::BadDictionary => "invalid dictionary",
            Self::EmptyInput => "input is empty",
        };
        f.write_str(message)
    }
}

// core の Error トレイトだけを実装する。std の Error はこれを
// 再エクスポートしたものなので、std を使う利用者からも同じ型として見える
impl core::error::Error for Error {}
