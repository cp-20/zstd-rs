//! 辞書の読み込み。
//!
//! Zstandard は辞書を圧縮データには含めず、別途渡す
//! (RFC 8878 Section 5)。`zstd --train` が作る整形済み辞書 (マジックナンバー、
//! エントロピー表、リピートオフセット、内容) と、8 バイト未満を含む
//! 生の内容辞書を読み込む。リピートオフセットの上限は RFC では
//! 辞書全体のサイズ未満だが、v1.6.0 は内容のサイズ以下かつ 0 でないことを
//! 要求するため、その判定に合わせている。RFC は生の内容辞書を 8 バイト以上と
//! するが、8 バイト未満も生の内容辞書として受け入れる (v1.6.0 と同じ)。

use alloc::vec::Vec;

use crate::error::Error;
use crate::fse::{self, FseTable};
use crate::huffman::{self, HuffmanTable};

/// 整形済み辞書のマジックナンバー (RFC 8878 Section 5)。
const DICTIONARY_MAGIC: u32 = 0xEC30_A437;

/// リテラル長コードの最大値 (RFC 8878 Section 3.1.1.3.2.1.1)。
const MAX_LITERALS_LENGTH_CODE: usize = 35;
/// 一致長コードの最大値。
const MAX_MATCH_LENGTH_CODE: usize = 52;
/// オフセットコードの最大値。参照デコーダが対応する上限に合わせる。
const MAX_OFFSET_CODE: usize = 31;

/// フレームの初期状態に使う辞書。
///
/// 生の内容辞書はエントロピー表を持たず、内容だけが「過去」になる。
/// 整形済み辞書は Huffman 表、FSE 表、リピートオフセットも持つ。
#[derive(Debug, Clone)]
pub struct Dictionary {
    /// 辞書 ID。生の内容辞書と、ID 欄が 0 の辞書は 0
    id: u32,
    /// シーケンスが参照する内容 (整形済み辞書ではヘッダを除いた末尾)
    content: Vec<u8>,
    /// リテラル用 Huffman 表。整形済み辞書だけが持つ
    huffman_table: Option<HuffmanTable>,
    /// オフセットコードの FSE 表
    offset_table: Option<FseTable>,
    /// 一致長コードの FSE 表
    match_length_table: Option<FseTable>,
    /// リテラル長コードの FSE 表
    literals_length_table: Option<FseTable>,
    /// Repeated_Offset1 / 2 / 3 の初期値
    repeat_offsets: [u64; 3],
}

impl Dictionary {
    /// 辞書バイト列を読む。
    ///
    /// 8 バイト未満、またはマジックナンバーが一致しない列は生の内容辞書として
    /// 全体を内容にする (v1.6.0 の `ZSTD_decompress_insertDictionary`)。
    /// 整形済み辞書の表やリピートオフセットが壊れている場合は
    /// [`Error::BadDictionary`] を返す。
    pub fn parse(data: &[u8]) -> Result<Self, Error> {
        if data.len() < 8 {
            return Ok(Self::raw(data));
        }
        let magic = u32::from_le_bytes(data[0..4].try_into().expect("input has at least 8 bytes"));
        if magic != DICTIONARY_MAGIC {
            return Ok(Self::raw(data));
        }
        Self::parse_formatted(data)
    }

    /// 辞書 ID を返す。生の内容辞書は 0。
    pub fn id(&self) -> u32 {
        self.id
    }

    /// シーケンスが「過去」として参照する内容を返す。
    pub fn content(&self) -> &[u8] {
        &self.content
    }

    /// フレーム開始時のリピートオフセットを返す。
    pub(crate) fn repeat_offsets(&self) -> [u64; 3] {
        self.repeat_offsets
    }

    /// 整形済み辞書の Huffman 表を返す。生の内容辞書は `None`。
    pub(crate) fn huffman_table(&self) -> Option<&HuffmanTable> {
        self.huffman_table.as_ref()
    }

    /// オフセットコードの初期 FSE 表を返す。
    pub(crate) fn offset_table(&self) -> Option<&FseTable> {
        self.offset_table.as_ref()
    }

    /// 一致長コードの初期 FSE 表を返す。
    pub(crate) fn match_length_table(&self) -> Option<&FseTable> {
        self.match_length_table.as_ref()
    }

    /// リテラル長コードの初期 FSE 表を返す。
    pub(crate) fn literals_length_table(&self) -> Option<&FseTable> {
        self.literals_length_table.as_ref()
    }

    /// 生の内容辞書を作る。リピートオフセットはフレームの既定値 {1, 4, 8}。
    fn raw(data: &[u8]) -> Self {
        let mut content = Vec::new();
        content.extend_from_slice(data);
        Self {
            id: 0,
            content,
            huffman_table: None,
            offset_table: None,
            match_length_table: None,
            literals_length_table: None,
            repeat_offsets: [1, 4, 8],
        }
    }

    /// 整形済み辞書を読む。`data` はマジックナンバーから始まる。
    fn parse_formatted(data: &[u8]) -> Result<Self, Error> {
        // マジックナンバーの次の 4 バイトが Dictionary_ID
        let id = u32::from_le_bytes(data[4..8].try_into().expect("input has at least 8 bytes"));
        let mut cursor = 8usize;

        // 表の並びは Huffman、オフセット、一致長、リテラル長
        // (RFC 8878 Section 5 / v1.6.0 ZSTD_loadDEntropy)
        let huffman = as_bad_dictionary(huffman::parse_tree_description(&data[cursor..]))?;
        cursor += huffman.consumed_bytes;
        let offset_table = read_fse_table(&data[cursor..], MAX_OFFSET_CODE, 8)?;
        cursor += offset_table.consumed;
        let match_length_table = read_fse_table(&data[cursor..], MAX_MATCH_LENGTH_CODE, 9)?;
        cursor += match_length_table.consumed;
        let literals_length_table = read_fse_table(&data[cursor..], MAX_LITERALS_LENGTH_CODE, 9)?;
        cursor += literals_length_table.consumed;

        if data.len() < cursor + 12 {
            return Err(Error::BadDictionary);
        }
        let content_size = data.len() - (cursor + 12);
        let mut repeat_offsets = [0u64; 3];
        for slot in &mut repeat_offsets {
            let rep = u32::from_le_bytes(
                data[cursor..cursor + 4]
                    .try_into()
                    .expect("at least 12 bytes remain"),
            );
            cursor += 4;
            // v1.6.0 は 0 と、内容サイズを超える値を壊れた辞書とする
            if rep == 0 || rep as usize > content_size {
                return Err(Error::BadDictionary);
            }
            *slot = u64::from(rep);
        }

        let mut content = Vec::new();
        content.extend_from_slice(&data[cursor..]);
        Ok(Self {
            id,
            content,
            huffman_table: Some(huffman.table),
            offset_table: Some(offset_table.table),
            match_length_table: Some(match_length_table.table),
            literals_length_table: Some(literals_length_table.table),
            repeat_offsets,
        })
    }
}

/// 辞書内の FSE 表記述を 1 つ読む。
fn read_fse_table(
    data: &[u8],
    max_symbol: usize,
    max_accuracy_log: u8,
) -> Result<ParsedFse, Error> {
    let (normalized, consumed) = as_bad_dictionary(fse::parse_normalized_counts(
        data,
        max_symbol,
        max_accuracy_log,
    ))?;
    let table = as_bad_dictionary(fse::build_decode_table(
        &normalized.probabilities,
        normalized.accuracy_log,
    ))?;
    Ok(ParsedFse { table, consumed })
}

/// 辞書の読み込み失敗はフレームのエラーと区別する。
fn as_bad_dictionary<T>(result: Result<T, Error>) -> Result<T, Error> {
    result.map_err(|_| Error::BadDictionary)
}

/// 辞書から読んだ FSE 表と、記述が消費したバイト数。
struct ParsedFse {
    table: FseTable,
    consumed: usize,
}
