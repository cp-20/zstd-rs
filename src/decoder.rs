//! フレーム・ブロックの復号と公開 API。
//!
//! Zstandard フレーム (RFC 8878 Section 3.1.1) と skippable フレーム
//! (RFC 8878 Section 3.1.2) を復号し、エントロピー符号 (Section 4) と
//! 辞書 (Section 5) も扱う。
//!
//! 公開 API は 2 種類ある。
//!
//! - [`decode`]: 一括復号。入力全体を新しい `Vec` に展開する
//! - [`Decoder`]: バッファを使い回す復号器。追記先の `output` と
//!   追記バイト数の上限を指定でき、`output` が上限を超えて伸びることはない
//!
//! 設計上の方針:
//!
//! - 各フレームは独立しているため、マッチの参照先は同じフレーム内の
//!   既復号データと、渡された辞書の内容である。リングバッファは不要である
//! - 入力サイズ由来の値を使った事前割り当て (`Vec::with_capacity`) は行わない
//!   (破損入力による過大なメモリ確保を防ぐため。shiguredo-rust 規約)
//! - 辞書 (RFC 8878 Section 5) を使う場合は
//!   [`decode_using_dictionary`] / [`Decoder::decompress_using_dictionary`]
//!   に渡す。フレームの Dictionary_ID が 0 以外なのに辞書が無い、
//!   または ID が一致しない場合はエラーになる
//!
use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::bit_reader::BackwardBitReader;
use crate::dictionary::Dictionary;
use crate::error::Error;
use crate::fse::{self, FseTable};
use crate::huffman::{self, HuffmanTable};
use crate::xxhash;

/// Zstandard フレームのマジックナンバー (RFC 8878 Section 3.1.1)。
const FRAME_MAGIC: u32 = 0xFD2F_B528;
/// skippable フレームのマジックナンバー範囲 (RFC 8878 Section 3.1.2)。
const SKIPPABLE_MAGIC_MIN: u32 = 0x184D_2A50;
const SKIPPABLE_MAGIC_MAX: u32 = 0x184D_2A5F;
/// ブロックの最大サイズ (RFC 8878 Section 3.1.1.2.4)。
const BLOCK_MAX_SIZE: usize = 128 * 1024;
/// 出力バッファをまとめて確保する単位。
///
/// ブロックごとに細かく再確保すると、WebAssembly の線形メモリが
/// 拡張を繰り返して増えるため、ある程度の量をまとめて予約する。
const OUTPUT_RESERVE_CHUNK: usize = 4 * 1024 * 1024;
/// 本デコーダが許容するウィンドウサイズの上限。
///
/// RFC 8878 は Window_Descriptor で最大 2^41 + 7 * 2^38 までを許すが、
/// オフセットコードの実用上限 (31 ビット) と DoS 防止の観点から
/// 2^31 (2GB) までに制限する (デコーダは対応範囲を自由に決められる:
/// RFC 8878 Section 3.1.1.1.2)。
const MAX_WINDOW_SIZE: u64 = 1 << 31;

/// 相互運用のために推奨されるウィンドウサイズの上限。
///
/// RFC 8878 Section 3.1.1.1.2 は、デコーダが 8 MB まで対応し、エンコーダが
/// それより大きなウィンドウを要求しないことを推奨している。本クレートの
/// エンコーダはこれより小さい窓しか要求しない。Parquet のページを読むときは
/// [`Decoder::set_max_window_size`] にこの値を渡すと、それより大きな窓の
/// フレームを拒否できる。
pub const RECOMMENDED_MAX_WINDOW_SIZE: u64 = 8 * 1024 * 1024;

/// 4 ストリーム形式を使える最小のリテラル数
/// (RFC 8878 Section 3.1.1.3.1.6、Errata 7297 の訂正)。
const MIN_LITERALS_FOR_4_STREAMS: usize = 6;

/// リテラル長コードのベース値 (RFC 8878 Section 3.1.1.3.2.1.1 Table 16)。
const LITERALS_LENGTH_BASE: [u32; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, //
    16, 18, 20, 22, 24, 28, 32, 40, 48, 64, 128, 256, 512, 1024, 2048, 4096, //
    8192, 16384, 32768, 65536,
];

/// リテラル長コードの追加ビット数 (RFC 8878 Section 3.1.1.3.2.1.1 Table 16)。
const LITERALS_LENGTH_EXTRA_BITS: [u8; 36] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, //
    13, 14, 15, 16,
];

/// 一致長コードのベース値 (RFC 8878 Section 3.1.1.3.2.1.1 Table 17)。
const MATCH_LENGTH_BASE: [u32; 53] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, //
    19, 20, 21, 22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32, 33, 34, //
    35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027, 2051, //
    4099, 8195, 16387, 32771, 65539,
];

/// 一致長コードの追加ビット数 (RFC 8878 Section 3.1.1.3.2.1.1 Table 17)。
const MATCH_LENGTH_EXTRA_BITS: [u8; 53] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, //
    12, 13, 14, 15, 16,
];

/// リテラル長コードの最大値。
const MAX_LITERALS_LENGTH_CODE: usize = 35;
/// 一致長コードの最大値。
const MAX_MATCH_LENGTH_CODE: usize = 52;
/// オフセットコードの最大値。
///
/// RFC 8878 Section 3.1.1.3.2.1.1 は参照デコーダが 31 まで対応すると
/// 明記しており、これに合わせる (ウィンドウ上限 2^31 をカバーできる)。
const MAX_OFFSET_CODE: usize = 31;

/// シーケンス種別ごとの FSE テーブル仕様。
struct SequenceTableSpec {
    /// 最大コード値
    max_code: usize,
    /// FSE_Compressed モードの accuracy log 上限
    /// (RFC 8878 Section 3.1.1.3.2.1: LL/ML は 9、OF は 8)
    max_accuracy_log: u8,
    /// Predefined モードの既定分布 (RFC 8878 Section 3.1.1.3.2.2)
    default_distribution: &'static [i16],
    /// 既定分布の accuracy log
    default_accuracy_log: u8,
}

const LITERALS_LENGTH_TABLE_SPEC: SequenceTableSpec = SequenceTableSpec {
    max_code: MAX_LITERALS_LENGTH_CODE,
    max_accuracy_log: 9,
    default_distribution: &fse::LITERALS_LENGTH_DEFAULT_DISTRIBUTION,
    default_accuracy_log: 6,
};

const OFFSET_TABLE_SPEC: SequenceTableSpec = SequenceTableSpec {
    max_code: MAX_OFFSET_CODE,
    max_accuracy_log: 8,
    default_distribution: &fse::OFFSET_CODES_DEFAULT_DISTRIBUTION,
    default_accuracy_log: 5,
};

const MATCH_LENGTH_TABLE_SPEC: SequenceTableSpec = SequenceTableSpec {
    max_code: MAX_MATCH_LENGTH_CODE,
    max_accuracy_log: 9,
    default_distribution: &fse::MATCH_LENGTH_DEFAULT_DISTRIBUTION,
    default_accuracy_log: 6,
};

/// ブロック種別 (RFC 8878 Section 3.1.1.2.2 Table 10)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BlockType {
    Raw,
    Rle,
    Compressed,
}

impl BlockType {
    fn from_value(value: u32) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Rle),
            2 => Ok(Self::Compressed),
            _ => Err(Error::BadBlockHeader),
        }
    }
}

/// リテラルブロック種別 (RFC 8878 Section 3.1.1.3.1.1 Table 13)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiteralsBlockType {
    Raw,
    Rle,
    Compressed,
    Treeless,
}

impl LiteralsBlockType {
    fn from_value(value: u32) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Raw),
            1 => Ok(Self::Rle),
            2 => Ok(Self::Compressed),
            3 => Ok(Self::Treeless),
            _ => Err(Error::BadLiteralsSection),
        }
    }
}

/// シーケンス符号化モード (RFC 8878 Section 3.1.1.3.2.1 Table 15)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SequenceCompressionMode {
    Predefined,
    Rle,
    FseCompressed,
    Repeat,
}

impl SequenceCompressionMode {
    fn from_value(value: u32) -> Result<Self, Error> {
        match value {
            0 => Ok(Self::Predefined),
            1 => Ok(Self::Rle),
            2 => Ok(Self::FseCompressed),
            3 => Ok(Self::Repeat),
            _ => Err(Error::BadSequencesSection),
        }
    }
}

enum LiteralsSource {
    BlockSlice(usize, usize),
    Scratch(usize),
}

/// フレームヘッダの解析結果。
struct FrameHeader {
    /// ウィンドウサイズ (single segment の場合は Frame_Content_Size)
    window_size: u64,
    /// 宣言された辞書 ID (未指定なら None、0 は「辞書不要」の意味)
    dictionary_id: Option<u32>,
    /// 宣言された復号後サイズ (未指定なら None)
    content_size: Option<u64>,
    /// チェックサムの有無
    has_checksum: bool,
    /// ヘッダ全体のバイト数
    header_len: usize,
}

#[repr(C, align(8))]
#[derive(Debug, Clone, Copy)]
struct SeqEntry {
    base: u32,
    baseline: u16,
    extra_bits: u8,
    nb_bits: u8,
}

const SEQ_TABLE_CAP: usize = 1 << fse::MAX_ACCURACY_LOG;
const SEQ_TABLE_MASK: usize = SEQ_TABLE_CAP - 1;

const EMPTY_SEQ_ENTRY: SeqEntry = SeqEntry {
    base: 0,
    baseline: 0,
    extra_bits: 0,
    nb_bits: 0,
};

#[derive(Clone, Copy)]
enum SeqKind {
    LiteralsLength,
    Offset,
    MatchLength,
}

#[inline(always)]
fn make_seq_entry(
    kind: SeqKind,
    symbol: u8,
    baseline: u32,
    nb_bits: u8,
) -> Result<SeqEntry, Error> {
    let idx = usize::from(symbol);
    let (base, extra_bits) = match kind {
        SeqKind::LiteralsLength => {
            if idx > MAX_LITERALS_LENGTH_CODE {
                return Err(Error::BadSequencesSection);
            }
            (LITERALS_LENGTH_BASE[idx], LITERALS_LENGTH_EXTRA_BITS[idx])
        }
        SeqKind::Offset => {
            if idx > MAX_OFFSET_CODE {
                return Err(Error::BadSequencesSection);
            }
            (1u32 << idx, symbol)
        }
        SeqKind::MatchLength => {
            if idx > MAX_MATCH_LENGTH_CODE {
                return Err(Error::BadSequencesSection);
            }
            (MATCH_LENGTH_BASE[idx], MATCH_LENGTH_EXTRA_BITS[idx])
        }
    };
    Ok(SeqEntry {
        base,
        baseline: baseline as u16,
        extra_bits,
        nb_bits,
    })
}

#[derive(Debug)]
struct SeqTableBuf {
    entries: Option<Box<[SeqEntry; SEQ_TABLE_CAP]>>,
    accuracy_log: u8,
    valid: bool,
    is_predefined: bool,
}

const OFFSET_BASE: [u32; 32] = [
    1 << 0,
    1 << 1,
    1 << 2,
    1 << 3,
    1 << 4,
    1 << 5,
    1 << 6,
    1 << 7,
    1 << 8,
    1 << 9,
    1 << 10,
    1 << 11,
    1 << 12,
    1 << 13,
    1 << 14,
    1 << 15,
    1 << 16,
    1 << 17,
    1 << 18,
    1 << 19,
    1 << 20,
    1 << 21,
    1 << 22,
    1 << 23,
    1 << 24,
    1 << 25,
    1 << 26,
    1 << 27,
    1 << 28,
    1 << 29,
    1 << 30,
    1 << 31,
];

const OFFSET_EXTRA_BITS: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];

impl SeqTableBuf {
    fn new() -> Self {
        Self {
            entries: None,
            accuracy_log: 0,
            valid: false,
            is_predefined: false,
        }
    }

    fn reset(&mut self) {
        self.valid = false;
        self.is_predefined = false;
    }

    fn ensure_buf(&mut self) -> &mut [SeqEntry; SEQ_TABLE_CAP] {
        self.entries
            .get_or_insert_with(|| Box::new([EMPTY_SEQ_ENTRY; SEQ_TABLE_CAP]))
    }

    fn load_from_fse(&mut self, table: &FseTable, kind: SeqKind) -> Result<(), Error> {
        let len = table.entries.len();
        if len == 0 || len > SEQ_TABLE_CAP {
            return Err(Error::BadSequencesSection);
        }
        let buf = self.ensure_buf();
        for (i, entry) in table.entries.iter().enumerate() {
            if entry.baseline as usize + ((1usize << entry.nb_bits) - 1) >= len {
                return Err(Error::BadSequencesSection);
            }
            buf[i] = make_seq_entry(kind, entry.symbol, entry.baseline, entry.nb_bits)?;
        }
        self.accuracy_log = table.accuracy_log;
        self.valid = true;
        self.is_predefined = false;
        Ok(())
    }

    fn build_from_probs(
        &mut self,
        probabilities: &[i16],
        accuracy_log: u8,
        kind: SeqKind,
    ) -> Result<(), Error> {
        if !(fse::MIN_ACCURACY_LOG..=fse::MAX_ACCURACY_LOG).contains(&accuracy_log) {
            return Err(Error::BadFseTable);
        }
        let table_size = 1usize << accuracy_log;
        let (bases, extras, max_code): (&[u32], &[u8], usize) = match kind {
            SeqKind::LiteralsLength => (
                &LITERALS_LENGTH_BASE,
                &LITERALS_LENGTH_EXTRA_BITS,
                MAX_LITERALS_LENGTH_CODE,
            ),
            SeqKind::Offset => (&OFFSET_BASE, &OFFSET_EXTRA_BITS, MAX_OFFSET_CODE),
            SeqKind::MatchLength => (
                &MATCH_LENGTH_BASE,
                &MATCH_LENGTH_EXTRA_BITS,
                MAX_MATCH_LENGTH_CODE,
            ),
        };
        if probabilities.len() > 64 {
            return Err(Error::BadFseTable);
        }
        let mut total: i32 = 0;
        let mut nonzero = 0usize;
        let mut lowprob_count = 0usize;
        for (sym, &p) in probabilities.iter().enumerate() {
            if p == -1 {
                if sym > max_code {
                    return Err(Error::BadSequencesSection);
                }
                total += 1;
                nonzero += 1;
                lowprob_count += 1;
            } else if p > 0 {
                if sym > max_code {
                    return Err(Error::BadSequencesSection);
                }
                total += i32::from(p);
                nonzero += 1;
            } else if p < -1 {
                return Err(Error::BadFseTable);
            }
        }
        if total != table_size as i32 || nonzero < 2 {
            return Err(Error::BadFseTable);
        }
        let mut symbols_at = [0u8; SEQ_TABLE_CAP];
        let mut symbol_next = [0u32; 64];
        let boundary = table_size - lowprob_count;
        let mut next_reserved = table_size;
        for (symbol, &p) in probabilities.iter().enumerate() {
            if p == -1 {
                next_reserved -= 1;
                symbols_at[next_reserved] = symbol as u8;
                symbol_next[symbol] = 1;
            } else if p > 0 {
                symbol_next[symbol] = u32::from(p as u16);
            }
        }
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        let mask = table_size - 1;
        let mut position = 0usize;
        if lowprob_count == 0 {
            for (symbol, &p) in probabilities.iter().enumerate() {
                let s = symbol as u8;
                for _ in 0..p.max(0) {
                    symbols_at[position] = s;
                    position = (position + step) & mask;
                }
            }
        } else {
            for (symbol, &p) in probabilities.iter().enumerate() {
                let s = symbol as u8;
                for _ in 0..p.max(0) {
                    symbols_at[position] = s;
                    loop {
                        position = (position + step) & mask;
                        if position < boundary {
                            break;
                        }
                    }
                }
            }
        }
        let buf = self.ensure_buf();
        let log_u32 = u32::from(accuracy_log);
        let ts_u32 = table_size as u32;
        for (dst, &symbol) in buf[..table_size]
            .iter_mut()
            .zip(symbols_at[..table_size].iter())
        {
            let sym_idx = usize::from(symbol);
            let next = symbol_next[sym_idx & 63];
            symbol_next[sym_idx & 63] = next + 1;
            let highbit = 31 - next.leading_zeros();
            let nb_bits = log_u32 - highbit;
            let baseline = (next << nb_bits) - ts_u32;
            *dst = SeqEntry {
                base: bases[sym_idx],
                baseline: baseline as u16,
                extra_bits: extras[sym_idx],
                nb_bits: nb_bits as u8,
            };
        }
        self.accuracy_log = accuracy_log;
        self.valid = true;
        Ok(())
    }

    /// シーケンス用 FSE テーブルを構築 (または既存のものを再利用) する。
    ///
    /// `cursor` はテーブル記述の読み出し位置で、消費したぶん進める。
    fn prepare(
        &mut self,
        mode: SequenceCompressionMode,
        cursor: &mut usize,
        section: &[u8],
        spec: &SequenceTableSpec,
        kind: SeqKind,
    ) -> Result<(), Error> {
        match mode {
            SequenceCompressionMode::Predefined => {
                if !self.valid || !self.is_predefined {
                    self.build_from_probs(
                        spec.default_distribution,
                        spec.default_accuracy_log,
                        kind,
                    )?;
                    self.is_predefined = true;
                }
                Ok(())
            }
            SequenceCompressionMode::Rle => {
                if *cursor >= section.len() {
                    return Err(Error::UnexpectedEof);
                }
                let symbol = section[*cursor];
                *cursor += 1;
                if usize::from(symbol) > spec.max_code {
                    return Err(Error::BadSequencesSection);
                }
                let entry = make_seq_entry(kind, symbol, 0, 0)?;
                let buf = self.ensure_buf();
                buf[0] = entry;
                self.accuracy_log = 0;
                self.valid = true;
                self.is_predefined = false;
                Ok(())
            }
            SequenceCompressionMode::FseCompressed => {
                let mut probs = [0i16; 64];
                let (len, accuracy_log, consumed) = fse::parse_normalized_counts_into(
                    &section[*cursor..],
                    spec.max_code,
                    spec.max_accuracy_log,
                    &mut probs,
                )?;
                *cursor += consumed;
                self.build_from_probs(&probs[..len], accuracy_log, kind)?;
                self.is_predefined = false;
                Ok(())
            }
            SequenceCompressionMode::Repeat => {
                if !self.valid {
                    return Err(Error::BadSequencesSection);
                }
                Ok(())
            }
        }
    }

    #[inline(always)]
    fn entries(&self) -> &[SeqEntry; SEQ_TABLE_CAP] {
        self.entries.as_deref().expect("validated sequence table")
    }
}

#[inline(always)]
fn extract_top(bits: u64, nb: u32) -> u64 {
    (bits >> 1) >> (63 - nb)
}

/// Zstandard データの復号器。
///
/// 内部のスクラッチバッファを使い回すため、繰り返し復号する場合は
/// 同じ復号器を使うとよい。フレーム内の状態 (Huffman テーブルや
/// FSE テーブル、リピートオフセット) はフレーム境界でリセットされる
/// (フレームは互いに独立であるため)。
///
/// ウィンドウサイズの上限は [`Decoder::set_max_window_size`] で絞れる。
/// 悪意のある入力が過大なメモリを要求することを防ぐために使う。
#[derive(Debug)]
pub struct Decoder {
    /// リテラル用スクラッチバッファ (ブロックごとに再利用)
    literals: Vec<u8>,
    /// 許容するウィンドウサイズの上限
    max_window_size: u64,
    /// 現在処理中のフレームのウィンドウサイズ (フレーム開始時に設定)
    window_size: u64,
    /// Treeless モードで再利用する Huffman テーブル (フレームごとにリセット)
    huffman_table: Option<HuffmanTable>,
    /// Repeat モードで再利用する FSE テーブル (nb_sequences > 0 のブロック更新)
    ll_table: SeqTableBuf,
    of_table: SeqTableBuf,
    ml_table: SeqTableBuf,
    /// 直近使用オフセット (Repeated_Offset1 / 2 / 3)
    repeat_offsets: [u64; 3],
}

impl Default for Decoder {
    fn default() -> Self {
        Self::new()
    }
}

impl Decoder {
    /// 復号器を作る。
    pub fn new() -> Self {
        Self {
            literals: Vec::new(),
            max_window_size: MAX_WINDOW_SIZE,
            window_size: 0,
            huffman_table: None,
            ll_table: SeqTableBuf::new(),
            of_table: SeqTableBuf::new(),
            ml_table: SeqTableBuf::new(),
            repeat_offsets: [1, 4, 8],
        }
    }

    /// 許容するウィンドウサイズの上限を設定する。
    ///
    /// これより大きなウィンドウサイズを要求するフレームは
    /// [`Error::WindowTooLarge`] で拒否される。設定値が内部実装の上限を
    /// 超える場合は、内部実装の上限を適用する。
    pub fn set_max_window_size(&mut self, max_window_size: u64) {
        self.max_window_size = max_window_size;
    }

    /// 0 個以上の完全な Zstandard フレームを展開して `output` の末尾へ追記する。
    ///
    /// 複数のフレームがある場合は展開結果を順に連結する (RFC 8878 Section 3.1)。
    /// skippable フレームは読み飛ばす (RFC 8878 Section 3.1.2)。
    ///
    /// `max_output_size` は追記するバイト数の合計の上限である。入力が壊れていたり
    /// 悪意のあるものだったりしても、`output` が呼び出し前の長さから
    /// `max_output_size` バイトを超えて伸びることはない (ブロック単位で
    /// 展開結果を確かめてから追記するため)。展開中に使うメモリは、これとは別に
    /// ウィンドウサイズの上限、128 KB 以下のブロックとリテラルの作業領域、
    /// および `output` の容量 (4 MiB 単位で予約することがある) である。
    ///
    /// エラーを返した場合、`output` は呼び出し前の内容に戻る。
    pub fn decompress(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        max_output_size: usize,
    ) -> Result<(), Error> {
        self.decompress_using_dictionary(input, output, max_output_size, None)
    }

    /// [`Self::decompress`] と同じだが、辞書を使って展開する。
    ///
    /// 連続するフレームはすべて同じ辞書を使う。各フレームの開始時に
    /// 辞書のエントロピー表とリピートオフセットへ戻す
    /// (フレームは互いに独立であるため)。
    /// Dictionary_ID が 0 以外のフレームは、辞書の ID と一致しなければならない
    /// (v1.6.0 の `ZSTD_decompressFrame` と同じ判定)。
    /// ID が 0、またはフィールド自体が無いフレームは、辞書があってもなくても
    /// 復号できる。
    pub fn decompress_using_dictionary(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        max_output_size: usize,
        dictionary: Option<&Dictionary>,
    ) -> Result<(), Error> {
        let start = output.len();
        let result = self.decompress_frames(input, output, start, max_output_size, dictionary);
        if result.is_err() {
            // 途中まで追記した分を捨て、呼び出し前の内容に戻す
            output.truncate(start);
        }
        result
    }

    /// 連続するフレームを順に展開して `output` へ追記する。
    ///
    /// `start` は呼び出し前の `output` の長さであり、追記したバイト数の
    /// 上限検証に使う。エラー時に `output` を元へ戻すのは呼び出し側の責務である。
    fn decompress_frames(
        &mut self,
        mut input: &[u8],
        output: &mut Vec<u8>,
        start: usize,
        max_output_size: usize,
        dictionary: Option<&Dictionary>,
    ) -> Result<(), Error> {
        while !input.is_empty() {
            let consumed =
                self.decode_one_frame(output, input, start, max_output_size, dictionary)?;
            input = &input[consumed..];
        }
        Ok(())
    }

    /// 入力先頭から 1 フレーム (または skippable フレーム) を復号する。
    /// 消費したバイト数を返す。
    fn decode_one_frame(
        &mut self,
        output: &mut Vec<u8>,
        input: &[u8],
        start: usize,
        max_output_size: usize,
        dictionary: Option<&Dictionary>,
    ) -> Result<usize, Error> {
        if input.len() < 4 {
            return Err(Error::UnexpectedEof);
        }
        let magic = u32::from_le_bytes(input[0..4].try_into().expect("input has at least 4 bytes"));
        if (SKIPPABLE_MAGIC_MIN..=SKIPPABLE_MAGIC_MAX).contains(&magic) {
            return skip_frame(input);
        }
        if magic != FRAME_MAGIC {
            return Err(Error::BadMagicNumber);
        }
        // マッチの参照範囲とチェックサムの計算範囲はフレームごとに独立なので
        // フレームの開始位置を別に管理する
        let frame_start = output.len();
        let consumed = self.decode_frame(
            &input[4..],
            output,
            frame_start,
            start,
            max_output_size,
            dictionary,
        )?;
        // マジックナンバー分も消費バイト数に含める
        Ok(4 + consumed)
    }

    /// Zstandard フレーム 1 つを復号する。`input` はマジックナンバーの後ろから。
    /// 消費したバイト数を返す。
    ///
    /// `frame_start` はこのフレームの出力開始位置で、チェックサムの計算範囲と
    /// マッチの参照範囲 (フレーム内の既復号データ) を特定するために使う。
    /// `start` は `decompress` 呼び出し時の `output` の長さで、
    /// 追記バイト数の上限検証に使う。
    fn decode_frame(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        frame_start: usize,
        start: usize,
        max_output_size: usize,
        dictionary: Option<&Dictionary>,
    ) -> Result<usize, Error> {
        let header = parse_frame_header(input, self.max_window_size)?;
        // Dictionary_ID が 0 以外なら、渡された辞書の ID と一致させる
        // (v1.6.0 lib/decompress/zstd_decompress.c の dictionary_wrong 判定)。
        // 0 は「辞書の要否も ID も未指定」なので、辞書があってもエラーにしない
        let frame_dictionary_id = header.dictionary_id.unwrap_or(0);
        if frame_dictionary_id != 0
            && dictionary.is_none_or(|dict| dict.id() != frame_dictionary_id)
        {
            return Err(Error::DictionaryMismatch);
        }
        // 宣言された展開サイズが上限を超えているなら復号前に拒否する
        if header
            .content_size
            .is_some_and(|size| size > max_output_size as u64)
        {
            return Err(Error::OutputTooLarge);
        }

        // フレーム内の状態を初期化する
        // (Huffman テーブルと FSE テーブルはフレーム内の直前のブロックから
        //  引き継ぐ。フレームは互いに独立なので、フレーム開始時に初期化する)
        self.window_size = header.window_size;
        // フレーム開始時の表とリピートオフセットは辞書から取る。
        // 辞書が無ければ RFC 8878 Section 3.1.1.5 の既定値 {1, 4, 8}
        if let Some(dictionary) = dictionary {
            self.huffman_table = dictionary.huffman_table().cloned();
            if let Some(t) = dictionary.literals_length_table() {
                self.ll_table.load_from_fse(t, SeqKind::LiteralsLength)?;
            } else {
                self.ll_table.reset();
            }
            if let Some(t) = dictionary.offset_table() {
                self.of_table.load_from_fse(t, SeqKind::Offset)?;
            } else {
                self.of_table.reset();
            }
            if let Some(t) = dictionary.match_length_table() {
                self.ml_table.load_from_fse(t, SeqKind::MatchLength)?;
            } else {
                self.ml_table.reset();
            }
            self.repeat_offsets = dictionary.repeat_offsets();
        } else {
            self.huffman_table = None;
            self.ll_table.reset();
            self.of_table.reset();
            self.ml_table.reset();
            self.repeat_offsets = [1, 4, 8];
        }

        let mut cursor = header.header_len;
        let mut decoded_size: u64 = 0;
        let block_max = block_maximum_size(&header);
        let mut logical_len = output.len();
        loop {
            if input.len() < cursor + 3 {
                return Err(Error::UnexpectedEof);
            }
            let header_bytes: [u8; 3] = input[cursor..cursor + 3]
                .try_into()
                .expect("3-byte read must succeed");
            cursor += 3;
            let block_header = u32::from(header_bytes[0])
                | u32::from(header_bytes[1]) << 8
                | u32::from(header_bytes[2]) << 16;
            let is_last = block_header & 1 == 1;
            let block_type = BlockType::from_value((block_header >> 1) & 3)?;
            let block_size = (block_header >> 3) as usize;
            if block_size > block_max {
                // 圧縮サイズ・展開サイズ双方に Block_Maximum_Size が課される
                // (RFC 8878 Section 3.1.1.2.4)
                return Err(Error::BadBlockHeader);
            }

            // ブロックは output へ直接展開する。上限とブロックサイズは
            // バイトを追記する前に確かめる。
            let block_start = logical_len;
            let remaining_limit = max_output_size.saturating_sub(logical_len - start);
            // ブロックの最大展開サイズはプロトコル上の定数なので、
            // 入力由来のサイズを信頼せずに一定量ずつ確保する。
            // reserve_exact で倍々成長を避け、ピークメモリを抑える。
            // ブロックサイズが 0 のフレーム (空の内容など) では確保しない。
            if block_max > 0 {
                let slack = if matches!(block_type, BlockType::Compressed) {
                    32
                } else {
                    0
                };
                let max_vec_bytes = isize::MAX as usize;
                let min_needed = block_max.min(remaining_limit).saturating_add(slack);
                if output.capacity().saturating_sub(logical_len) < min_needed {
                    let reserve_span = OUTPUT_RESERVE_CHUNK
                        .max(block_max.saturating_add(slack))
                        .min(remaining_limit.saturating_add(slack));
                    let target_cap = logical_len.saturating_add(reserve_span).min(max_vec_bytes);
                    if output.capacity() < target_cap {
                        output.reserve_exact(target_cap - output.len());
                    }
                }
            }
            match block_type {
                BlockType::Raw => {
                    if input.len() < cursor + block_size {
                        return Err(Error::UnexpectedEof);
                    }
                    if logical_len - start + block_size > max_output_size {
                        return Err(Error::OutputTooLarge);
                    }
                    let next_len = logical_len + block_size;
                    if output.len() < next_len {
                        output.resize(next_len, 0);
                    }
                    output[logical_len..next_len]
                        .copy_from_slice(&input[cursor..cursor + block_size]);
                    logical_len = next_len;
                    cursor += block_size;
                }
                BlockType::Rle => {
                    if input.len() < cursor + 1 {
                        return Err(Error::UnexpectedEof);
                    }
                    let byte = input[cursor];
                    cursor += 1;
                    if logical_len - start + block_size > max_output_size {
                        return Err(Error::OutputTooLarge);
                    }
                    let next_len = logical_len + block_size;
                    if output.len() < next_len {
                        output.resize(next_len, 0);
                    }
                    output[logical_len..next_len].fill(byte);
                    logical_len = next_len;
                }
                BlockType::Compressed => {
                    if input.len() < cursor + block_size {
                        return Err(Error::UnexpectedEof);
                    }
                    let block = &input[cursor..cursor + block_size];
                    cursor += block_size;
                    let decoded_before = decoded_size;
                    self.decode_compressed_block(
                        block,
                        decoded_before,
                        frame_start,
                        block_start,
                        start,
                        max_output_size,
                        block_max,
                        output,
                        &mut logical_len,
                        dictionary,
                    )?;
                }
            }
            let block_decoded = logical_len - block_start;
            if block_decoded > block_max {
                return Err(Error::BadBlockHeader);
            }
            decoded_size += block_decoded as u64;
            if is_last {
                break;
            }
        }
        output.truncate(logical_len);

        // チェックサム検証 (RFC 8878 Section 3.1.1)
        if header.has_checksum {
            if input.len() < cursor + 4 {
                return Err(Error::UnexpectedEof);
            }
            let expected = u32::from_le_bytes(
                input[cursor..cursor + 4]
                    .try_into()
                    .expect("4-byte read must succeed"),
            );
            cursor += 4;
            let hash = xxhash::xxh64(&output[frame_start..]);
            if (hash as u32) != expected {
                return Err(Error::ChecksumMismatch);
            }
        }

        // Frame_Content_Size との一致検証
        if header
            .content_size
            .is_some_and(|expected| decoded_size != expected)
        {
            return Err(Error::FrameContentSizeMismatch);
        }

        Ok(cursor)
    }
}

/// skippable フレームを読み飛ばす (RFC 8878 Section 3.1.2)。
fn skip_frame(input: &[u8]) -> Result<usize, Error> {
    if input.len() < 8 {
        return Err(Error::UnexpectedEof);
    }
    let size = u32::from_le_bytes(input[4..8].try_into().expect("input has at least 8 bytes"));
    // マジックナンバー + サイズ + ユーザデータ。Frame_Size は u32 なので
    // u64 で加算し、32 ビット環境でも折り返さないようにする。
    let total = 8u64 + u64::from(size);
    if (input.len() as u64) < total {
        return Err(Error::UnexpectedEof);
    }
    Ok(total as usize)
}

/// 圧縮データ全体 (1 以上のフレームの連結) を一括で復号する。
///
/// 入力は完全なフレーム列でなければならない。末尾に解釈できない
/// データが残っていた場合は、その先頭がマジックナンバーでないため
/// [`Error::BadMagicNumber`] か [`Error::UnexpectedEof`] を返す。
/// 入力が空の場合は [`Error::EmptyInput`] を返す。
///
/// メモリ使用量を厳密に管理したい場合は [`Decoder::decompress`] を使うこと。
///
/// # Examples
///
/// ```
/// use shiguredo_zstd::decoder;
///
/// let compressed: &[u8] = &[
///     0x28, 0xB5, 0x2F, 0xFD, 0x24, 0x05, 0x29, 0x00, 0x00, 0x68, 0x65, 0x6C,
///     0x6C, 0x6F, 0xA3, 0x6D, 0x9F, 0x88,
/// ];
/// let decoded = decoder::decode(compressed).expect("復号できる");
/// assert_eq!(decoded, b"hello");
/// ```
pub fn decode(input: &[u8]) -> Result<Vec<u8>, Error> {
    if input.is_empty() {
        return Err(Error::EmptyInput);
    }
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    decoder.decompress(input, &mut output, usize::MAX)?;
    Ok(output)
}

/// 辞書を使って圧縮データ全体を一括で復号する。
///
/// `dictionary` は生の内容辞書でも、`zstd --train` の整形済み辞書でもよい。
/// 空の入力は [`decode`] と同じくエラーになる。
///
/// # Examples
///
/// ```
/// use shiguredo_zstd::{decoder, encoder};
///
/// let dictionary = b"hello dictionary content";
/// let compressed =
///     encoder::encode_using_dictionary(b"hello dictionary content!!", dictionary)
///         .expect("圧縮できる");
/// let decoded = decoder::decode_using_dictionary(&compressed, dictionary).expect("復号できる");
/// assert_eq!(decoded, b"hello dictionary content!!");
/// ```
pub fn decode_using_dictionary(input: &[u8], dictionary: &[u8]) -> Result<Vec<u8>, Error> {
    if input.is_empty() {
        return Err(Error::EmptyInput);
    }
    let dictionary = Dictionary::parse(dictionary)?;
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    decoder.decompress_using_dictionary(input, &mut output, usize::MAX, Some(&dictionary))?;
    Ok(output)
}

/// ブロック開始時点で参照できる辞書の内容を返す。
///
/// v1.6.0 の `ZSTD_checkContinuity` は、そのフレームで既に
/// `Window_Size` 以上を展開し終えたあとで外部辞書を窓から外す。
/// ブロックの途中では可視範囲を変えない。展開量が 0 の最初のブロックでは
/// 辞書全体が有効である。
///
/// RFC 8878 Section 5 は各マッチ時点の展開量が `Window_Size` 以下なら辞書を
/// 参照できるとするため、ちょうど `Window_Size` のときの可否が仕様と異なる。
/// ここでは v1.6.0 の逐次復号の境界に合わせている。
fn visible_dictionary_content(
    dictionary: Option<&Dictionary>,
    produced: u64,
    window_size: u64,
) -> &[u8] {
    let Some(dictionary) = dictionary else {
        return &[];
    };
    if produced > 0 && produced >= window_size {
        &[]
    } else {
        dictionary.content()
    }
}

/// Block_Maximum_Size を計算する (RFC 8878 Section 3.1.1.2.4)。
///
/// Window_Size と 128 KB の小さい方。single segment フレームでは
/// Window_Size = Frame_Content_Size である。
fn block_maximum_size(header: &FrameHeader) -> usize {
    usize::try_from(header.window_size.min(u64::from(BLOCK_MAX_SIZE as u32)))
        .expect("Block_Maximum_Size fits in usize")
}

/// フレームヘッダをパースする (RFC 8878 Section 3.1.1.1)。
///
/// `max_window_size` は呼び出し側が許容するウィンドウサイズの上限で、
/// これを超えるフレームは [`Error::WindowTooLarge`] で拒否する。
fn parse_frame_header(input: &[u8], max_window_size: u64) -> Result<FrameHeader, Error> {
    if input.is_empty() {
        return Err(Error::UnexpectedEof);
    }
    let descriptor = input[0];
    let fcs_flag = descriptor >> 6;
    let single_segment = (descriptor >> 5) & 1 == 1;
    // bit 4 は未使用 (解釈しない)
    // bit 3 は予約ビット: 0 でなければならない (RFC 8878 Section 3.1.1.1.1.4)
    if (descriptor >> 3) & 1 == 1 {
        return Err(Error::BadFrameHeader);
    }
    let has_checksum = (descriptor >> 2) & 1 == 1;
    let did_flag = usize::from(descriptor & 3);
    let did_field_size: usize = [0, 1, 2, 4][did_flag];

    let fcs_field_size: usize = match fcs_flag {
        0 => {
            if single_segment {
                1
            } else {
                0
            }
        }
        1 => 2,
        2 => 4,
        _ => 8,
    };

    let window_descriptor_len = usize::from(!single_segment);
    let header_len = 1 + window_descriptor_len + did_field_size + fcs_field_size;
    if input.len() < header_len {
        return Err(Error::UnexpectedEof);
    }

    // ウィンドウサイズ
    let mut window_size;
    let mut cursor = 1;
    if single_segment {
        // Window_Descriptor は存在せず Window_Size = Frame_Content_Size
        // (RFC 8878 Section 3.1.1.1.1.2)
        window_size = 0;
    } else {
        let window_descriptor = input[cursor];
        cursor += 1;
        let exponent = u32::from(window_descriptor >> 3);
        let mantissa = u32::from(window_descriptor & 7);
        let window_log = 10 + exponent;
        if window_log > 31 {
            return Err(Error::WindowTooLarge);
        }
        let window_base = 1u64 << window_log;
        let window_add = (window_base / 8) * u64::from(mantissa);
        window_size = window_base + window_add;
    }

    // Dictionary_ID (リトルエンディアン)
    let dictionary_id = if did_field_size == 0 {
        None
    } else {
        let mut value: u32 = 0;
        for i in 0..did_field_size {
            value |= u32::from(input[cursor + i]) << (8 * i);
        }
        cursor += did_field_size;
        Some(value)
    };

    // Frame_Content_Size (リトルエンディアン。2 バイト表現のみ +256 の補正)。
    // Single_Segment のときだけ Window_Size になる。それ以外では窓は
    // Window_Descriptor のままで、内容サイズで上書きしない
    // (RFC 8878 Section 3.1.1.1.1.2 / 3.1.1.1.4)
    let content_size = match fcs_field_size {
        0 => None,
        1 => {
            let value = u64::from(input[cursor]);
            cursor += 1;
            Some(value)
        }
        2 => {
            let value = u64::from(u16::from_le_bytes(
                input[cursor..cursor + 2]
                    .try_into()
                    .expect("2-byte read must succeed"),
            )) + 256;
            cursor += 2;
            Some(value)
        }
        4 => {
            let value = u64::from(u32::from_le_bytes(
                input[cursor..cursor + 4]
                    .try_into()
                    .expect("4-byte read must succeed"),
            ));
            cursor += 4;
            Some(value)
        }
        _ => {
            let value = u64::from_le_bytes(
                input[cursor..cursor + 8]
                    .try_into()
                    .expect("8-byte read must succeed"),
            );
            cursor += 8;
            Some(value)
        }
    };
    if single_segment {
        window_size = content_size.expect("single segment frames always have Frame_Content_Size");
    }
    // 内部実装の上限と、呼び出し側が設定した上限の両方で絞る。
    // Single_Segment の窓は内容サイズなので、ここで初めて判定できる
    if window_size > MAX_WINDOW_SIZE || window_size > max_window_size {
        return Err(Error::WindowTooLarge);
    }
    // 順に読み進めた cursor と事前計算したヘッダ長が一致することを確認する
    debug_assert_eq!(cursor, header_len);

    Ok(FrameHeader {
        window_size,
        dictionary_id,
        content_size,
        has_checksum,
        header_len,
    })
}

impl Decoder {
    /// 圧縮ブロックを復号して `output` へ直接書き込む。
    ///
    /// マッチの参照先は次の 3 つである。
    ///
    /// - `output` の `frame_start` 以降 (このブロックより前の既復号データ)
    /// - このブロック内で既に展開したデータ
    /// - 辞書の内容 (このブロックの開始時点でまだ窓の中にある場合)
    ///
    /// 参照位置はフレーム先端からの相対位置で決める。それを超える距離は
    /// 辞書の末尾から遡る。
    #[expect(
        clippy::too_many_arguments,
        reason = "ブロック復号の文脈をまとめて渡す"
    )]
    fn decode_compressed_block(
        &mut self,
        block: &[u8],
        decoded_before: u64,
        frame_start: usize,
        block_start: usize,
        start: usize,
        max_output_size: usize,
        block_max: usize,
        output: &mut Vec<u8>,
        logical_len: &mut usize,
        dictionary: Option<&Dictionary>,
    ) -> Result<(), Error> {
        // リテラルセクション (RFC 8878 Section 3.1.1.3.1)
        let (literals_section_size, literals_source) = self.decode_literals(block, block_max)?;
        // 可視範囲はこのブロックの開始時点で固定する
        // (v1.6.0 はブロックの途中で辞書を窓から外さない)
        let dictionary_content =
            visible_dictionary_content(dictionary, decoded_before, self.window_size);
        match literals_source {
            LiteralsSource::BlockSlice(lit_start, lit_end) => self.decode_sequences(
                &block[literals_section_size..],
                &block[lit_start..lit_end],
                output,
                logical_len,
                frame_start,
                block_start,
                start,
                max_output_size,
                block_max,
                dictionary_content,
            ),
            LiteralsSource::Scratch(lit_len) => {
                let literals = core::mem::take(&mut self.literals);
                let result = self.decode_sequences(
                    &block[literals_section_size..],
                    &literals[..lit_len],
                    output,
                    logical_len,
                    frame_start,
                    block_start,
                    start,
                    max_output_size,
                    block_max,
                    dictionary_content,
                );
                self.literals = literals;
                result
            }
        }
    }

    /// リテラルセクションを復号し、リテラルセクション全体のバイト数と参照元を返す。
    ///
    /// Raw ブロックはコピーせず `block` 内の範囲を返し、それ以外は `self.literals` に格納する。
    fn decode_literals(
        &mut self,
        block: &[u8],
        block_max: usize,
    ) -> Result<(usize, LiteralsSource), Error> {
        if block.is_empty() {
            return Err(Error::UnexpectedEof);
        }
        let first = block[0];
        let block_type = LiteralsBlockType::from_value(u32::from(first & 3))?;
        let size_format = (first >> 2) & 3;

        match block_type {
            LiteralsBlockType::Raw | LiteralsBlockType::Rle => {
                // Size_Format は 1-2 ビット (RFC 8878 Section 3.1.1.3.1.1)
                let (regenerated_size, header_len) = match size_format {
                    // 1 バイト形式: 下位 5 ビット
                    0 | 2 => (usize::from(first >> 3), 1),
                    1 => {
                        if block.len() < 2 {
                            return Err(Error::UnexpectedEof);
                        }
                        (usize::from(first >> 4) + (usize::from(block[1]) << 4), 2)
                    }
                    _ => {
                        if block.len() < 3 {
                            return Err(Error::UnexpectedEof);
                        }
                        (
                            usize::from(first >> 4)
                                + (usize::from(block[1]) << 4)
                                + (usize::from(block[2]) << 12),
                            3,
                        )
                    }
                };
                if regenerated_size > block_max {
                    return Err(Error::BadLiteralsSection);
                }
                match block_type {
                    LiteralsBlockType::Raw => {
                        if block.len() < header_len + regenerated_size {
                            return Err(Error::UnexpectedEof);
                        }
                        // Raw のセクション内容は Regenerated_Size バイト
                        Ok((
                            header_len + regenerated_size,
                            LiteralsSource::BlockSlice(header_len, header_len + regenerated_size),
                        ))
                    }
                    LiteralsBlockType::Rle => {
                        if block.len() < header_len + 1 {
                            return Err(Error::UnexpectedEof);
                        }
                        let byte = block[header_len];
                        if self.literals.len() < regenerated_size {
                            self.literals.resize(regenerated_size, 0);
                        }
                        self.literals[..regenerated_size].fill(byte);
                        // RLE のセクション内容は 1 バイト
                        // (RFC 8878 Section 3.1.1.3.1.3)
                        Ok((header_len + 1, LiteralsSource::Scratch(regenerated_size)))
                    }
                    _ => unreachable!("block_type is Raw or Rle"),
                }
            }
            LiteralsBlockType::Compressed | LiteralsBlockType::Treeless => {
                // Size_Format は常に 2 ビット (RFC 8878 Section 3.1.1.3.1.1)
                let (size_bits, header_len, four_streams): (u32, usize, bool) = match size_format {
                    0 => (10, 3, false),
                    1 => (10, 3, true),
                    2 => (14, 4, true),
                    _ => (18, 5, true),
                };
                if block.len() < header_len {
                    return Err(Error::UnexpectedEof);
                }
                let regenerated_size = raw_field(block, 4, size_bits);
                let compressed_size = raw_field(block, 4 + size_bits as usize, size_bits);
                if regenerated_size > block_max {
                    return Err(Error::BadLiteralsSection);
                }
                // 4 ストリーム形式は 6 リテラル未満では使えない
                // (RFC 8878 Section 3.1.1.3.1.6、Errata 7297)
                if four_streams && regenerated_size < MIN_LITERALS_FOR_4_STREAMS {
                    return Err(Error::BadLiteralsSection);
                }
                if block.len() < header_len + compressed_size {
                    return Err(Error::UnexpectedEof);
                }
                let region = &block[header_len..header_len + compressed_size];

                // Huffman テーブルの取得 (Compressed は新規、Treeless は再利用)
                let streams: &[u8] = match block_type {
                    LiteralsBlockType::Compressed => {
                        // 次ブロック以降の Treeless モード用に保持する
                        let consumed =
                            huffman::parse_tree_description_into(region, &mut self.huffman_table)?;
                        &region[consumed..]
                    }
                    LiteralsBlockType::Treeless => {
                        if self.huffman_table.is_none() {
                            return Err(Error::BadLiteralsSection);
                        }
                        region
                    }
                    _ => unreachable!("block_type is Compressed or Treeless"),
                };
                let table = self
                    .huffman_table
                    .as_mut()
                    .ok_or(Error::BadLiteralsSection)?;

                if self.literals.len() < regenerated_size {
                    self.literals.resize(regenerated_size, 0);
                }
                let out = &mut self.literals[..regenerated_size];

                // 1 ストリームまたは 4 ストリームの復号
                // (RFC 8878 Section 3.1.1.3.1.6)
                if four_streams {
                    // ジャンプテーブルは Huffman テーブル記述の後ろ
                    // (ストリーム領域の先頭) に置かれる
                    if streams.len() < 6 {
                        return Err(Error::BadLiteralsSection);
                    }
                    let stream1 = usize::from(u16::from_le_bytes(
                        streams[0..2].try_into().expect("2-byte read must succeed"),
                    ));
                    let stream2 = usize::from(u16::from_le_bytes(
                        streams[2..4].try_into().expect("2-byte read must succeed"),
                    ));
                    let stream3 = usize::from(u16::from_le_bytes(
                        streams[4..6].try_into().expect("2-byte read must succeed"),
                    ));
                    let total = streams.len() - 6;
                    if stream1 + stream2 + stream3 > total {
                        return Err(Error::BadLiteralsSection);
                    }
                    let stream4 = total - stream1 - stream2 - stream3;
                    // 各ストリームの展開サイズ
                    // 先頭 3 ストリームは (Regenerated_Size+3)/4、
                    // 最終ストリームが残りを担う (RFC 8878 Section 3.1.1.3.1.6)
                    let chunk = regenerated_size.div_ceil(4);
                    if chunk * 3 > regenerated_size {
                        return Err(Error::BadLiteralsSection);
                    }
                    let mut cursor = 6;
                    let stream1_bytes = &streams[cursor..cursor + stream1];
                    cursor += stream1;
                    let stream2_bytes = &streams[cursor..cursor + stream2];
                    cursor += stream2;
                    let stream3_bytes = &streams[cursor..cursor + stream3];
                    cursor += stream3;
                    let stream4_bytes = &streams[cursor..cursor + stream4];
                    let mut reader1 = BackwardBitReader::new(stream1_bytes)?;
                    let mut reader2 = BackwardBitReader::new(stream2_bytes)?;
                    let mut reader3 = BackwardBitReader::new(stream3_bytes)?;
                    let mut reader4 = BackwardBitReader::new(stream4_bytes)?;
                    table.decode_four_streams(
                        &mut reader1,
                        &mut reader2,
                        &mut reader3,
                        &mut reader4,
                        out,
                        chunk,
                    )?;
                } else {
                    let mut reader = BackwardBitReader::new(streams)?;
                    table.decode_stream_into(&mut reader, out)?;
                }
                Ok((
                    header_len + compressed_size,
                    LiteralsSource::Scratch(regenerated_size),
                ))
            }
        }
    }

    /// シーケンスセクションを復号して出力に反映する
    /// (RFC 8878 Section 3.1.1.3.2 / 3.1.1.4)。
    #[expect(
        clippy::too_many_arguments,
        reason = "シーケンス復号の文脈をまとめて渡す"
    )]
    fn decode_sequences(
        &mut self,
        section: &[u8],
        literals: &[u8],
        output: &mut Vec<u8>,
        logical_len: &mut usize,
        frame_start: usize,
        block_start: usize,
        start: usize,
        max_output_size: usize,
        block_max: usize,
        dictionary_content: &[u8],
    ) -> Result<(), Error> {
        if section.is_empty() {
            return Err(Error::UnexpectedEof);
        }
        // Number_of_Sequences (1-3 バイトの可変長)
        let byte0 = section[0];
        let (nb_sequences, header_len) = if byte0 < 128 {
            (usize::from(byte0), 1)
        } else if byte0 < 255 {
            if section.len() < 2 {
                return Err(Error::UnexpectedEof);
            }
            ((usize::from(byte0 - 128) << 8) + usize::from(section[1]), 2)
        } else {
            if section.len() < 3 {
                return Err(Error::UnexpectedEof);
            }
            (
                usize::from(section[1]) + (usize::from(section[2]) << 8) + 0x7F00,
                3,
            )
        };
        if nb_sequences == 0 {
            // シーケンス無し: リテラルがそのまま出力になる。
            // FSE テーブルは更新しない (RFC 8878 Section 3.1.1.3.2.1)
            if section.len() != header_len {
                return Err(Error::BadSequencesSection);
            }
            if *logical_len - start + literals.len() > max_output_size {
                return Err(Error::OutputTooLarge);
            }
            if *logical_len - block_start + literals.len() > block_max {
                return Err(Error::BadBlockHeader);
            }
            let next_len = (*logical_len)
                .checked_add(literals.len())
                .filter(|&n| n <= isize::MAX as usize)
                .ok_or(Error::OutputTooLarge)?;
            if output.len() < next_len {
                output.resize(next_len, 0);
            }
            output[*logical_len..next_len].copy_from_slice(literals);
            *logical_len = next_len;
            return Ok(());
        }

        // Symbol_Compression_Modes
        if section.len() < header_len + 1 {
            return Err(Error::UnexpectedEof);
        }
        let modes_byte = section[header_len];
        // 予約ビットは 0 でなければならない (RFC 8878 Section 3.1.1.3.2.1)
        if modes_byte & 3 != 0 {
            return Err(Error::BadSequencesSection);
        }
        let ll_mode = SequenceCompressionMode::from_value(u32::from((modes_byte >> 6) & 3))?;
        let of_mode = SequenceCompressionMode::from_value(u32::from((modes_byte >> 4) & 3))?;
        let ml_mode = SequenceCompressionMode::from_value(u32::from((modes_byte >> 2) & 3))?;

        // テーブルは LL → OF → ML の順で並ぶ (RFC 8878 Section 3.1.1.3.2)
        let mut cursor = header_len + 1;
        self.ll_table.prepare(
            ll_mode,
            &mut cursor,
            section,
            &LITERALS_LENGTH_TABLE_SPEC,
            SeqKind::LiteralsLength,
        )?;
        self.of_table.prepare(
            of_mode,
            &mut cursor,
            section,
            &OFFSET_TABLE_SPEC,
            SeqKind::Offset,
        )?;
        self.ml_table.prepare(
            ml_mode,
            &mut cursor,
            section,
            &MATCH_LENGTH_TABLE_SPEC,
            SeqKind::MatchLength,
        )?;

        // 後続のビットストリームを復号する
        let bitstream = &section[cursor..];
        let mut reader = BackwardBitReader::new(bitstream)?;

        let ll_entries = self.ll_table.entries();
        let of_entries = self.of_table.entries();
        let ml_entries = self.ml_table.entries();
        // 初期 state は LL → OF → ML の順で読む
        // (RFC 8878 Section 3.1.1.3.2.1.2)
        let mut ll_state = reader.read_bits(u32::from(self.ll_table.accuracy_log)) as usize;
        let mut of_state = reader.read_bits(u32::from(self.of_table.accuracy_log)) as usize;
        let mut ml_state = reader.read_bits(u32::from(self.ml_table.accuracy_log)) as usize;

        // シーケンス実行。リテラル消費位置を管理する。
        // 追記上限は max_output_size とブロック上限の厳しい方で、
        // 通常経路の比較を 1 回にするため先に合成しておく。
        let append_limit = start
            .saturating_add(max_output_size)
            .min(block_start.saturating_add(block_max));
        let window_size = self.window_size;
        let mut rep0 = self.repeat_offsets[0];
        let mut rep1 = self.repeat_offsets[1];
        let mut rep2 = self.repeat_offsets[2];
        let mut literals_cursor = 0usize;
        let mut out_pos = *logical_len;
        let target_len = append_limit;
        let needed_len = target_len
            .checked_add(32)
            .filter(|&n| n <= isize::MAX as usize)
            .ok_or(Error::OutputTooLarge)?;
        if output.len() < needed_len {
            output.resize(needed_len, 0);
        }
        let buf = &mut output[..needed_len];

        let (bs_data, mut bs_len, mut bs_cont, mut bs_bc) = reader.raw_parts();
        let win_u32 = window_size.min(u32::MAX as u64) as u32;

        let mut remaining = nb_sequences - 1;
        while remaining > 0 {
            if rep0 <= u32::MAX as u64
                && rep1 <= u32::MAX as u64
                && rep2 <= u32::MAX as u64
                && out_pos <= target_len
            {
                let mut r0 = rep0 as u32;
                let mut r1 = rep1 as u32;
                let mut r2 = rep2 as u32;
                let mut bs = &bs_data[..bs_len];
                let mut lits = &literals[literals_cursor..];
                while remaining > 0 {
                    let ll_entry = ll_entries[ll_state & SEQ_TABLE_MASK];
                    let of_entry = of_entries[of_state & SEQ_TABLE_MASK];
                    let ml_entry = ml_entries[ml_state & SEQ_TABLE_MASK];
                    let of_extra_nb = u32::from(of_entry.extra_bits);
                    let ml_extra_nb = u32::from(ml_entry.extra_bits);
                    let ll_extra_nb = u32::from(ll_entry.extra_bits);
                    let ll_state_nb = u32::from(ll_entry.nb_bits);
                    let ml_state_nb = u32::from(ml_entry.nb_bits);
                    let of_state_nb = u32::from(of_entry.nb_bits);
                    let e0 = of_extra_nb;
                    let e1 = e0 + ml_extra_nb;
                    let e2 = e1 + ll_extra_nb;
                    let e3 = e2 + ll_state_nb;
                    let e4 = e3 + ml_state_nb;
                    let combined_nb = e4 + of_state_nb;
                    if combined_nb > 56 || bs.len() < 16 {
                        break;
                    }
                    let bits = bs_cont << bs_bc;
                    let of_extra =
                        (bits.wrapping_shr(64 - e0) as u32) & ((1u32 << of_extra_nb) - 1);
                    let ml_extra =
                        (bits.wrapping_shr(64 - e1) as u32) & ((1u32 << ml_extra_nb) - 1);
                    let ll_extra =
                        (bits.wrapping_shr(64 - e2) as u32) & ((1u32 << ll_extra_nb) - 1);
                    let ll_bits = ((bits.wrapping_shr(64 - e3) as u32)
                        & ((1u32 << ll_state_nb) - 1)) as usize;
                    let ml_bits = ((bits.wrapping_shr(64 - e4) as u32)
                        & ((1u32 << ml_state_nb) - 1)) as usize;
                    let of_bits = ((bits.wrapping_shr(64 - combined_nb) as u32)
                        & ((1u32 << of_state_nb) - 1)) as usize;
                    let offset_value = of_entry.base + of_extra;
                    let match_length = (ml_entry.base + ml_extra) as usize;
                    let literals_length = (ll_entry.base + ll_extra) as usize;
                    if literals_length > 16
                        || lits.len() < 16
                        || literals_length + match_length > target_len - out_pos
                    {
                        break;
                    }
                    let (offset, n1, n2) = if offset_value > 3 {
                        (offset_value - 3, r0, r1)
                    } else {
                        match offset_value + u32::from(literals_length == 0) {
                            1 => (r0, r1, r2),
                            2 => (r1, r0, r2),
                            3 => (r2, r0, r1),
                            _ => (r0.wrapping_sub(1), r0, r1),
                        }
                    };
                    let lit_end = out_pos + literals_length;
                    let max_off = (lit_end - frame_start).min(win_u32 as usize);
                    if offset < 16 || (offset as usize) > max_off {
                        break;
                    }
                    let next = bs_bc + combined_nb;
                    let step = ((next >> 3) as usize) & 7;
                    bs = &bs[..bs.len() - step];
                    bs_bc = next & 7;
                    bs_cont = u64::from_le_bytes(bs[bs.len() - 8..].try_into().expect("8 bytes"));
                    ll_state = usize::from(ll_entry.baseline) + ll_bits;
                    ml_state = usize::from(ml_entry.baseline) + ml_bits;
                    of_state = usize::from(of_entry.baseline) + of_bits;
                    r0 = offset;
                    r1 = n1;
                    r2 = n2;
                    let c: [u8; 16] = lits[..16].try_into().expect("16 bytes");
                    buf[out_pos..out_pos + 16].copy_from_slice(&c);
                    lits = &lits[literals_length..];
                    out_pos = lit_end;
                    let off = offset as usize;
                    let mut src = out_pos - off;
                    let mut dst = out_pos;
                    let end = out_pos + match_length;
                    buf.copy_within(src..src + 16, dst);
                    if match_length > 16 {
                        src += 16;
                        dst += 16;
                        while dst < end {
                            buf.copy_within(src..src + 16, dst);
                            src += 16;
                            dst += 16;
                        }
                    }
                    out_pos = end;
                    remaining -= 1;
                }
                bs_len = bs.len();
                literals_cursor = literals.len() - lits.len();
                rep0 = u64::from(r0);
                rep1 = u64::from(r1);
                rep2 = u64::from(r2);
            }
            if remaining == 0 {
                break;
            }
            remaining -= 1;
            // 状態の更新で同じエントリを引き直さないよう、先に読み出す
            let ll_entry = ll_entries[ll_state & SEQ_TABLE_MASK];
            let of_entry = of_entries[of_state & SEQ_TABLE_MASK];
            let ml_entry = ml_entries[ml_state & SEQ_TABLE_MASK];

            // 追加ビットは offset → ML → LL の順で読む
            // (RFC 8878 Section 3.1.1.3.2.1.2)
            let of_extra_nb = u32::from(of_entry.extra_bits);
            let ml_extra_nb = u32::from(ml_entry.extra_bits);
            let ll_extra_nb = u32::from(ll_entry.extra_bits);
            let ll_state_nb = u32::from(ll_entry.nb_bits);
            let ml_state_nb = u32::from(ml_entry.nb_bits);
            let of_state_nb = u32::from(of_entry.nb_bits);
            let e0 = of_extra_nb;
            let e1 = e0 + ml_extra_nb;
            let e2 = e1 + ll_extra_nb;
            let e3 = e2 + ll_state_nb;
            let e4 = e3 + ml_state_nb;
            let combined_nb = e4 + of_state_nb;

            // state 更新ビットは追加ビットの直後に続く。両方を 1 回の
            // 先読みに収められる場合は、まとめて取り出して 1 回で消費する。
            let (of_extra, ml_extra, ll_extra, ll_bits, ml_bits, of_bits) = if combined_nb <= 56
                && bs_len >= 16
            {
                let bits = bs_cont << bs_bc;
                let of_extra = bits.wrapping_shr(64 - e0) & ((1u64 << of_extra_nb) - 1);
                let ml_extra = bits.wrapping_shr(64 - e1) & ((1u64 << ml_extra_nb) - 1);
                let ll_extra = bits.wrapping_shr(64 - e2) & ((1u64 << ll_extra_nb) - 1);
                let ll_bits = bits.wrapping_shr(64 - e3) & ((1u64 << ll_state_nb) - 1);
                let ml_bits = bits.wrapping_shr(64 - e4) & ((1u64 << ml_state_nb) - 1);
                let of_bits = bits.wrapping_shr(64 - combined_nb) & ((1u64 << of_state_nb) - 1);
                let next = bs_bc + combined_nb;
                bs_len -= ((next >> 3) as usize) & 7;
                bs_bc = next & 7;
                bs_cont =
                    u64::from_le_bytes(bs_data[bs_len - 8..bs_len].try_into().expect("8 bytes"));
                (of_extra, ml_extra, ll_extra, ll_bits, ml_bits, of_bits)
            } else {
                let r = read_seq_bits_slow_raw(
                    &mut reader,
                    bs_len,
                    bs_cont,
                    bs_bc,
                    of_extra_nb,
                    ml_extra_nb,
                    ll_extra_nb,
                    ll_state_nb,
                    ml_state_nb,
                    of_state_nb,
                );
                bs_len = r.bs_len;
                bs_cont = r.bs_cont;
                bs_bc = r.bs_bc;
                (
                    r.of_extra, r.ml_extra, r.ll_extra, r.ll_bits, r.ml_bits, r.of_bits,
                )
            };

            ll_state = usize::from(ll_entry.baseline) + ll_bits as usize;
            ml_state = usize::from(ml_entry.baseline) + ml_bits as usize;
            of_state = usize::from(of_entry.baseline) + of_bits as usize;

            let offset_value = u64::from(of_entry.base) + of_extra;
            let match_length = (ml_entry.base + ml_extra as u32) as usize;
            let literals_length = (ll_entry.base + ll_extra as u32) as usize;

            // リテラルのコピー
            if literals_cursor + literals_length > literals.len() {
                return Err(Error::BadSequencesSection);
            }
            let append = literals_length + match_length;
            if append > target_len - out_pos {
                // どちらの上限に違反したかを調べて返す
                if out_pos - start + append > max_output_size {
                    return Err(Error::OutputTooLarge);
                }
                return Err(Error::BadBlockHeader);
            }
            if literals_length > 0 {
                if literals_length <= 8 && literals_cursor + 8 <= literals.len() {
                    let c: [u8; 8] = literals[literals_cursor..literals_cursor + 8]
                        .try_into()
                        .expect("8 bytes");
                    buf[out_pos..out_pos + 8].copy_from_slice(&c);
                } else if literals_length <= 16 && literals_cursor + 16 <= literals.len() {
                    let c0: [u8; 8] = literals[literals_cursor..literals_cursor + 8]
                        .try_into()
                        .expect("8 bytes");
                    let c1: [u8; 8] = literals[literals_cursor + 8..literals_cursor + 16]
                        .try_into()
                        .expect("8 bytes");
                    buf[out_pos..out_pos + 8].copy_from_slice(&c0);
                    buf[out_pos + 8..out_pos + 16].copy_from_slice(&c1);
                } else {
                    copy_literals_long(
                        buf,
                        out_pos,
                        &literals[literals_cursor..literals_cursor + literals_length],
                    );
                }
                out_pos += literals_length;
                literals_cursor += literals_length;
            }

            // オフセット解決とリピートオフセット更新 (RFC 8878 Section 3.1.1.5)
            let offset = if offset_value > 3 {
                // リピートオフセットを 1 つずらして新オフセットを先頭に置く
                let off = offset_value - 3;
                rep2 = rep1;
                rep1 = rep0;
                rep0 = off;
                off
            } else {
                // リピートコード
                // 参照先のリピートオフセットを決める
                // (リテラル長 0 の場合は 1 つずらす)
                let idx = offset_value + u64::from(literals_length == 0);
                // 参照したオフセットを先頭に回す (単一ステップの回転)
                // idx 1 (Rep1 参照) は変化なし、idx 2 は Rep1 と Rep2 の入替、
                // idx 3 は Rep3 を先頭に回す
                match idx {
                    1 => rep0,
                    2 => {
                        core::mem::swap(&mut rep0, &mut rep1);
                        rep0
                    }
                    3 => {
                        let off = rep2;
                        rep2 = rep1;
                        rep1 = rep0;
                        rep0 = off;
                        off
                    }
                    _ => {
                        // Repeated_Offset1 - 1 (値 0 になる場合は不正)
                        let off = rep0 - 1;
                        if off == 0 {
                            return Err(Error::BadOffset);
                        }
                        rep2 = rep1;
                        rep1 = rep0;
                        rep0 = off;
                        off
                    }
                }
            };

            // マッチのコピー。
            // 既に展開した範囲を超える距離は辞書の末尾から遡る
            // (RFC 8878 Section 5)。辞書へ入るマッチは Window_Size を超えてよい。
            // 出力側だけを指すマッチは従来どおり Window_Size 以内に限る
            let frame_pos = out_pos - frame_start;
            // 出力側を参照する高速経路。参照元が出力内かつ Window_Size 以内なら
            // 辞書の内容は関係しない (RFC 8878 Section 3.1.1.5)。
            if offset >= 8 && offset <= frame_pos as u64 && offset <= window_size {
                let off = offset as usize;
                let mut src = out_pos - off;
                let mut dst = out_pos;
                let end = out_pos + match_length;
                if match_length <= 8 {
                    let c: [u8; 8] = buf[src..src + 8].try_into().expect("8 bytes");
                    buf[dst..dst + 8].copy_from_slice(&c);
                } else if match_length <= 16 {
                    let c0: [u8; 8] = buf[src..src + 8].try_into().expect("8 bytes");
                    buf[dst..dst + 8].copy_from_slice(&c0);
                    let c1: [u8; 8] = buf[src + 8..src + 16].try_into().expect("8 bytes");
                    buf[dst + 8..dst + 16].copy_from_slice(&c1);
                } else {
                    let n8 = (match_length + 7) & !7;
                    if off >= n8 {
                        let (hist, tail) = buf.split_at_mut(out_pos);
                        let (dst_chunks, _) = tail[..n8].as_chunks_mut::<8>();
                        let (src_chunks, _) = hist[src..src + n8].as_chunks::<8>();
                        for (d, s) in dst_chunks.iter_mut().zip(src_chunks.iter()) {
                            *d = *s;
                        }
                    } else {
                        while dst < end {
                            let c0: [u8; 8] = buf[src..src + 8].try_into().expect("8 bytes");
                            buf[dst..dst + 8].copy_from_slice(&c0);
                            let c1: [u8; 8] = buf[src + 8..src + 16].try_into().expect("8 bytes");
                            buf[dst + 8..dst + 16].copy_from_slice(&c1);
                            src += 16;
                            dst += 16;
                        }
                    }
                }
                out_pos = end;
            } else {
                out_pos = copy_match_slow(
                    window_size,
                    offset,
                    match_length,
                    frame_start,
                    buf,
                    out_pos,
                    dictionary_content,
                )?;
            }
        }

        reader.restore_raw_parts(bs_len, bs_cont, bs_bc);

        {
            let ll_entry = ll_entries[ll_state & SEQ_TABLE_MASK];
            let of_entry = of_entries[of_state & SEQ_TABLE_MASK];
            let ml_entry = ml_entries[ml_state & SEQ_TABLE_MASK];

            let of_extra_nb = u32::from(of_entry.extra_bits);
            let ml_extra_nb = u32::from(ml_entry.extra_bits);
            let ll_extra_nb = u32::from(ll_entry.extra_bits);
            let total_extra_nb = of_extra_nb + ml_extra_nb + ll_extra_nb;

            let (of_extra, ml_extra, ll_extra) = if total_extra_nb <= 57 {
                let mut bits = reader.peek_fast();
                let of_extra = extract_top(bits, of_extra_nb);
                bits <<= of_extra_nb;
                let ml_extra = extract_top(bits, ml_extra_nb);
                bits <<= ml_extra_nb;
                let ll_extra = extract_top(bits, ll_extra_nb);
                reader.skip_bits(total_extra_nb);
                (of_extra, ml_extra, ll_extra)
            } else {
                let of_extra = reader.read_bits(of_extra_nb);
                let ml_ll_nb = ml_extra_nb + ll_extra_nb;
                let mut bits = reader.peek_fast();
                let ml_extra = extract_top(bits, ml_extra_nb);
                bits <<= ml_extra_nb;
                let ll_extra = extract_top(bits, ll_extra_nb);
                reader.skip_bits(ml_ll_nb);
                (of_extra, ml_extra, ll_extra)
            };

            let offset_value = u64::from(of_entry.base) + of_extra;
            let match_length = (ml_entry.base + ml_extra as u32) as usize;
            let literals_length = (ll_entry.base + ll_extra as u32) as usize;

            // リテラルのコピー
            if literals_cursor + literals_length > literals.len() {
                return Err(Error::BadSequencesSection);
            }
            let append = literals_length + match_length;
            if append > target_len - out_pos {
                // どちらの上限に違反したかを調べて返す
                if out_pos - start + append > max_output_size {
                    return Err(Error::OutputTooLarge);
                }
                return Err(Error::BadBlockHeader);
            }
            if literals_length > 0 {
                buf[out_pos..out_pos + literals_length]
                    .copy_from_slice(&literals[literals_cursor..literals_cursor + literals_length]);
                out_pos += literals_length;
                literals_cursor += literals_length;
            }

            let offset = if offset_value > 3 {
                let off = offset_value - 3;
                rep2 = rep1;
                rep1 = rep0;
                rep0 = off;
                off
            } else {
                let idx = offset_value + u64::from(literals_length == 0);
                match idx {
                    1 => rep0,
                    2 => {
                        core::mem::swap(&mut rep0, &mut rep1);
                        rep0
                    }
                    3 => {
                        let off = rep2;
                        rep2 = rep1;
                        rep1 = rep0;
                        rep0 = off;
                        off
                    }
                    _ => {
                        let off = rep0 - 1;
                        if off == 0 {
                            return Err(Error::BadOffset);
                        }
                        rep2 = rep1;
                        rep1 = rep0;
                        rep0 = off;
                        off
                    }
                }
            };

            out_pos = copy_match_slow(
                window_size,
                offset,
                match_length,
                frame_start,
                buf,
                out_pos,
                dictionary_content,
            )?;
        }

        self.repeat_offsets = [rep0, rep1, rep2];

        // ビットストリームは正確に消費されなければならない
        // (先頭を超えて読んだ場合も不正)
        if !reader.fully_consumed() || reader.overflowed() {
            return Err(Error::IncompleteBitstream);
        }

        // 残ったリテラルは末尾に追加する (RFC 8878 Section 3.1.1.3.2)
        let remaining = literals.len() - literals_cursor;
        if remaining > target_len - out_pos {
            if out_pos - start + remaining > max_output_size {
                return Err(Error::OutputTooLarge);
            }
            return Err(Error::BadBlockHeader);
        }
        if remaining > 0 {
            buf[out_pos..out_pos + remaining].copy_from_slice(&literals[literals_cursor..]);
            out_pos += remaining;
        }
        *logical_len = out_pos;

        Ok(())
    }
}

struct SlowSeqBits {
    of_extra: u64,
    ml_extra: u64,
    ll_extra: u64,
    ll_bits: u64,
    ml_bits: u64,
    of_bits: u64,
    bs_len: usize,
    bs_cont: u64,
    bs_bc: u32,
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "シーケンスビット読み出しのフォールバック引数"
)]
fn read_seq_bits_slow_raw(
    reader: &mut BackwardBitReader<'_>,
    bs_len: usize,
    bs_cont: u64,
    bs_bc: u32,
    of_extra_nb: u32,
    ml_extra_nb: u32,
    ll_extra_nb: u32,
    ll_state_nb: u32,
    ml_state_nb: u32,
    of_state_nb: u32,
) -> SlowSeqBits {
    reader.restore_raw_parts(bs_len, bs_cont, bs_bc);
    let of_extra = reader.read_bits(of_extra_nb);
    let ml_ll_nb = ml_extra_nb + ll_extra_nb;
    let mut bits = reader.peek_fast();
    let ml_extra = extract_top(bits, ml_extra_nb);
    bits <<= ml_extra_nb;
    let ll_extra = extract_top(bits, ll_extra_nb);
    reader.skip_bits(ml_ll_nb);
    // state 更新は LL → ML → OF の順 (RFC 8878 Section 3.1.1.3.2.1.2)。
    let state_nb = ll_state_nb + ml_state_nb + of_state_nb;
    let mut sbits = reader.peek_fast();
    let ll_bits = extract_top(sbits, ll_state_nb);
    sbits <<= ll_state_nb;
    let ml_bits = extract_top(sbits, ml_state_nb);
    sbits <<= ml_state_nb;
    let of_bits = extract_top(sbits, of_state_nb);
    reader.skip_bits(state_nb);
    let (_, nl, nc, nbc) = reader.raw_parts();
    SlowSeqBits {
        of_extra,
        ml_extra,
        ll_extra,
        ll_bits,
        ml_bits,
        of_bits,
        bs_len: nl,
        bs_cont: nc,
        bs_bc: nbc,
    }
}

#[inline(never)]
fn copy_literals_long(buf: &mut [u8], out_pos: usize, src: &[u8]) {
    let dst = &mut buf[out_pos..out_pos + src.len()];
    let (d_chunks, d_rem) = dst.as_chunks_mut::<8>();
    let (s_chunks, s_rem) = src.as_chunks::<8>();
    for (d, s) in d_chunks.iter_mut().zip(s_chunks.iter()) {
        *d = *s;
    }
    for (d, s) in d_rem.iter_mut().zip(s_rem.iter()) {
        *d = *s;
    }
}

/// 1 つのマッチを `buf` の `out_pos` 以降へコピーし、更新後の位置を返す。
///
/// `offset` が現在の展開位置より大きければ、差分だけ辞書の末尾から読む。
/// マッチが辞書と出力の境界をまたぐ場合は、辞書を読み終えた続きを
/// 出力の先頭から読む (v1.6.0 の `ZSTD_execSequenceEnd` と同じ分岐)。
#[inline(never)]
fn copy_match_slow(
    window_size: u64,
    offset: u64,
    length: usize,
    frame_start: usize,
    buf: &mut [u8],
    out_pos: usize,
    dictionary_content: &[u8],
) -> Result<usize, Error> {
    if offset == 0 {
        return Err(Error::BadOffset);
    }
    let pos = out_pos;
    let frame_pos = pos - frame_start;
    if offset <= frame_pos as u64 && offset <= window_size {
        let off = offset as usize;
        let end = pos + length;
        if off >= 8 {
            let mut src = pos - off;
            let mut dst = pos;
            while dst < end {
                let c0: [u8; 8] = buf[src..src + 8].try_into().expect("8 bytes");
                buf[dst..dst + 8].copy_from_slice(&c0);
                let c1: [u8; 8] = buf[src + 8..src + 16].try_into().expect("8 bytes");
                buf[dst + 8..dst + 16].copy_from_slice(&c1);
                src += 16;
                dst += 16;
            }
        } else if off == 1 {
            let byte = buf[pos - 1];
            let pattern = [byte; 8];
            let mut dst = pos;
            while dst < end {
                buf[dst..dst + 8].copy_from_slice(&pattern);
                dst += 8;
            }
        } else {
            let seed_end = end.min(pos + 16);
            let mut cur = pos;
            while cur < seed_end {
                buf[cur] = buf[cur - off];
                cur += 1;
            }
            if cur < end {
                let step = match off {
                    2 | 4 => 8,
                    3 => 9,
                    5 => 10,
                    6 => 12,
                    _ => 14,
                };
                while cur < end {
                    let c: [u8; 8] = buf[cur - step..cur - step + 8].try_into().expect("8 bytes");
                    buf[cur..cur + 8].copy_from_slice(&c);
                    cur += 8;
                }
            }
        }
        return Ok(end);
    }
    if offset <= frame_pos as u64 {
        // 出力内を参照しているがウィンドウ外
        return Err(Error::BadOffset);
    }

    let mut cur = pos;
    for _ in 0..length {
        let fp = cur - frame_start;
        if offset > fp as u64 {
            let into_dictionary = offset - fp as u64;
            if into_dictionary > dictionary_content.len() as u64 {
                return Err(Error::BadOffset);
            }
            let index = dictionary_content.len() - into_dictionary as usize;
            buf[cur] = dictionary_content[index];
        } else {
            buf[cur] = buf[cur - offset as usize];
        }
        cur += 1;
    }
    Ok(cur)
}

/// `bit_offset` ビット目から `bits` ビットのフィールド値を取り出す
/// (リトルエンディアン)。
fn raw_field(bytes: &[u8], bit_offset: usize, bits: u32) -> usize {
    let mut value: usize = 0;
    for i in 0..bits {
        let bit_index = bit_offset + i as usize;
        let byte = bytes[bit_index / 8];
        let bit = (byte >> (bit_index % 8)) & 1;
        value |= usize::from(bit) << i;
    }
    value
}
