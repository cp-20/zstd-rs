//! フレームの圧縮 (エンコーダ)。
//!
//! 正しさを最優先したシンプルな実装である。
//!
//! - リテラルは生 / RLE / Huffman (Treeless 込み) の中から最小になるものを選ぶ
//!   - Huffman テーブル記述は 4 ビット直接表現または FSE 圧縮重みで書く
//!     (参照実装 HUF_writeCTable_wksp と同じ選択条件)
//! - シーケンスは貪欲マッチングで求める。フレーム履歴では 7 バイトの
//!   ハッシュとリピート距離を試す。辞書は 4 バイトのハッシュを使う
//! - FSE テーブルは既定分布 / RLE / 独自分布 (FSE_Compressed) の中から
//!   参照実装 ZSTD_selectEncodingType の判断基準で選ぶ (Repeat モードも使う)
//! - リピートオフセット (RFC 8878 Section 3.1.1.5) を活用する
//! - 辞書を渡した場合、その内容をフレーム直前の過去として参照する
//!   (RFC 8878 Section 5)。整形済み辞書のリピートオフセットと
//!   Dictionary_ID もフレームに反映する。辞書のエントロピー表に対する
//!   Repeat モードは書かない
//!
//! 性能より正しさを優先するため、以下を参照実装から意図的に簡単化している。
//!
//! - 深度上限超過時の再均衡 (HUF_setMaxHeight) の代わりに
//!   長さ制限再均衡を行う
//! - 正規化確率の「1 未満」(-1) を使わない (出現シンボルはすべて 1 以上)
//! - マッチ探索は貪欲法のみ (遅延評価や最適パースなし)
//!
//! RFC 8878 のフレーム (Section 3.1.1) を圧縮する。リテラルは Huffman
//! (Section 4.2)、シーケンスは FSE テーブル (Section 4.1) で書き出す。
//! ビットストリームの書き込み順は参照実装 (ZSTD_encodeSequences /
//! HUF_compress4X) と同じ配置になるようにしている。

use alloc::vec;
use alloc::vec::Vec;

use crate::dictionary::Dictionary;
use crate::error::Error;
use crate::fse;
use crate::xxhash;

/// ブロックの最大サイズ (RFC 8878 Section 3.1.1.2.4)。
const BLOCK_MAX_SIZE: usize = 128 * 1024;
/// マッチ最小長。
const MIN_MATCH: usize = 4;
/// 辞書・ブロック内探索のハッシュテーブルのビット数。
const HASH_LOG: u32 = 15;
/// フレーム履歴のハッシュテーブルの添字に使う最大ビット数。
///
/// 直近の位置をバケットごとに `u32` で持つため、表は最大 1 MiB になる。
/// 表を大きくすると一致候補を残しやすくなり圧縮率が上がるが、
/// WebAssembly でのメモリ使用量と圧縮時間が増える。
const HISTORY_HASH_LOG: u32 = 18;
/// マッチ探索で辿るチェーンの上限。
///
/// 4 から 2 に下げると、圧縮速度がさらに約 8% 向上し、
/// 圧縮後のサイズは約 3% 増える。最速を優先するため 2 とする。
const MAX_CHAIN_TRIES: usize = 2;
/// ブロック内と辞書の探索で、一致しなかったときに進むバイト数。
const SEARCH_STEP: usize = 30;
/// 履歴のハッシュを計算するときに読み出すバイト数。
const HISTORY_HASH_READ_SIZE: usize = 8;
/// 圧縮時に使うウィンドウログの上限 (8 MiB)。
///
/// RFC 8878 Section 3.1.1.1.2 は、相互運用性のため復号器が 8 MB までの
/// Window_Size に対応し、エンコーダがそれを超えるフレームを生成しないことを
/// 推奨している。この範囲は既定分布のオフセットコード
/// (最大オフセット `2^29 - 4`) で表せる。
const MAX_WINDOW_LOG: u32 = 23;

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

/// 圧縮したフレームに含める付加情報を選ぶ。
///
/// 既定では展開後のサイズとチェックサムを両方書き込む。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EncoderOptions {
    /// 展開後のサイズ (`Frame_Content_Size`) をフレームヘッダに書き込むかどうか。
    pub write_content_size: bool,
    /// 復号結果を検証するためのチェックサム (`Content_Checksum`) を末尾に書き込むかどうか。
    pub write_checksum: bool,
}

impl Default for EncoderOptions {
    fn default() -> Self {
        Self {
            write_content_size: true,
            write_checksum: true,
        }
    }
}

/// データを Zstandard フレームに圧縮する。
///
/// 展開後のサイズと、復号結果を検証するためのチェックサムを書き込む。
/// これらを省略する場合は [`encode_with_options`] を使う。
///
/// # Examples
///
/// ```
/// use shiguredo_zstd::{decoder, encoder};
///
/// let compressed = encoder::encode(b"hello hello hello hello").expect("圧縮できる");
/// let decoded = decoder::decode(&compressed).expect("復号できる");
/// assert_eq!(decoded, b"hello hello hello hello");
/// ```
pub fn encode(input: &[u8]) -> Result<Vec<u8>, Error> {
    encode_with_options(input, EncoderOptions::default())
}

/// 1 つの Zstandard フレームを `output` の末尾へ追記する。
///
/// 展開後のサイズとチェックサムは書き込まず、辞書も使わない。
/// ウィンドウは [`crate::decoder::RECOMMENDED_MAX_WINDOW_SIZE`] より小さい。
/// 空の入力でも、空の内容を表すフレームを追記する。縮まないデータは
/// raw ブロックに格納するので、増えるのはフレームとブロックのヘッダだけである。
/// 既に `output` にあるバイトはそのまま残る。
///
/// # Examples
///
/// ```
/// use shiguredo_zstd::{decoder, encoder};
///
/// let mut output = b"keep".to_vec();
/// encoder::append_frame(b"hello hello hello", &mut output).expect("圧縮できる");
/// assert_eq!(&output[..4], b"keep");
/// let decoded = decoder::decode(&output[4..]).expect("復号できる");
/// assert_eq!(decoded, b"hello hello hello");
/// ```
pub fn append_frame(input: &[u8], output: &mut Vec<u8>) -> Result<(), Error> {
    // Parquet のページ本体に使うため、展開後のサイズとチェックサムを省く。
    let frame = encode_with_options(
        input,
        EncoderOptions {
            write_content_size: false,
            write_checksum: false,
        },
    )?;
    output.extend_from_slice(&frame);
    Ok(())
}

/// 辞書を過去として使い、データを Zstandard フレームに圧縮する。
///
/// `dictionary` は生のバイト列でも、`zstd --train` の整形済み辞書でもよい。
/// 整形済み辞書の ID が 0 以外ならフレームヘッダに書き込む。
/// 内容は、そのフレームの展開量が `Window_Size` に達するまでのブロックで
/// マッチの参照先になる (v1.6.0 の `ZSTD_checkContinuity` と同じ境界)。
pub fn encode_using_dictionary(input: &[u8], dictionary: &[u8]) -> Result<Vec<u8>, Error> {
    let dictionary = Dictionary::parse(dictionary)?;
    encode_with_dictionary(input, EncoderOptions::default(), Some(&dictionary))
}

/// [`EncoderOptions`] を指定して、データを Zstandard フレームに圧縮する。
pub fn encode_with_options(input: &[u8], options: EncoderOptions) -> Result<Vec<u8>, Error> {
    encode_with_dictionary(input, options, None)
}

/// 辞書の有無だけが違う [`encode_with_options`]。
fn encode_with_dictionary(
    input: &[u8],
    options: EncoderOptions,
    dictionary: Option<&Dictionary>,
) -> Result<Vec<u8>, Error> {
    let window_log = window_log_for(input.len());
    let window_size = 1usize << window_log;
    // Block_Maximum_Size = min(Window_Size, 128KB)
    let block_max = window_size.min(BLOCK_MAX_SIZE);

    let mut output = Vec::with_capacity((input.len() / 8).saturating_mul(5).max(256));
    // マジックナンバー
    output.extend_from_slice(&0xFD2FB528u32.to_le_bytes());
    // RFC 8878 Section 3.1.1.1.4: Frame_Content_Size は任意のヘッダ項目である。
    // Single_Segment は使わない。小さな入力で展開後のサイズがウィンドウサイズになり、
    // Block_Maximum_Size まで縮むのを避ける。サイズは 4 バイトか 8 バイトで書く。
    let fcs_flag: u8 = if !options.write_content_size {
        0b00 // FCS 無し
    } else if input.len() > u32::MAX as usize {
        0b11 // FCS 8 バイト形式
    } else {
        0b10 // FCS 4 バイト形式
    };
    // RFC 8878 Section 3.1.1: Content_Checksum の有無だけをヘッダに記録し、値は末尾に書く。
    let checksum_flag: u8 = if options.write_checksum { 0b100 } else { 0b000 };
    // Dictionary_ID は 0 なら書かない (生の内容辞書も ID 0)。
    // 収まる最短の幅を使う (RFC 8878 Section 3.1.1.1.1.6)
    let dictionary_id = dictionary.map(Dictionary::id).unwrap_or(0);
    let mut dictionary_id_bytes = [0u8; 4];
    let dictionary_id_len = if dictionary_id == 0 {
        0
    } else if dictionary_id <= 0xFF {
        dictionary_id_bytes[0] = dictionary_id as u8;
        1
    } else if dictionary_id <= 0xFFFF {
        dictionary_id_bytes[..2].copy_from_slice(&(dictionary_id as u16).to_le_bytes());
        2
    } else {
        dictionary_id_bytes.copy_from_slice(&dictionary_id.to_le_bytes());
        4
    };
    let dictionary_id_flag: u8 = match dictionary_id_len {
        0 => 0,
        1 => 1,
        2 => 2,
        _ => 3,
    };
    let descriptor: u8 = fcs_flag << 6 | checksum_flag | dictionary_id_flag;
    output.push(descriptor);
    let window_descriptor = ((window_log - 10) << 3) as u8;
    output.push(window_descriptor);
    if dictionary_id_len > 0 {
        output.extend_from_slice(&dictionary_id_bytes[..dictionary_id_len]);
    }
    if options.write_content_size {
        if input.len() > u32::MAX as usize {
            output.extend_from_slice(&(input.len() as u64).to_le_bytes());
        } else {
            output.extend_from_slice(&(input.len() as u32).to_le_bytes());
        }
    }

    // リピートオフセットと Huffman テーブルはフレームを通して引き継ぐ
    // (RFC 8878 Section 3.1.1.5: 各 Compressed_Block は直前の
    // Compressed_Block の終了値を引き継ぐ)
    let mut state = FrameState {
        // 整形済み辞書は {1, 4, 8} の代わりに辞書のリピートオフセットを使う
        repeat_offsets: dictionary
            .map(Dictionary::repeat_offsets)
            .unwrap_or([1, 4, 8]),
        last_tree_codes: [0u32; 256],
        has_last_tree: false,
    };
    let mut scratch = EncoderScratch::new();
    // ブロック列
    let mut offset = 0usize;
    if dictionary.is_none() && input.len() < i32::MAX as usize {
        // 入力全体を探索対象にし、ブロックをまたぐ履歴も参照する。
        // 位置は入力全体の先頭からのバイト位置で表す。
        let mut finder = HistoryMatchFinder::new(input, window_size);
        while offset < input.len() {
            let end = (offset + block_max).min(input.len());
            let is_last = end == input.len();
            emit_block_history(
                &input[offset..end],
                offset,
                &mut finder,
                is_last,
                &mut state,
                &mut scratch,
                &mut output,
            );
            offset = end;
        }
    } else {
        while offset < input.len() {
            let end = (offset + block_max).min(input.len());
            let is_last = end == input.len();
            // 展開量が Window_Size に達するまでは辞書の内容を過去に含める
            let dictionary_active = offset == 0 || (offset as u64) < window_size as u64;
            let dictionary_content = if dictionary_active {
                dictionary.map(Dictionary::content).unwrap_or(&[])
            } else {
                &[]
            };
            // 辞書がある場合は従来どおり、ブロック内と辞書だけを探索する。
            emit_block(
                &input[offset..end],
                dictionary_content,
                offset,
                window_size,
                is_last,
                &mut state,
                &mut scratch,
                &mut output,
            );
            offset = end;
        }
    }
    // 空入力はサイズ 0 の raw ブロック 1 個で表す
    if input.is_empty() {
        emit_raw_block(&[], true, &mut output);
    }

    // 元のデータの XXH64 (シード 0) を計算し、その下位 32 ビットを記録する。
    if options.write_checksum {
        let hash = xxhash::xxh64(input);
        output.extend_from_slice(&(hash as u32).to_le_bytes());
    }

    Ok(output)
}

/// 入力サイズに応じたウィンドウログを決める (下限 10、上限 MAX_WINDOW_LOG)。
fn window_log_for(len: usize) -> u32 {
    if len == 0 {
        return 10;
    }
    let ceil_log2 = (len as u64 - 1).next_power_of_two().trailing_zeros();
    ceil_log2.clamp(10, MAX_WINDOW_LOG)
}

/// raw ブロックを書き込む。
fn emit_raw_block(content: &[u8], is_last: bool, output: &mut Vec<u8>) {
    write_block_header(content.len(), 0, is_last, output);
    output.extend_from_slice(content);
}

/// ブロックヘッダを書き込む (3 バイト、リトルエンディアン)。
fn write_block_header(size: usize, block_type: u32, is_last: bool, output: &mut Vec<u8>) {
    let header = (size as u32) << 3 | (block_type << 1) | u32::from(is_last);
    output.push((header & 0xFF) as u8);
    output.push(((header >> 8) & 0xFF) as u8);
    output.push(((header >> 16) & 0xFF) as u8);
}

fn patch_block_header(size: usize, block_type: u32, is_last: bool, dst: &mut [u8]) {
    let header = (size as u32) << 3 | (block_type << 1) | u32::from(is_last);
    dst[0] = (header & 0xFF) as u8;
    dst[1] = ((header >> 8) & 0xFF) as u8;
    dst[2] = ((header >> 16) & 0xFF) as u8;
}

struct EncoderScratch {
    sequences: Vec<Sequence>,
    literals: Vec<u8>,
    codes: Vec<SequenceCode>,
    predefined_ll: Option<StateWalkerTemplate>,
    predefined_of: Option<StateWalkerTemplate>,
    predefined_ml: Option<StateWalkerTemplate>,
    prev_ll: Option<StateWalkerTemplate>,
    prev_of: Option<StateWalkerTemplate>,
    prev_ml: Option<StateWalkerTemplate>,
    trial_ll: Option<StateWalkerTemplate>,
    trial_of: Option<StateWalkerTemplate>,
    trial_ml: Option<StateWalkerTemplate>,
}

impl EncoderScratch {
    fn new() -> Self {
        Self {
            sequences: Vec::new(),
            literals: Vec::new(),
            codes: Vec::new(),
            predefined_ll: None,
            predefined_of: None,
            predefined_ml: None,
            prev_ll: None,
            prev_of: None,
            prev_ml: None,
            trial_ll: None,
            trial_of: None,
            trial_ml: None,
        }
    }

    fn commit_sequence_tables(&mut self) {
        if let Some(t) = self.trial_ll.take() {
            self.prev_ll = Some(t);
        }
        if let Some(t) = self.trial_of.take() {
            self.prev_of = Some(t);
        }
        if let Some(t) = self.trial_ml.take() {
            self.prev_ml = Some(t);
        }
    }

    fn discard_sequence_tables(&mut self) {
        self.trial_ll = None;
        self.trial_of = None;
        self.trial_ml = None;
    }
}

/// 1 ブロックを圧縮して書き込む。
///
/// `dictionary_content` は辞書の内容で、ブロック先頭からのマッチの参照先になる。
/// `frame_offset` はこのブロックのフレーム先頭からの位置である。辞書への距離は
/// フレーム先頭基準で数える必要があるため、探索側へ渡す。ブロックをまたぐ
/// 出力履歴は探索対象にしていない。圧縮が効かない場合は raw ブロックに
/// フォールバックする。
#[expect(
    clippy::too_many_arguments,
    reason = "スクラッチを再利用したブロック出力の引数"
)]
fn emit_block(
    block: &[u8],
    dictionary_content: &[u8],
    frame_offset: usize,
    window_size: usize,
    is_last: bool,
    state: &mut FrameState,
    scratch: &mut EncoderScratch,
    output: &mut Vec<u8>,
) {
    // ブロック全体が同一バイトなら RLE ブロックが最小
    if block.len() > 1 && block.iter().all(|&b| b == block[0]) {
        write_block_header(block.len(), 1, is_last, output);
        output.push(block[0]);
        return;
    }

    // raw ブロックにフォールバックする場合に備え、状態の更新は
    // 圧縮ブロックを採用したときだけ確定させる。圧縮候補を作る過程で
    // リピートオフセットや Huffman テーブルを更新してしまうと、
    // raw を選んだときにデコーダの状態とずれる。
    let mut trial_state = *state;
    let header_pos = output.len();
    output.extend_from_slice(&[0u8; 3]);
    let ok = build_compressed_block_into(
        block,
        dictionary_content,
        frame_offset,
        window_size,
        &mut trial_state,
        scratch,
        output,
    );
    let payload_len = output.len() - (header_pos + 3);
    if ok && payload_len < block.len() {
        patch_block_header(
            payload_len,
            2,
            is_last,
            &mut output[header_pos..header_pos + 3],
        );
        *state = trial_state;
        scratch.commit_sequence_tables();
    } else {
        output.truncate(header_pos);
        scratch.discard_sequence_tables();
        emit_raw_block(block, is_last, output);
    }
}

/// 履歴付きで 1 ブロックを圧縮して書き込む。
///
/// `finder` はフレーム全体の入力を参照し、既に処理したブロックの位置も
/// ハッシュ表に登録済みである。圧縮が効かない場合は raw にフォールバックする。
fn emit_block_history(
    block: &[u8],
    block_start: usize,
    finder: &mut HistoryMatchFinder<'_>,
    is_last: bool,
    state: &mut FrameState,
    scratch: &mut EncoderScratch,
    output: &mut Vec<u8>,
) {
    // ブロック全体が同一バイトなら RLE ブロックが最小
    if block.len() > 1 && block.iter().all(|&b| b == block[0]) {
        write_block_header(block.len(), 1, is_last, output);
        output.push(block[0]);
        // 後続ブロックがこの内容を参照できるように履歴へ登録する
        for pos in block_start..block_start + block.len() {
            finder.insert(pos);
        }
        return;
    }

    // raw フォールバック時に備え、状態の更新は圧縮ブロックを
    // 採用したときだけ確定させる。ハッシュ表への履歴登録は、
    // 出力が raw でも圧縮でも同じバイト列を指すため巻き戻さない。
    let mut trial_state = *state;
    let mut ll_counts = [0u32; 36];
    let mut of_counts = [0u32; 32];
    let mut ml_counts = [0u32; 53];
    let Some(lit_len) = find_and_collect_history(
        block,
        block_start,
        finder,
        &mut trial_state.repeat_offsets,
        scratch,
        &mut ll_counts,
        &mut of_counts,
        &mut ml_counts,
    ) else {
        emit_raw_block(block, is_last, output);
        return;
    };
    let header_pos = output.len();
    output.extend_from_slice(&[0u8; 3]);
    let literals = &scratch.literals[..lit_len];
    match build_huffman_plan(literals, trial_state.last_tree_codes()) {
        Some(plan) if plan.total_size() < raw_literals_section_size(lit_len) => {
            write_compressed_literals_section(literals, &plan, output);
            if plan.new_tree {
                trial_state.set_last_tree_codes(&plan.codes);
            }
        }
        _ => {
            write_raw_literals_section(literals, output);
        }
    }
    let ok = write_sequences_from_codes(scratch, &ll_counts, &of_counts, &ml_counts, output);
    let payload_len = output.len() - (header_pos + 3);
    if ok && payload_len < block.len() {
        patch_block_header(
            payload_len,
            2,
            is_last,
            &mut output[header_pos..header_pos + 3],
        );
        *state = trial_state;
        scratch.commit_sequence_tables();
    } else {
        output.truncate(header_pos);
        scratch.discard_sequence_tables();
        emit_raw_block(block, is_last, output);
    }
}

/// フレーム全体で持ち回るエンコーダの状態。
#[derive(Clone, Copy)]
struct FrameState {
    /// リピートオフセットはフレームを通して引き継ぐ
    /// (RFC 8878 Section 3.1.1.5: 各 Compressed_Block は直前の
    /// Compressed_Block の終了値を引き継ぐ)
    repeat_offsets: [u64; 3],
    /// 直前に書いた Huffman テーブルの符号表 (Treeless モード判定用)。
    /// Compressed_Literals_Block を書いたときに更新し、
    /// フレーム開始時にリセットする
    last_tree_codes: [u32; 256],
    has_last_tree: bool,
}

impl FrameState {
    fn last_tree_codes(&self) -> Option<&[u32; 256]> {
        if self.has_last_tree {
            Some(&self.last_tree_codes)
        } else {
            None
        }
    }

    fn set_last_tree_codes(&mut self, codes: &[u32; 256]) {
        self.last_tree_codes = *codes;
        self.has_last_tree = true;
    }
}

/// 圧縮ブロックの内容 (リテラルセクション + シーケンスセクション) を組み立てる。
///
/// シーケンスが 1 つも見つからない場合は `false` を返す。
fn build_compressed_block_into(
    block: &[u8],
    dictionary_content: &[u8],
    frame_offset: usize,
    window_size: usize,
    state: &mut FrameState,
    scratch: &mut EncoderScratch,
    output: &mut Vec<u8>,
) -> bool {
    if !find_sequences(
        block,
        dictionary_content,
        window_size,
        frame_offset,
        &mut state.repeat_offsets,
        &mut scratch.sequences,
    ) {
        return false;
    }
    build_compressed_block_from_sequences_into(block, state, scratch, output)
}

/// シーケンス列から圧縮ブロックを組み立てる。
fn build_compressed_block_from_sequences_into(
    block: &[u8],
    state: &mut FrameState,
    scratch: &mut EncoderScratch,
    out: &mut Vec<u8>,
) -> bool {
    // マッチで覆われないリテラルを集める。短いリテラルが多いため、
    // 16 バイト未満は固定幅でコピーし、長さを超えた分は次の書き込みで
    // 上書きする。ブロック末尾と出力容量を超える場合だけ通常のコピーにする。
    let needed = block.len() + 16;
    if scratch.literals.len() < needed {
        scratch.literals.resize(needed, 0);
    }
    let lit_buf = scratch.literals.as_mut_slice();
    let mut lit_len = 0usize;
    let mut cursor = 0usize;
    let block_len = block.len();
    for sequence in &scratch.sequences {
        let start = cursor;
        let part_len = sequence.literals_length;
        let end = start + part_len;
        cursor = end + sequence.match_length;
        if part_len > 0 {
            if part_len <= 8 && start + 8 <= block_len {
                let c: [u8; 8] = block[start..start + 8].try_into().expect("8 bytes");
                lit_buf[lit_len..lit_len + 8].copy_from_slice(&c);
            } else if part_len <= 16 && start + 16 <= block_len {
                let c0: [u8; 8] = block[start..start + 8].try_into().expect("8 bytes");
                let c1: [u8; 8] = block[start + 8..start + 16].try_into().expect("8 bytes");
                lit_buf[lit_len..lit_len + 8].copy_from_slice(&c0);
                lit_buf[lit_len + 8..lit_len + 16].copy_from_slice(&c1);
            } else {
                lit_buf[lit_len..lit_len + part_len].copy_from_slice(&block[start..end]);
            }
            lit_len += part_len;
        }
    }
    let tail_len = block_len - cursor;
    if tail_len > 0 {
        lit_buf[lit_len..lit_len + tail_len].copy_from_slice(&block[cursor..]);
        lit_len += tail_len;
    }
    let literals = &scratch.literals[..lit_len];

    // リテラルセクション: Huffman 圧縮が有効なら使う
    match build_huffman_plan(literals, state.last_tree_codes()) {
        Some(plan) if plan.total_size() < raw_literals_section_size(lit_len) => {
            write_compressed_literals_section(literals, &plan, out);
            if plan.new_tree {
                state.set_last_tree_codes(&plan.codes);
            }
        }
        _ => {
            write_raw_literals_section(literals, out);
        }
    }
    write_sequences_section(scratch, out)
}

/// 見つけたマッチ (シーケンス)。
#[derive(Debug, Clone, Copy)]
struct Sequence {
    /// マッチの前にコピーするリテラル長
    literals_length: usize,
    /// リピートコードを反映したオフセット値
    offset_value: u32,
    /// マッチ長
    match_length: usize,
}

/// ハッシュチェーンによる貪欲マッチ探索。
struct MatchFinder<'a> {
    /// 圧縮対象の入力 (辞書内容 + 現在ブロック)
    input: &'a [u8],
    /// ハッシュバケットごとの直近 4 位置 (新しい順)
    slots: Vec<[i32; 4]>,
    /// 辞書内容だけのハッシュバケット。窓の外でも参照できるように分ける
    dictionary_head: Vec<i32>,
    /// 辞書内容だけのチェーン
    dictionary_chain: Vec<i32>,
    /// `input` 先頭のうち辞書内容であるバイト数
    dictionary_len: usize,
    /// このブロックのフレーム先頭からの位置
    frame_offset: usize,
    /// 出力側の参照を許す最大距離
    window_size: usize,
}

impl<'a> MatchFinder<'a> {
    fn new(
        input: &'a [u8],
        window_size: usize,
        dictionary_len: usize,
        frame_offset: usize,
    ) -> Self {
        Self {
            input,
            slots: vec![[-1; 4]; 1 << HASH_LOG],
            dictionary_head: if dictionary_len == 0 {
                Vec::new()
            } else {
                vec![-1; 1 << HASH_LOG]
            },
            dictionary_chain: vec![-1; dictionary_len],
            dictionary_len,
            frame_offset,
            window_size,
        }
    }

    /// 位置 `pos` の 4 バイトハッシュを返す。
    #[inline]
    fn hash_at(&self, pos: usize) -> usize {
        debug_assert!(pos + MIN_MATCH <= self.input.len());
        Self::hash(&self.input[pos..pos + MIN_MATCH])
    }

    /// 位置 `pos` をハッシュテーブルに登録する。
    fn insert(&mut self, pos: usize) {
        if pos + MIN_MATCH > self.input.len() {
            return;
        }
        let hash = self.hash_at(pos);
        self.insert_hashed(pos, hash);
    }

    /// 計算済みのハッシュを使って位置 `pos` を登録する。
    fn insert_hashed(&mut self, pos: usize, hash: usize) {
        if pos < self.dictionary_len {
            self.dictionary_chain[pos] = self.dictionary_head[hash];
            self.dictionary_head[hash] = pos as i32;
        }
        let slot = &mut self.slots[hash];
        slot[3] = slot[2];
        slot[2] = slot[1];
        slot[1] = slot[0];
        slot[0] = pos as i32;
    }

    fn hash(bytes: &[u8]) -> usize {
        debug_assert!(bytes.len() >= 4);
        let value = u32::from_le_bytes(bytes[..4].try_into().expect("4-byte slice"));
        (value.wrapping_mul(0x9E3779B1) >> (32 - HASH_LOG)) as usize
    }

    /// 計算済みのハッシュを使って最長マッチを探す。
    ///
    /// 出力側の参照先は `window_size` 以内に限る。辞書内容は窓の外でも参照する。
    /// 戻り値は (距離, 一致長)。
    fn find_match_hashed(
        &self,
        pos: usize,
        max_length: usize,
        hash: usize,
    ) -> Option<(usize, usize)> {
        let min_pos = pos.saturating_sub(self.window_size);
        let mut best: Option<(usize, usize)> = None;
        let [head, second, third, fourth] = self.slots[hash];
        // スロットは新しい順なので、窓より古い候補が現れたら
        // それ以降の候補もすべて窓の外である
        for candidate in [head, second, third, fourth] {
            if candidate < 0 || (candidate as usize) < min_pos {
                break;
            }
            self.consider_candidate(candidate, pos, max_length, Some(min_pos), &mut best);
        }
        // 辞書の内容は窓の外でも参照できる (RFC 8878 Section 5)。
        // 出力側のチェーンとは別に辿る。窓の内側にある辞書位置は
        // 上の探索でも見つかるが、長い方を残すので結果は同じである
        if self.dictionary_len > 0 {
            self.consider_dictionary_chain(self.dictionary_head[hash], pos, max_length, &mut best);
        }
        best
    }

    /// 候補 1 件を調べ、最長マッチを `best` に残す。
    ///
    /// `min_pos` を渡したときは、それより古い位置の候補を無視する。
    fn consider_candidate(
        &self,
        candidate: i32,
        pos: usize,
        max_length: usize,
        min_pos: Option<usize>,
        best: &mut Option<(usize, usize)>,
    ) {
        if candidate < 0 {
            return;
        }
        let cand = candidate as usize;
        if min_pos.is_some_and(|min_pos| cand < min_pos) {
            return;
        }
        let distance = pos - cand;
        // オフセットコードは 31 まで (RFC 8878 Section 3.1.1.3.2.1.1)。
        // 実オフセットは +3 してから符号化するので、その範囲に収まる距離だけ残す
        if distance > (u32::MAX as usize).saturating_sub(3) {
            return;
        }
        // 辞書の候補で、ブロック先頭がフレーム先頭でないときは、辞書の末尾を
        // またぐ一致を作らない。デコーダは辞書を使い切ったあとをフレーム先頭
        // からの出力として参照する (RFC 8878 Section 5) が、こちらの入力は
        // 「辞書 ++ このブロック」なので、辞書を越えた先のバイトは一致しない。
        // ブロック先頭がフレーム先頭なら並びは同じなので制限しない。
        let max_length = if self.frame_offset > 0 && cand < self.dictionary_len {
            max_length.min(self.dictionary_len - cand)
        } else {
            max_length
        };
        let length = common_prefix_len(self.input, cand, pos, max_length);
        if length >= MIN_MATCH && best.is_none_or(|(_, best_len)| length > best_len) {
            *best = Some((distance, length));
        }
    }

    /// 辞書のハッシュチェーンを辿り、最長マッチを `best` に残す。
    fn consider_dictionary_chain(
        &self,
        mut candidate: i32,
        pos: usize,
        max_length: usize,
        best: &mut Option<(usize, usize)>,
    ) {
        let mut tries = 0usize;
        while candidate >= 0 && tries < MAX_CHAIN_TRIES {
            let next = self.dictionary_chain[candidate as usize];
            self.consider_candidate(candidate, pos, max_length, None, best);
            candidate = next;
            tries += 1;
        }
    }
}

/// 参照元と参照先の共通接頭辞の長さを返す。
#[inline]
fn common_prefix_len(input: &[u8], cand: usize, pos: usize, max_length: usize) -> usize {
    // 一致長を数える。オーバーラップするマッチも生メモリ比較で正しい
    // (2 つの領域が等しいことは入力自身の周期性を意味し、
    // オーバーラップするコピーの結果と一致する)
    let a = &input[cand..cand + max_length];
    let b = &input[pos..pos + max_length];
    let (ac, ar) = a.as_chunks::<8>();
    let (bc, br) = b.as_chunks::<8>();
    let mut length = 0usize;
    // 8 バイトずつ比較して、長い一致をまとめて進める。
    for (ca, cb) in ac.iter().zip(bc.iter()) {
        let diff = u64::from_le_bytes(*ca) ^ u64::from_le_bytes(*cb);
        if diff != 0 {
            // 最初に異なるバイトは特定済みなので、バイト単位で読み直さない。
            return length + (diff.trailing_zeros() as usize >> 3);
        }
        length += 8;
    }
    for (&ba, &bb) in ar.iter().zip(br.iter()) {
        if ba != bb {
            break;
        }
        length += 1;
    }
    length
}

const HISTORY_PRIME: u64 = 58_295_818_150_454_627;

/// 辞書を使わず、フレーム全体を履歴として探索する。
struct HistoryMatchFinder<'a> {
    input: &'a [u8],
    /// 各バケットにはタグと直近の位置 (下位 24 ビット) を保存する。未登録は 0。
    slots: Vec<u32>,
    hash_shift: u32,
    hash_mask: usize,
    window_size: usize,
}

impl<'a> HistoryMatchFinder<'a> {
    fn new(input: &'a [u8], window_size: usize) -> Self {
        debug_assert!(input.len() < i32::MAX as usize);
        // 短い入力では表を縮める。最小でもハッシュの上位 1 ビットを使う。
        let slots = input
            .len()
            .min(1 << HISTORY_HASH_LOG)
            .next_power_of_two()
            .max(2);
        Self {
            input,
            slots: vec![0u32; slots],
            hash_shift: 64 - slots.ilog2(),
            hash_mask: slots - 1,
            window_size,
        }
    }

    /// 参照実装の ZSTD_hash7 と同じく、下位 7 バイトを使ってバケットを選ぶ。
    #[inline(always)]
    fn hash_and_tag(&self, word: u64) -> (usize, u32) {
        let h64 = (word << 8).wrapping_mul(HISTORY_PRIME);
        let hash = ((h64 >> self.hash_shift) as usize) & self.hash_mask;
        let tag = (((h64 >> 14) as u32) & 0xFF00_0000) | 0x0100_0000;
        (hash, tag)
    }

    /// 位置 `pos` から 8 バイトを読む (ハッシュ計算用)。
    ///
    /// 呼び出し側は `pos + HISTORY_HASH_READ_SIZE <= self.input.len()` を
    /// 保証すること。探索範囲とハッシュ表の候補位置はこの条件を満たす。
    #[inline(always)]
    fn word_at(&self, pos: usize) -> u64 {
        u64::from_le_bytes(
            *self.input[pos..]
                .first_chunk::<HISTORY_HASH_READ_SIZE>()
                .expect("history hash requires eight input bytes"),
        )
    }

    #[inline(always)]
    fn u32_at(&self, pos: usize) -> u32 {
        u32::from_le_bytes(*self.input[pos..].first_chunk::<4>().expect("4 input bytes"))
    }

    #[inline(always)]
    fn insert(&mut self, pos: usize) {
        if pos + HISTORY_HASH_READ_SIZE <= self.input.len() {
            let word = self.word_at(pos);
            let (hash, tag) = self.hash_and_tag(word);
            self.slots[hash] = tag | (pos as u32 & 0x00FF_FFFF);
        }
    }

    #[inline(always)]
    fn best_match_fixed(
        input: &[u8],
        slots: &mut [u32; 1 << HISTORY_HASH_LOG],
        win: usize,
        pos: usize,
        max_length: usize,
        repeat: usize,
    ) -> Option<(usize, usize)> {
        let word = u64::from_le_bytes(input[pos..pos + 8].try_into().expect("8 bytes"));
        let w32 = word as u32;
        let h64 = (word << 8).wrapping_mul(HISTORY_PRIME);
        let hash = (h64 >> (64 - HISTORY_HASH_LOG)) as usize;
        let tag = (((h64 >> 14) as u32) & 0xFF00_0000) | 0x0100_0000;
        let entry = tag | (pos as u32 & 0x00FF_FFFF);
        let prev = core::mem::replace(&mut slots[hash], entry);
        let repeat_hit = repeat <= pos
            && u32::from_le_bytes(
                input[pos - repeat..pos - repeat + 4]
                    .try_into()
                    .expect("4 bytes"),
            ) == w32;
        let (candidate, hash_hit) = if (prev ^ entry) < 0x0100_0000 {
            let dist = pos.wrapping_sub((prev & 0x00FF_FFFF) as usize) & 0x00FF_FFFF;
            if dist.wrapping_sub(1) < win.min(pos) {
                let cand = pos - dist;
                (
                    cand,
                    u32::from_le_bytes(input[cand..cand + 4].try_into().expect("4 bytes")) == w32,
                )
            } else {
                (0, false)
            }
        } else {
            (0, false)
        };
        if !hash_hit && !repeat_hit {
            return None;
        }
        let length = |candidate| {
            MIN_MATCH
                + common_prefix_len(
                    input,
                    candidate + MIN_MATCH,
                    pos + MIN_MATCH,
                    max_length - MIN_MATCH,
                )
        };
        if !repeat_hit {
            return Some((pos - candidate, length(candidate)));
        }
        let repeat_length = length(pos - repeat);
        if hash_hit && candidate != pos - repeat {
            let hash_length = length(candidate);
            if hash_length > repeat_length + 1 {
                return Some((pos - candidate, hash_length));
            }
        }
        Some((repeat, repeat_length))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "固定長ハッシュ表による高速探索の引数"
    )]
    #[inline(always)]
    fn scan_next_match_fixed(
        input: &[u8],
        slots: &mut [u32; 1 << HISTORY_HASH_LOG],
        win: usize,
        pos: &mut usize,
        search_end: usize,
        block_end: usize,
        literals_start: usize,
        r0: usize,
        r1: usize,
    ) -> Option<(usize, usize)> {
        if input.len() < 8 || search_end < MIN_MATCH {
            return None;
        }
        let limit = (search_end - MIN_MATCH).min(input.len() - 8);
        let mut p = *pos;
        if p <= limit {
            if let Some(m) = Self::best_match_fixed(input, slots, win, p, block_end - p, r1) {
                *pos = p;
                return Some(m);
            }
            p += 1;
        }
        while p <= limit {
            if let Some(m) = Self::best_match_fixed(input, slots, win, p, block_end - p, r0) {
                *pos = p;
                return Some(m);
            }
            // マッチの直後は密に探索し、不一致が続くと探索間隔を広げる。
            p += 1 + ((p - literals_start) >> 7);
        }
        *pos = p;
        None
    }

    /// ハッシュ候補とリピート候補の先頭 4 バイトを先に照合し、
    /// 合った候補だけブロック終端までの一致長を調べる。
    fn best_match(
        &mut self,
        pos: usize,
        max_length: usize,
        repeat: usize,
    ) -> Option<(usize, usize)> {
        let word = self.word_at(pos);
        let w32 = word as u32;
        let (hash, tag) = self.hash_and_tag(word);
        let entry = tag | (pos as u32 & 0x00FF_FFFF);
        let prev = core::mem::replace(&mut self.slots[hash], entry);
        let repeat_hit = repeat <= pos && self.u32_at(pos - repeat) == w32;
        let (candidate, hash_hit) = if (prev ^ entry) < 0x0100_0000 {
            let dist = pos.wrapping_sub((prev & 0x00FF_FFFF) as usize) & 0x00FF_FFFF;
            if dist > 0 && dist <= self.window_size && dist <= pos {
                let cand = pos - dist;
                (cand, self.u32_at(cand) == w32)
            } else {
                (0, false)
            }
        } else {
            (0, false)
        };
        if !hash_hit && !repeat_hit {
            return None;
        }
        let length = |candidate| {
            MIN_MATCH
                + common_prefix_len(
                    self.input,
                    candidate + MIN_MATCH,
                    pos + MIN_MATCH,
                    max_length - MIN_MATCH,
                )
        };
        if !repeat_hit {
            return Some((pos - candidate, length(candidate)));
        }
        let repeat_length = length(pos - repeat);
        if hash_hit && candidate != pos - repeat {
            let hash_length = length(candidate);
            // 後方延長前にリピートコードを使える候補なら、1 バイト短くても優先する。
            if hash_length > repeat_length + 1 {
                return Some((pos - candidate, hash_length));
            }
        }
        Some((repeat, repeat_length))
    }

    fn scan_next_match(
        &mut self,
        pos: &mut usize,
        search_end: usize,
        block_end: usize,
        literals_start: usize,
        r0: usize,
        r1: usize,
    ) -> Option<(usize, usize)> {
        let mut p = *pos;
        if p + MIN_MATCH <= search_end {
            if let Some(m) = self.best_match(p, block_end - p, r1) {
                *pos = p;
                return Some(m);
            }
            p += 1;
        }
        while p + MIN_MATCH <= search_end {
            if let Some(m) = self.best_match(p, block_end - p, r0) {
                *pos = p;
                return Some(m);
            }
            // マッチの直後は密に探索し、不一致が続くと探索間隔を広げる。
            p += 1 + ((p - literals_start) >> 7);
        }
        *pos = p;
        None
    }
}

/// ブロック内のシーケンス列を貪欲マッチングで求める。
///
/// `frame_offset` はこのブロックのフレーム先頭からの位置である。辞書への距離は
/// フレーム先頭基準で符号化する必要があるため、探索側へ渡す。
fn find_sequences(
    block: &[u8],
    dictionary_content: &[u8],
    window_size: usize,
    frame_offset: usize,
    repeat_offsets: &mut [u64; 3],
    sequences: &mut Vec<Sequence>,
) -> bool {
    sequences.clear();
    // 辞書内容 + ブロックを 1 つの入力として扱う。
    // 辞書がない場合はブロックをそのまま参照し、ブロックごとのコピーを避ける。
    let mut input_with_dictionary;
    let input: &[u8] = if dictionary_content.is_empty() {
        block
    } else {
        input_with_dictionary = Vec::with_capacity(dictionary_content.len() + block.len());
        input_with_dictionary.extend_from_slice(dictionary_content);
        input_with_dictionary.extend_from_slice(block);
        &input_with_dictionary
    };
    let dictionary_len = dictionary_content.len();
    let block_start = dictionary_len;
    let block_end = input.len();
    let mut finder = MatchFinder::new(input, window_size, dictionary_len, frame_offset);
    // 辞書の位置をハッシュチェーンへ登録する。これがないと辞書内容への
    // マッチが一切見つからない。
    for pos in 0..dictionary_len {
        finder.insert(pos);
    }

    // 未処理リテラルの開始位置
    let mut literals_start = block_start;
    let mut pos = block_start;
    while pos + MIN_MATCH <= block_end {
        // マッチはブロックの終端を超えて伸ばせない
        let max_length = block_end - pos;
        let hash = finder.hash_at(pos);
        match finder.find_match_hashed(pos, max_length, hash) {
            Some((distance, length)) => {
                // 参照元が辞書にあるかをローカル座標で判定し、距離をフレーム
                // 先頭基準に直す。デコーダはフレームの展開位置から距離を数える
                // ため、ブロックがフレーム先頭でないときはその分だけ距離が
                // 大きくなる (RFC 8878 Section 5: 辞書はフレームの直前の過去)。
                let Some(frame_distance) = (if pos - distance < dictionary_len {
                    distance.checked_add(frame_offset)
                } else {
                    Some(distance)
                }) else {
                    return false;
                };
                let Ok(offset_value) = u32::try_from(resolve_repeat(
                    frame_distance as u64,
                    pos == literals_start,
                    repeat_offsets,
                )) else {
                    return false;
                };
                sequences.push(Sequence {
                    literals_length: pos - literals_start,
                    offset_value,
                    match_length: length,
                });
                // マッチ範囲をハッシュテーブルに登録する。
                // 長いマッチでは内部位置を 4 バイトおきに間引いて
                // 登録コストを下げる。マッチの終端は必ず登録する。
                if length >= 32 {
                    for p in (pos..pos + length).step_by(4) {
                        finder.insert(p);
                    }
                    finder.insert(pos + length - 1);
                } else {
                    for p in pos..pos + length {
                        finder.insert(p);
                    }
                }
                pos += length;
                literals_start = pos;
            }
            None => {
                finder.insert_hashed(pos, hash);
                pos += SEARCH_STEP;
            }
        }
    }
    !sequences.is_empty()
}

#[cold]
#[inline(never)]
#[expect(
    clippy::too_many_arguments,
    reason = "小サイズ表向けフォールバック経路の引数"
)]
fn find_and_collect_history_small(
    block: &[u8],
    block_start: usize,
    finder: &mut HistoryMatchFinder<'_>,
    repeat_offsets: &mut [u64; 3],
    scratch: &mut EncoderScratch,
    ll_counts: &mut [u32; 36],
    of_counts: &mut [u32; 32],
    ml_counts: &mut [u32; 53],
) -> Option<usize> {
    scratch.codes.clear();
    let needed = block.len();
    if scratch.literals.len() < needed {
        scratch.literals.resize(needed, 0);
    }
    let lit_buf = scratch.literals.as_mut_slice();
    let mut lit_len = 0usize;
    let input_len = finder.input.len();
    let block_end = block_start + block.len();
    // マッチはブロック内に収めるが、ハッシュはフレーム末尾まで読み出せる。
    let search_end = block_end.min(input_len.saturating_sub(HISTORY_HASH_READ_SIZE - MIN_MATCH));
    let mut literals_start = block_start;
    let mut pos = block_start;
    let mut r0 = repeat_offsets[0] as u32;
    let mut r1 = repeat_offsets[1] as u32;
    let mut r2 = repeat_offsets[2] as u32;
    while let Some((distance, length)) = finder.scan_next_match(
        &mut pos,
        search_end,
        block_end,
        literals_start,
        r0 as usize,
        r1 as usize,
    ) {
        let mut match_start = pos;
        while match_start > literals_start
            && match_start > distance
            && finder.input[match_start - 1] == finder.input[match_start - distance - 1]
        {
            match_start -= 1;
        }
        let literals_length = match_start - literals_start;
        if literals_length > 0 {
            lit_buf[lit_len..lit_len + literals_length]
                .copy_from_slice(&finder.input[literals_start..match_start]);
            lit_len += literals_length;
        }
        let dist_u32 = distance as u32;
        let offset_value = if literals_length != 0 {
            if dist_u32 == r0 {
                1
            } else if dist_u32 == r1 {
                r1 = r0;
                r0 = dist_u32;
                2
            } else if dist_u32 == r2 {
                r2 = r1;
                r1 = r0;
                r0 = dist_u32;
                3
            } else {
                r2 = r1;
                r1 = r0;
                r0 = dist_u32;
                dist_u32.checked_add(3)?
            }
        } else if dist_u32 == r1 {
            r1 = r0;
            r0 = dist_u32;
            1
        } else if dist_u32 == r2 {
            r2 = r1;
            r1 = r0;
            r0 = dist_u32;
            2
        } else if r0 >= 2 && dist_u32 == r0 - 1 {
            r2 = r1;
            r1 = r0;
            r0 = dist_u32;
            3
        } else {
            r2 = r1;
            r1 = r0;
            r0 = dist_u32;
            dist_u32.checked_add(3)?
        };
        let match_length = (length + (pos - match_start)) as u32;
        let of_code = 31 - offset_value.leading_zeros();
        let of_extra = u64::from(offset_value - (1u32 << of_code));
        let (ll_code, ll_extra) = literals_length_code(literals_length as u32);
        let (ml_code, ml_extra) = match_length_code(match_length);
        let ll_extra_bits = u32::from(LITERALS_LENGTH_EXTRA_BITS[usize::from(ll_code)]);
        let ml_extra_bits = u32::from(MATCH_LENGTH_EXTRA_BITS[usize::from(ml_code)]);
        let extras = u64::from(ll_extra)
            | (u64::from(ml_extra) << ll_extra_bits)
            | (of_extra << (ll_extra_bits + ml_extra_bits));
        let extra_bits = (ll_extra_bits + ml_extra_bits + of_code) as u8;
        scratch.codes.push(SequenceCode {
            ll: ll_code,
            of: of_code as u8,
            ml: ml_code,
            extras,
            extra_bits,
        });
        ll_counts[usize::from(ll_code)] += 1;
        of_counts[usize::from(of_code as u8)] += 1;
        ml_counts[usize::from(ml_code)] += 1;
        if length > 6 {
            for offset in [1, 2, 3, 4, length - 2, length - 1] {
                finder.insert(pos + offset);
            }
        } else {
            for offset in 1..length {
                finder.insert(pos + offset);
            }
        }
        pos += length;
        literals_start = pos;
    }
    repeat_offsets[0] = u64::from(r0);
    repeat_offsets[1] = u64::from(r1);
    repeat_offsets[2] = u64::from(r2);
    while pos < block_end {
        finder.insert(pos);
        pos += 1;
    }
    if scratch.codes.is_empty() {
        return None;
    }
    let tail_len = block_end - literals_start;
    if tail_len > 0 {
        lit_buf[lit_len..lit_len + tail_len]
            .copy_from_slice(&finder.input[literals_start..block_end]);
        lit_len += tail_len;
    }
    Some(lit_len)
}

/// ブロックをまたぐ履歴を参照してシーケンス列を求める。
///
/// `finder` はフレーム全体の入力を参照し、処理済みブロックの位置も
/// ハッシュ表に登録済みである。`block_start` は入力全体でのブロック先頭位置。
///
/// ブロック末の未登録位置も、次のブロックから参照できるように登録する。
#[expect(
    clippy::too_many_arguments,
    reason = "シーケンスとリテラルを同時収集する引数"
)]
fn find_and_collect_history(
    block: &[u8],
    block_start: usize,
    finder: &mut HistoryMatchFinder<'_>,
    repeat_offsets: &mut [u64; 3],
    scratch: &mut EncoderScratch,
    ll_counts: &mut [u32; 36],
    of_counts: &mut [u32; 32],
    ml_counts: &mut [u32; 53],
) -> Option<usize> {
    let Ok(slots) = <&mut [u32; 1 << HISTORY_HASH_LOG]>::try_from(finder.slots.as_mut_slice())
    else {
        return find_and_collect_history_small(
            block,
            block_start,
            finder,
            repeat_offsets,
            scratch,
            ll_counts,
            of_counts,
            ml_counts,
        );
    };
    scratch.codes.clear();
    let needed = block.len() + 16;
    if scratch.literals.len() < needed {
        scratch.literals.resize(needed, 0);
    }
    let mut lit_out = &mut scratch.literals[..needed];
    let input = finder.input;
    let input_len = input.len();
    let win = finder.window_size;
    let block_end = block_start + block.len();
    // マッチはブロック内に収めるが、ハッシュはフレーム末尾まで読み出せる。
    let search_end = block_end.min(input_len.saturating_sub(HISTORY_HASH_READ_SIZE - MIN_MATCH));
    let mut literals_start = block_start;
    let mut pos = block_start;
    let mut r0 = repeat_offsets[0] as u32;
    let mut r1 = repeat_offsets[1] as u32;
    let mut r2 = repeat_offsets[2] as u32;
    while let Some((distance, length)) = HistoryMatchFinder::scan_next_match_fixed(
        input,
        slots,
        win,
        &mut pos,
        search_end,
        block_end,
        literals_start,
        r0 as usize,
        r1 as usize,
    ) {
        // 同じ距離のまま、まだ消費していないリテラルをマッチに取り込む。
        let mut match_start = pos;
        let back_limit = literals_start.max(distance);
        while match_start > back_limit
            && input[match_start - 1] == input[match_start - distance - 1]
        {
            match_start -= 1;
        }
        let literals_length = match_start - literals_start;
        if literals_length <= 16 && literals_start + 16 <= input_len && lit_out.len() >= 16 {
            let c: [u8; 16] = input[literals_start..literals_start + 16]
                .try_into()
                .expect("16 bytes");
            lit_out[..16].copy_from_slice(&c);
            lit_out = &mut lit_out[literals_length..];
        } else if literals_length > 0 {
            lit_out[..literals_length].copy_from_slice(&input[literals_start..match_start]);
            lit_out = &mut lit_out[literals_length..];
        }
        // 後方延長でリテラル長が 0 になることがある。延長後の長さで
        // 距離を一度だけ符号化する。状態は圧縮ブロック採用時に確定する。
        let dist_u32 = distance as u32;
        let offset_value = if literals_length != 0 {
            if dist_u32 == r0 {
                1
            } else if dist_u32 == r1 {
                r1 = r0;
                r0 = dist_u32;
                2
            } else if dist_u32 == r2 {
                r2 = r1;
                r1 = r0;
                r0 = dist_u32;
                3
            } else {
                r2 = r1;
                r1 = r0;
                r0 = dist_u32;
                dist_u32.checked_add(3)?
            }
        } else if dist_u32 == r1 {
            r1 = r0;
            r0 = dist_u32;
            1
        } else if dist_u32 == r2 {
            r2 = r1;
            r1 = r0;
            r0 = dist_u32;
            2
        } else if r0 >= 2 && dist_u32 == r0 - 1 {
            r2 = r1;
            r1 = r0;
            r0 = dist_u32;
            3
        } else {
            r2 = r1;
            r1 = r0;
            r0 = dist_u32;
            dist_u32.checked_add(3)?
        };
        let match_length = (length + (pos - match_start)) as u32;
        let of_code = 31 - offset_value.leading_zeros();
        let of_extra = u64::from(offset_value - (1u32 << of_code));
        let (ll_code, ml_code, extras, extra_bits) = if literals_length < 16 && match_length <= 34 {
            (
                literals_length as u8,
                (match_length - 3) as u8,
                of_extra,
                of_code as u8,
            )
        } else {
            let (ll_code, ll_extra) = literals_length_code(literals_length as u32);
            let (ml_code, ml_extra) = match_length_code(match_length);
            let ll_extra_bits = u32::from(LITERALS_LENGTH_EXTRA_BITS[usize::from(ll_code)]);
            let ml_extra_bits = u32::from(MATCH_LENGTH_EXTRA_BITS[usize::from(ml_code)]);
            (
                ll_code,
                ml_code,
                u64::from(ll_extra)
                    | (u64::from(ml_extra) << ll_extra_bits)
                    | (of_extra << (ll_extra_bits + ml_extra_bits)),
                (ll_extra_bits + ml_extra_bits + of_code) as u8,
            )
        };
        scratch.codes.push(SequenceCode {
            ll: ll_code,
            of: of_code as u8,
            ml: ml_code,
            extras,
            extra_bits,
        });
        ll_counts[usize::from(ll_code)] += 1;
        of_counts[usize::from(of_code as u8)] += 1;
        ml_counts[usize::from(ml_code)] += 1;
        // pos は探索時に登録済み。両端だけを位置順に登録し、次の探索に
        // 近い候補を残す。短いマッチでは両端が重なるので全体を 1 回辿る。
        if pos + length + 7 <= input_len {
            let s = &input[pos..pos + length + 7];
            let mut ins_w = |p: usize, w: u64| {
                let h64 = (w << 8).wrapping_mul(HISTORY_PRIME);
                let hash = (h64 >> (64 - HISTORY_HASH_LOG)) as usize;
                let tag = (((h64 >> 14) as u32) & 0xFF00_0000) | 0x0100_0000;
                slots[hash] = tag | (p as u32 & 0x00FF_FFFF);
            };
            if length > 6 {
                ins_w(
                    pos + 1,
                    u64::from_le_bytes(s[1..9].try_into().expect("8 bytes")),
                );
                ins_w(
                    pos + 2,
                    u64::from_le_bytes(s[2..10].try_into().expect("8 bytes")),
                );
                ins_w(
                    pos + 3,
                    u64::from_le_bytes(s[3..11].try_into().expect("8 bytes")),
                );
                ins_w(
                    pos + 4,
                    u64::from_le_bytes(s[4..12].try_into().expect("8 bytes")),
                );
                ins_w(
                    pos + length - 2,
                    u64::from_le_bytes(s[length - 2..length + 6].try_into().expect("8 bytes")),
                );
                ins_w(
                    pos + length - 1,
                    u64::from_le_bytes(s[length - 1..length + 7].try_into().expect("8 bytes")),
                );
            } else {
                for offset in 1..length {
                    ins_w(
                        pos + offset,
                        u64::from_le_bytes(s[offset..offset + 8].try_into().expect("8 bytes")),
                    );
                }
            }
        } else {
            let mut ins = |p: usize| {
                if p + HISTORY_HASH_READ_SIZE <= input_len {
                    let w = u64::from_le_bytes(input[p..p + 8].try_into().expect("8 bytes"));
                    let h64 = (w << 8).wrapping_mul(HISTORY_PRIME);
                    let hash = (h64 >> (64 - HISTORY_HASH_LOG)) as usize;
                    let tag = (((h64 >> 14) as u32) & 0xFF00_0000) | 0x0100_0000;
                    slots[hash] = tag | (p as u32 & 0x00FF_FFFF);
                }
            };
            if length > 6 {
                for offset in [1, 2, 3, 4, length - 2, length - 1] {
                    ins(pos + offset);
                }
            } else {
                for offset in 1..length {
                    ins(pos + offset);
                }
            }
        }
        pos += length;
        literals_start = pos;
    }
    repeat_offsets[0] = u64::from(r0);
    repeat_offsets[1] = u64::from(r1);
    repeat_offsets[2] = u64::from(r2);
    // ブロック末の未登録位置を、次ブロックの履歴として登録する。
    // ループを抜けた時点の pos はまだ未登録である。
    while pos < block_end {
        finder.insert(pos);
        pos += 1;
    }
    if scratch.codes.is_empty() {
        return None;
    }
    let tail_len = block_end - literals_start;
    if tail_len > 0 {
        lit_out[..tail_len].copy_from_slice(&input[literals_start..block_end]);
        lit_out = &mut lit_out[tail_len..];
    }
    Some(needed - lit_out.len())
}

/// Huffman コード長の上限 (RFC 8878 Section 4.2.1)。
const MAX_CODE_LENGTH: u8 = 11;
/// 4 ストリーム形式に切り替えるリテラル数の閾値
/// (参照実装 ZSTD_compressLiterals と同じ 256)。
const FOUR_STREAMS_MIN_LITERALS: usize = 256;

/// Huffman 符号化したリテラルセクションの計画。
struct HuffmanPlan {
    /// シンボルごとのパック済み符号 ((コード値 << 8) | ビット数)
    codes: [u32; 256],
    /// テーブル記述を新たに書くか (false なら Treeless モード)
    new_tree: bool,
    /// テーブル記述のバイト列 (Treeless モードでは None)
    tree_description: Option<Vec<u8>>,
    /// 4 ストリーム形式かどうか
    four_streams: bool,
    /// 各ストリームの (シンボル数, ビットストリームのバイト数)
    streams: [(usize, usize); 4],
    stream_count: usize,
    /// セクション全体のバイト数 (ヘッダ含む)
    total_size: usize,
}

impl HuffmanPlan {
    /// 計画の全体サイズを返す。
    fn total_size(&self) -> usize {
        self.total_size
    }
}

/// Huffman 木の最大ノード数 (葉 256 個 + 内部ノード 255 個)。
const HUFFMAN_MAX_NODES: usize = 511;

/// 頻度表から Huffman 木を構築して各シンボルの深度を求める。
///
/// 戻り値は (各シンボルの深度, 最大深度)。不在シンボルの深度は 0。
///
/// 頻度昇順に並べた葉の列と、生成順に並ぶ内部ノードの列から順に
/// 取り出す方式 (2 本の待ち行列) を使う。内部ノードの頻度は生成順に
/// 単調増加するため、どちらの列も先頭が最小であり、両者の先頭を
/// 比べるだけで最小の 2 ノードを取り出せる。
/// 同一頻度のときの優先順位は「葉 (シンボル昇順) → 内部ノード (生成順)」
/// で、アリーナ方式 + 二分ヒープで `(頻度, 生成順)` を比較した場合と
/// 同じ木になる。
/// 最大深度が `max_table_log` を超える場合は長さ制限再均衡を行う。
fn build_huffman_depths_limited(counts: &[u32; 256], max_table_log: u8) -> ([u8; 256], u8) {
    // 葉を (頻度, シンボル) 昇順に並べる。頻度は 32 ビット、シンボルは
    // 8 ビットなので 1 個の u64 に詰めて比較できる。
    let mut leaves = [0u64; 256];
    let mut leaf_count = 0usize;
    for (symbol, &count) in counts.iter().enumerate() {
        if count > 0 {
            leaves[leaf_count] = (u64::from(count) << 8) | symbol as u64;
            leaf_count += 1;
        }
    }
    if leaf_count < 2 {
        // 葉が 1 個以下では木を作れない (呼び出し側で除外されている)
        return ([0u8; 256], 0);
    }
    for gap in [121usize, 40, 13, 4, 1] {
        for i in gap..leaf_count {
            let v = leaves[i];
            let mut j = i;
            while j >= gap && leaves[j - gap] > v {
                leaves[j] = leaves[j - gap];
                j -= gap;
            }
            leaves[j] = v;
        }
    }

    // 内部ノードの頻度 (生成順)
    let mut internal_counts = [0u32; 256];
    let mut internal_count = 0usize;
    // ノード配列: 葉が 0..leaf_count、内部ノードがその後に生成順で並ぶ。
    // 親の添字だけを保持する。根は u16::MAX (親なし)。
    let mut parents = [u16::MAX; HUFFMAN_MAX_NODES];
    let node_total = leaf_count * 2 - 1;
    let mut leaf_cursor = 0usize;
    let mut internal_cursor = 0usize;
    while internal_count + 1 < leaf_count {
        // 最小の 2 ノードを取り出す。頻度が同じなら葉が先
        // (葉の添字は常に内部ノードの添字より小さい)。
        let mut pair = [0usize; 2];
        for slot in pair.iter_mut() {
            let take_leaf = if internal_cursor >= internal_count {
                true
            } else if leaf_cursor >= leaf_count {
                false
            } else {
                (leaves[leaf_cursor] >> 8) <= u64::from(internal_counts[internal_cursor])
            };
            if take_leaf {
                *slot = leaf_cursor;
                leaf_cursor += 1;
            } else {
                *slot = leaf_count + internal_cursor;
                internal_cursor += 1;
            }
        }
        // 2 つを合わせた内部ノードを作る。頻度の和は単調増加する。
        let parent = leaf_count + internal_count;
        let first = if pair[0] < leaf_count {
            (leaves[pair[0]] >> 8) as u32
        } else {
            internal_counts[pair[0] - leaf_count]
        };
        let second = if pair[1] < leaf_count {
            (leaves[pair[1]] >> 8) as u32
        } else {
            internal_counts[pair[1] - leaf_count]
        };
        internal_counts[internal_count] = first + second;
        internal_count += 1;
        parents[pair[0]] = parent as u16;
        parents[pair[1]] = parent as u16;
    }

    // 親の添字は常に子より大きいので、添字の大きい方から処理すれば
    // 1 回の走査で各ノードの根からの深さが求まる。
    let mut node_depths = [0u8; HUFFMAN_MAX_NODES];
    for index in (0..node_total).rev() {
        let parent = parents[index];
        if parent != u16::MAX {
            node_depths[index] = node_depths[usize::from(parent)] + 1;
        }
    }

    let mut max_depth = 0u8;
    for &d in &node_depths[..leaf_count] {
        max_depth = max_depth.max(d);
    }

    if max_depth > max_table_log {
        let limit = max_table_log;
        let target = 1i32 << limit;
        let mut kraft = 0i32;
        for d in &mut node_depths[..leaf_count] {
            if *d > limit {
                *d = limit;
            }
            kraft += 1i32 << (limit - *d);
        }
        let mut excess = kraft - target;
        if excess > 0 {
            for d in &mut node_depths[..leaf_count] {
                while *d < limit && excess > 0 {
                    *d += 1;
                    excess -= 1i32 << (limit - *d);
                }
                if excess <= 0 {
                    break;
                }
            }
        }
        if excess < 0 {
            let mut shortage = (-excess) as u32;
            while shortage > 0 {
                let max_shift = 31 - shortage.leading_zeros();
                let min_d = limit - (max_shift as u8);
                for index in (0..leaf_count).rev() {
                    let d = node_depths[index];
                    if d >= min_d {
                        let gain = 1u32 << (limit - d);
                        node_depths[index] = d - 1;
                        shortage -= gain;
                        break;
                    }
                }
            }
        }
        max_depth = limit;
    }

    debug_assert_eq!(
        node_depths[..leaf_count]
            .iter()
            .map(|&d| 1u32 << (max_depth - d))
            .sum::<u32>(),
        1u32 << max_depth
    );

    let mut depths = [0u8; 256];
    for index in 0..leaf_count {
        let symbol = (leaves[index] & 0xFF) as u8;
        depths[usize::from(symbol)] = node_depths[index];
    }
    (depths, max_depth)
}

/// Huffman 符号化の結果 (重み列・最大コード長・canonical 符号)。
pub struct HuffmanEncoding {
    /// シンボルごとの重み (0 は不在)。長さ = 最後の present シンボル + 1
    pub weights: Vec<u8>,
    /// コード長の最大値
    pub max_bits: u8,
    /// シンボルごとの (コード値, ビット数)
    pub codes: Vec<(u32, u8)>,
}

/// 頻度表からコード長上限を満たす Huffman 重みと canonical 符号を作る。
///
/// 最大深度が `max_table_log` を超えるときは Kraft 和に基づく
/// 長さ制限再均衡で `max_table_log` 以下に収める。
pub fn build_huffman_table(counts: &[u32; 256], max_table_log: u8) -> Option<HuffmanEncoding> {
    let present = counts.iter().filter(|&&c| c > 0).count();
    if present < 2 {
        // シンボルが 2 つ未満では Huffman 符号を作れない
        return None;
    }
    // 表せる深さの範囲と、シンボル数を表すのに必要な最小の深さを検査する。
    // これを満たさないと完全な木を max_table_log 以下に収められない。
    let min_depth = (usize::BITS - (present - 1).leading_zeros()) as u8;
    if !(5..=MAX_CODE_LENGTH).contains(&max_table_log) || max_table_log < min_depth {
        return None;
    }

    let (depths, max_bits) = build_huffman_depths_limited(counts, max_table_log);

    // 重みへの変換 (RFC 8878 Section 4.2.1: Weight = Max_Number_of_Bits + 1 - Number_of_Bits)
    let last_present = (0..256)
        .rev()
        .find(|&s| counts[s] > 0)
        .expect("present is at least 2");
    let mut weights = vec![0u8; last_present + 1];
    for symbol in 0..=last_present {
        if counts[symbol] > 0 {
            weights[symbol] = max_bits + 1 - depths[symbol];
        }
    }

    // canonical 符号の割り当て (参照実装 HUF_buildCTableFromTree と同じ手順:
    // ランクごとの開始コード値を長いコードから決め、同一ランク内は
    // シンボル昇順で割り当てる。デコーダのテーブル構築順序と一致する)
    let mut nb_per_rank = [0u32; 13];
    for &weight in &weights {
        if weight > 0 {
            nb_per_rank[usize::from(max_bits + 1 - weight)] += 1;
        }
    }
    let mut val_per_rank = [0u32; 13];
    let mut min_value = 0u32;
    for nb in (1..=usize::from(max_bits)).rev() {
        val_per_rank[nb] = min_value;
        min_value += nb_per_rank[nb];
        min_value >>= 1;
    }
    let mut codes = vec![(0u32, 0u8); 256];
    for nb in (1..=usize::from(max_bits)).rev() {
        for symbol in 0..=last_present {
            let weight = weights[symbol];
            if weight > 0 && usize::from(max_bits + 1 - weight) == nb {
                codes[symbol] = (val_per_rank[nb], nb as u8);
                val_per_rank[nb] += 1;
            }
        }
    }

    Some(HuffmanEncoding {
        weights,
        max_bits,
        codes,
    })
}

/// 生リテラルのセクションサイズ (ヘッダ込み) を計算する。
fn raw_literals_section_size(regenerated: usize) -> usize {
    let header = if regenerated < 32 {
        1
    } else if regenerated < 4096 {
        2
    } else {
        3
    };
    header + regenerated
}

/// 各ストリームのビット数とバイト数を正確に計算する。
fn measure_huffman_streams(
    four_streams: bool,
    max_symbol: usize,
    counts: &[u32; 256],
    stream_counts: &[[u32; 256]; 4],
    stream_lens: &[usize; 4],
    packed_codes: &[u32; 256],
) -> ([(usize, usize); 4], usize) {
    let mut streams = [(0usize, 0usize); 4];
    let mut streams_size = 0usize;
    if four_streams {
        for s in 0..4 {
            let mut bits = 0u64;
            let sc = &stream_counts[s];
            for sym in 0..=max_symbol {
                bits += u64::from(sc[sym]) * u64::from(packed_codes[sym] & 0xFF);
            }
            // 終端 1 ビットを含めてバイト境界に切り上げる
            let bytes = (bits + 1).div_ceil(8) as usize;
            streams[s] = (stream_lens[s], bytes);
            streams_size += bytes;
        }
    } else {
        let mut bits = 0u64;
        for sym in 0..=max_symbol {
            bits += u64::from(counts[sym]) * u64::from(packed_codes[sym] & 0xFF);
        }
        // 終端 1 ビットを含めてバイト境界に切り上げる
        let bytes = (bits + 1).div_ceil(8) as usize;
        streams[0] = (stream_lens[0], bytes);
        streams_size = bytes;
    }
    (streams, streams_size)
}

/// リテラルを Huffman 圧縮する計画を立てる。
///
/// Huffman が使えない・得にならない場合は `None` を返す。
/// `last_tree_codes` は直前のブロックの Huffman 符号表で、
/// 再利用するほうが有利な場合は Treeless モードとして計画する。
fn build_huffman_plan(
    literals: &[u8],
    last_tree_codes: Option<&[u32; 256]>,
) -> Option<HuffmanPlan> {
    if literals.is_empty() {
        return None;
    }

    // ストリーム構成 (参照実装 ZSTD_compressLiterals と同じ 256 の閾値)
    let four_streams = literals.len() >= FOUR_STREAMS_MIN_LITERALS;
    // 頻度表を作る
    let mut counts = [0u32; 256];
    let mut stream_counts = [[0u32; 256]; 4];
    let mut stream_lens = [0usize; 4];
    let stream_count = if four_streams {
        let chunk = literals.len().div_ceil(4);
        stream_lens = [chunk, chunk, chunk, literals.len() - chunk * 3];
        let mut cursor = 0usize;
        for s in 0..4 {
            let slice = &literals[cursor..cursor + stream_lens[s]];
            let sc = &mut stream_counts[s];
            let mut c1 = [0u32; 256];
            let mut c2 = [0u32; 256];
            let mut c3 = [0u32; 256];
            let (chunks, rem) = slice.as_chunks::<4>();
            for &[b0, b1, b2, b3] in chunks {
                sc[usize::from(b0)] += 1;
                c1[usize::from(b1)] += 1;
                c2[usize::from(b2)] += 1;
                c3[usize::from(b3)] += 1;
            }
            for &byte in rem {
                sc[usize::from(byte)] += 1;
            }
            for i in 0..256 {
                sc[i] += c1[i] + c2[i] + c3[i];
            }
            cursor += stream_lens[s];
        }
        for i in 0..256 {
            counts[i] = stream_counts[0][i]
                + stream_counts[1][i]
                + stream_counts[2][i]
                + stream_counts[3][i];
        }
        4
    } else {
        stream_lens[0] = literals.len();
        for &byte in literals {
            counts[usize::from(byte)] += 1;
        }
        1
    };

    let largest = counts.iter().copied().max().expect("counts are not empty");
    let len = literals.len() as u32;
    // 単一シンボルのランは別の手段 (RLE) が最適なので Huffman は使わない
    if largest == len {
        return None;
    }
    // 圧縮余地がほとんどない場合は生リテラルのままにする
    // (参照実装 HUF_compress_internal と同じヒューリスティック)
    if largest <= (len >> 7) + 4 {
        return None;
    }

    let max_symbol = (0..256)
        .rev()
        .find(|&s| counts[s] > 0)
        .expect("counts are not empty");

    let jump_size = if four_streams { 6 } else { 0 };
    let header_size = literals_header_size(literals.len());

    let prev_candidate = last_tree_codes.and_then(|prev_codes| {
        for sym in 0..=max_symbol {
            if counts[sym] > 0 && (prev_codes[sym] & 0xFF) == 0 {
                return None;
            }
        }
        Some(measure_huffman_streams(
            four_streams,
            max_symbol,
            &counts,
            &stream_counts,
            &stream_lens,
            prev_codes,
        ))
    });

    // テーブルログの決定 (参照実装 HUF_optimalTableLog の安価な評価と同じ式)
    let len_u32 = literals.len() as u32;
    let max_bits_src = 31 - (len_u32 - 1).leading_zeros();
    let max_bits_src = max_bits_src.saturating_sub(1);
    let min_bits_src = 31 - len_u32.leading_zeros() + 1;
    let min_bits_symbol = 31 - (max_symbol as u32).leading_zeros() + 2;
    let min_bits = min_bits_src.min(min_bits_symbol);
    let table_log = max_bits_src
        .min(u32::from(MAX_CODE_LENGTH))
        .max(min_bits)
        .clamp(5, u32::from(MAX_CODE_LENGTH)) as u8;

    // 木を構築する (深度上限を満たすよう長さ制限再均衡を行う)
    let Some(encoding) = build_huffman_table(&counts, table_log) else {
        let (prev_streams, prev_streams_size) = prev_candidate?;
        let prev_codes = *last_tree_codes.expect("prev_candidate implies last_tree_codes");
        return Some(HuffmanPlan {
            codes: prev_codes,
            new_tree: false,
            tree_description: None,
            four_streams,
            streams: prev_streams,
            stream_count,
            total_size: header_size + jump_size + prev_streams_size,
        });
    };

    let mut packed_codes = [0u32; 256];
    for (sym, &(code, nb)) in encoding.codes.iter().enumerate() {
        packed_codes[sym] = (code << 8) | u32::from(nb);
    }
    let (new_streams, new_streams_size) = measure_huffman_streams(
        four_streams,
        max_symbol,
        &counts,
        &stream_counts,
        &stream_lens,
        &packed_codes,
    );

    if let Some((prev_streams, prev_streams_size)) = prev_candidate
        && prev_streams_size <= new_streams_size + 2
    {
        let prev_codes = *last_tree_codes.expect("prev_candidate implies last_tree_codes");
        return Some(HuffmanPlan {
            codes: prev_codes,
            new_tree: false,
            tree_description: None,
            four_streams,
            streams: prev_streams,
            stream_count,
            total_size: header_size + jump_size + prev_streams_size,
        });
    }

    // テーブル記述を組み立てる (4 ビット直接表現または FSE 圧縮重み)
    // 明示する重みは「最後の present シンボルの手前」まで
    // (最後の重みはデコーダが推定する: RFC 8878 Section 4.2.1)
    let explicit_count = encoding.weights.len() - 1;
    // FSE 圧縮を試し、直接表現の半分未満なら使う
    // (参照実装 HUF_writeCTable_wksp と同じ条件)
    let fse_description = build_fse_weight_description(&encoding.weights);
    let tree_description = match fse_description {
        Some(fse) if fse.len() > 1 && fse.len() < explicit_count / 2 => Some(fse),
        _ if explicit_count <= 128 => {
            // 直接表現 (4 ビット詰め)
            let mut description = vec![0u8; 1 + explicit_count.div_ceil(2)];
            description[0] = 127 + explicit_count as u8;
            for (index, &weight) in encoding.weights[..explicit_count].iter().enumerate() {
                if index % 2 == 0 {
                    description[1 + index / 2] |= weight << 4;
                } else {
                    description[1 + index / 2] |= weight;
                }
            }
            Some(description)
        }
        // 直接表現が使えず FSE 圧縮も条件を満たさないなら新テーブル記述を諦める
        _ => None,
    };

    let Some(tree_description) = tree_description else {
        let (prev_streams, prev_streams_size) = prev_candidate?;
        let prev_codes = *last_tree_codes.expect("prev_candidate implies last_tree_codes");
        return Some(HuffmanPlan {
            codes: prev_codes,
            new_tree: false,
            tree_description: None,
            four_streams,
            streams: prev_streams,
            stream_count,
            total_size: header_size + jump_size + prev_streams_size,
        });
    };

    // 新しいテーブルを書くか、Treeless で再利用するか
    if let Some((prev_streams, prev_streams_size)) = prev_candidate
        && prev_streams_size <= tree_description.len() + new_streams_size
    {
        let prev_codes = *last_tree_codes.expect("prev_candidate implies last_tree_codes");
        return Some(HuffmanPlan {
            codes: prev_codes,
            new_tree: false,
            tree_description: None,
            four_streams,
            streams: prev_streams,
            stream_count,
            total_size: header_size + jump_size + prev_streams_size,
        });
    }

    // セクション全体のサイズを見積もる (ヘッダ + テーブル記述 + ストリーム)
    let compressed_size = tree_description.len() + jump_size + new_streams_size;
    let total = header_size + compressed_size;

    Some(HuffmanPlan {
        codes: packed_codes,
        new_tree: true,
        tree_description: Some(tree_description),
        four_streams,
        streams: new_streams,
        stream_count,
        total_size: total,
    })
}

/// リテラル数からリテラルセクションヘッダのバイト数を求める。
fn literals_header_size(regenerated: usize) -> usize {
    if regenerated < 1024 {
        3
    } else if regenerated < 16384 {
        4
    } else {
        5
    }
}

/// Huffman 重み列を FSE 圧縮したテーブル記述を作る。
///
/// 参照実装 HUF_compressWeights と同じ構成:
/// accuracy log は 6 以下、重みのアルファベットは 0..=11、
/// 正規化では「1 未満」確率を使わない。
/// 圧縮できない状況 (シンボルが 1 種類だけ等) では `None` を返す。
pub fn build_fse_weight_description(weights: &[u8]) -> Option<Vec<u8>> {
    // 重みの個数は 256 以下、各重みは 0..=11 である (最後の 1 個は推定する)
    if weights.is_empty() || weights.len() > 256 || weights.iter().any(|&weight| weight > 11) {
        return None;
    }
    let explicit = &weights[..weights.len() - 1];
    if explicit.len() <= 1 {
        return None;
    }
    let mut counts = [0u32; 12];
    let mut max_weight_symbol = 0usize;
    for &weight in explicit {
        counts[usize::from(weight)] += 1;
        max_weight_symbol = max_weight_symbol.max(usize::from(weight));
    }
    let largest = counts.iter().copied().max().expect("counts are not empty");
    if largest == explicit.len() as u32 {
        // 単一シンボルしかないため FSE 圧縮の余地がない
        return None;
    }
    if largest <= 1 {
        // 全シンボルが高々 1 回しか現れないため圧縮できない
        return None;
    }

    let table_log = {
        let explicit_len = explicit.len() as u32;
        let max_bits_src = 31 - (explicit_len - 1).leading_zeros();
        let max_bits_src = max_bits_src.saturating_sub(2);
        let min_bits_src = 31 - explicit_len.leading_zeros() + 1;
        let min_bits_symbol = 31 - (max_weight_symbol as u32).leading_zeros() + 2;
        let min_bits = min_bits_src.min(min_bits_symbol);
        max_bits_src.min(6).max(min_bits).clamp(5, 6) as u8
    };
    let normalized = fse::normalize_counts(&counts, max_weight_symbol, table_log).ok()?;
    let description = fse::write_normalized_counts(&normalized, table_log).ok()?;
    // テーブル記述の後ろにビットストリームを付け、全体のサイズを
    // 先頭のヘッダバイトに書く (RFC 8878 Section 4.2.1.1:
    // headerByte < 128 は FSE 圧縮された重み列で、値はその長さ)
    let decode_table = fse::build_decode_table(&normalized, table_log).ok()?;
    let encode_table = fse::FseEncodeTable::from_decode_table(&decode_table, 11);
    let mut stream = fse::encode_two_state_symbols(&encode_table, explicit).ok()?;
    let body_size = description.len() + stream.len();
    if body_size >= 128 {
        // FSE 形式のヘッダバイトは 127 までしか表現できない
        return None;
    }
    let mut out = Vec::with_capacity(1 + body_size);
    out.push(body_size as u8);
    out.extend_from_slice(&description);
    out.append(&mut stream);
    Some(out)
}

/// Huffman 圧縮したリテラルセクションを書き込む。
///
/// `plan.new_tree` が false の場合は Treeless_Literals_Block として
/// テーブル記述を省く。
fn write_compressed_literals_section(literals: &[u8], plan: &HuffmanPlan, out: &mut Vec<u8>) {
    let regenerated = literals.len();
    // Size_Format とヘッダ長
    let (size_format, header_len): (u8, usize) = if !plan.four_streams {
        (0, 3)
    } else if regenerated < 1024 {
        (1, 3)
    } else if regenerated < 16384 {
        (2, 4)
    } else {
        (3, 5)
    };
    let size_bits: u32 = match size_format {
        0 | 1 => 10,
        2 => 14,
        _ => 18,
    };
    let block_type: u8 = if plan.new_tree { 2 } else { 3 };

    // ヘッダ: type (2) + size_format (2) + regenerated (size_bits) + compressed (size_bits)
    let compressed_size = plan.total_size() - header_len;
    let mut header: u64 = u64::from(block_type)
        | u64::from(size_format) << 2
        | u64::from(regenerated as u32) << 4
        | u64::from(compressed_size as u32) << (4 + size_bits);
    for _ in 0..header_len {
        out.push((header & 0xFF) as u8);
        header >>= 8;
    }

    // テーブル記述 (Treeless モードでは省略)
    if let Some(description) = &plan.tree_description {
        out.extend_from_slice(description);
    }

    // ストリーム領域
    if plan.four_streams {
        // ジャンプテーブル (最初の 3 ストリームのサイズ)
        for &(_, bytes) in &plan.streams[..3] {
            out.push((bytes & 0xFF) as u8);
            out.push((bytes >> 8) as u8);
        }
    }
    let codes = &plan.codes;
    let total_stream_bytes: usize = plan.streams[..plan.stream_count]
        .iter()
        .map(|&(_, b)| b)
        .sum();
    let stream_base = out.len();
    out.resize(stream_base + total_stream_bytes + 8, 0);
    let dst_all = &mut out[stream_base..];
    if plan.four_streams {
        let (c0, b0) = plan.streams[0];
        let (c1, b1) = plan.streams[1];
        let (c2, b2) = plan.streams[2];
        let (c3, _b3) = plan.streams[3];
        let s0 = &literals[..c0];
        let s1 = &literals[c0..c0 + c1];
        let s2 = &literals[c0 + c1..c0 + c1 + c2];
        let s3 = &literals[c0 + c1 + c2..c0 + c1 + c2 + c3];
        let (mut d0, rest) = dst_all.split_at_mut(b0);
        let (mut d1, rest) = rest.split_at_mut(b1);
        let (mut d2, mut d3) = rest.split_at_mut(b2);

        let mut buf0 = 0u64;
        let mut buf1 = 0u64;
        let mut buf2 = 0u64;
        let mut buf3 = 0u64;
        let mut n0 = 0u32;
        let mut n1 = 0u32;
        let mut n2 = 0u32;
        let mut n3 = 0u32;

        let mut i0 = c0;
        let mut i1 = c1;
        let mut i2 = c2;
        let mut i3 = c3;
        let fast_quads = c3.saturating_sub(64) / 4;
        for _ in 0..fast_quads {
            i0 -= 4;
            i1 -= 4;
            i2 -= 4;
            i3 -= 4;

            let q0 = u32::from_le_bytes(s0[i0..i0 + 4].try_into().expect("4 bytes"));
            let p03 = codes[(q0 >> 24) as usize];
            let p02 = codes[((q0 >> 16) & 0xFF) as usize];
            let p01 = codes[((q0 >> 8) & 0xFF) as usize];
            let p00 = codes[(q0 & 0xFF) as usize];
            buf0 |= u64::from(p03 >> 8) << n0;
            n0 += p03 & 0xFF;
            buf0 |= u64::from(p02 >> 8) << n0;
            n0 += p02 & 0xFF;
            buf0 |= u64::from(p01 >> 8) << n0;
            n0 += p01 & 0xFF;
            buf0 |= u64::from(p00 >> 8) << n0;
            n0 += p00 & 0xFF;
            d0[..8].copy_from_slice(&buf0.to_le_bytes());
            let adv0 = (n0 >> 3) as usize;
            d0 = &mut d0[adv0..];
            buf0 >>= adv0 << 3;
            n0 &= 7;

            let q1 = u32::from_le_bytes(s1[i1..i1 + 4].try_into().expect("4 bytes"));
            let p13 = codes[(q1 >> 24) as usize];
            let p12 = codes[((q1 >> 16) & 0xFF) as usize];
            let p11 = codes[((q1 >> 8) & 0xFF) as usize];
            let p10 = codes[(q1 & 0xFF) as usize];
            buf1 |= u64::from(p13 >> 8) << n1;
            n1 += p13 & 0xFF;
            buf1 |= u64::from(p12 >> 8) << n1;
            n1 += p12 & 0xFF;
            buf1 |= u64::from(p11 >> 8) << n1;
            n1 += p11 & 0xFF;
            buf1 |= u64::from(p10 >> 8) << n1;
            n1 += p10 & 0xFF;
            d1[..8].copy_from_slice(&buf1.to_le_bytes());
            let adv1 = (n1 >> 3) as usize;
            d1 = &mut d1[adv1..];
            buf1 >>= adv1 << 3;
            n1 &= 7;

            let q2 = u32::from_le_bytes(s2[i2..i2 + 4].try_into().expect("4 bytes"));
            let p23 = codes[(q2 >> 24) as usize];
            let p22 = codes[((q2 >> 16) & 0xFF) as usize];
            let p21 = codes[((q2 >> 8) & 0xFF) as usize];
            let p20 = codes[(q2 & 0xFF) as usize];
            buf2 |= u64::from(p23 >> 8) << n2;
            n2 += p23 & 0xFF;
            buf2 |= u64::from(p22 >> 8) << n2;
            n2 += p22 & 0xFF;
            buf2 |= u64::from(p21 >> 8) << n2;
            n2 += p21 & 0xFF;
            buf2 |= u64::from(p20 >> 8) << n2;
            n2 += p20 & 0xFF;
            d2[..8].copy_from_slice(&buf2.to_le_bytes());
            let adv2 = (n2 >> 3) as usize;
            d2 = &mut d2[adv2..];
            buf2 >>= adv2 << 3;
            n2 &= 7;

            let q3 = u32::from_le_bytes(s3[i3..i3 + 4].try_into().expect("4 bytes"));
            let p33 = codes[(q3 >> 24) as usize];
            let p32 = codes[((q3 >> 16) & 0xFF) as usize];
            let p31 = codes[((q3 >> 8) & 0xFF) as usize];
            let p30 = codes[(q3 & 0xFF) as usize];
            buf3 |= u64::from(p33 >> 8) << n3;
            n3 += p33 & 0xFF;
            buf3 |= u64::from(p32 >> 8) << n3;
            n3 += p32 & 0xFF;
            buf3 |= u64::from(p31 >> 8) << n3;
            n3 += p31 & 0xFF;
            buf3 |= u64::from(p30 >> 8) << n3;
            n3 += p30 & 0xFF;
            d3[..8].copy_from_slice(&buf3.to_le_bytes());
            let adv3 = (n3 >> 3) as usize;
            d3 = &mut d3[adv3..];
            buf3 >>= adv3 << 3;
            n3 &= 7;
        }
        while i0 > 0 {
            i0 -= 1;
            let p0 = codes[usize::from(s0[i0])];
            let nb0 = p0 & 0xFF;
            let cd0 = u64::from(p0 >> 8);
            buf0 |= cd0 << n0;
            let t0 = n0 + nb0;
            if t0 >= 64 {
                d0[..8].copy_from_slice(&buf0.to_le_bytes());
                d0 = &mut d0[8..];
                buf0 = cd0 >> (64 - n0);
                n0 = t0 - 64;
            } else {
                n0 = t0;
            }
        }
        while i1 > 0 {
            i1 -= 1;
            let p1 = codes[usize::from(s1[i1])];
            let nb1 = p1 & 0xFF;
            let cd1 = u64::from(p1 >> 8);
            buf1 |= cd1 << n1;
            let t1 = n1 + nb1;
            if t1 >= 64 {
                d1[..8].copy_from_slice(&buf1.to_le_bytes());
                d1 = &mut d1[8..];
                buf1 = cd1 >> (64 - n1);
                n1 = t1 - 64;
            } else {
                n1 = t1;
            }
        }
        while i2 > 0 {
            i2 -= 1;
            let p2 = codes[usize::from(s2[i2])];
            let nb2 = p2 & 0xFF;
            let cd2 = u64::from(p2 >> 8);
            buf2 |= cd2 << n2;
            let t2 = n2 + nb2;
            if t2 >= 64 {
                d2[..8].copy_from_slice(&buf2.to_le_bytes());
                d2 = &mut d2[8..];
                buf2 = cd2 >> (64 - n2);
                n2 = t2 - 64;
            } else {
                n2 = t2;
            }
        }
        while i3 > 0 {
            i3 -= 1;
            let p3 = codes[usize::from(s3[i3])];
            let nb3 = p3 & 0xFF;
            let cd3 = u64::from(p3 >> 8);
            buf3 |= cd3 << n3;
            let t3 = n3 + nb3;
            if t3 >= 64 {
                d3[..8].copy_from_slice(&buf3.to_le_bytes());
                d3 = &mut d3[8..];
                buf3 = cd3 >> (64 - n3);
                n3 = t3 - 64;
            } else {
                n3 = t3;
            }
        }
        // 終端 1 ビットを追加し、最後の部分をバイト境界まで書き出す。
        buf0 |= 1u64 << n0;
        let tb0 = (n0 as usize / 8) + 1;
        d0[..tb0].copy_from_slice(&buf0.to_le_bytes()[..tb0]);
        buf1 |= 1u64 << n1;
        let tb1 = (n1 as usize / 8) + 1;
        d1[..tb1].copy_from_slice(&buf1.to_le_bytes()[..tb1]);
        buf2 |= 1u64 << n2;
        let tb2 = (n2 as usize / 8) + 1;
        d2[..tb2].copy_from_slice(&buf2.to_le_bytes()[..tb2]);
        buf3 |= 1u64 << n3;
        let tb3 = (n3 as usize / 8) + 1;
        d3[..tb3].copy_from_slice(&buf3.to_le_bytes()[..tb3]);
    } else {
        let (count, bytes) = plan.streams[0];
        let dst = &mut dst_all[..bytes + 8];
        let mut wpos = 0usize;
        let mut buffer = 0u64;
        let mut buffered = 0u32;
        for &byte in literals[..count].iter().rev() {
            let packed = codes[usize::from(byte)];
            let nb = packed & 0xFF;
            let code = u64::from(packed >> 8);
            buffer |= code << buffered;
            let total = buffered + nb;
            if total >= 64 {
                dst[wpos..wpos + 8].copy_from_slice(&buffer.to_le_bytes());
                wpos += 8;
                buffer = code >> (64 - buffered);
                buffered = total - 64;
            } else {
                buffered = total;
            }
        }
        // 終端 1 ビットを追加し、最後の部分をバイト境界まで書き出す。
        buffer |= 1u64 << buffered;
        let tail_bytes = (buffered as usize / 8) + 1;
        dst[wpos..wpos + tail_bytes].copy_from_slice(&buffer.to_le_bytes()[..tail_bytes]);
    }
    out.truncate(stream_base + total_stream_bytes);
}

/// リテラルセクション (Raw_Literals_Block) を書き込む。
fn write_raw_literals_section(literals: &[u8], out: &mut Vec<u8>) {
    let regenerated = literals.len();
    if regenerated < 32 {
        // 1 バイト形式 (5 ビット)
        out.push((regenerated as u8) << 3);
        out.extend_from_slice(literals);
    } else if regenerated < 4096 {
        // 2 バイト形式 (12 ビット)
        let value = (regenerated as u16) << 4 | 0b01_00;
        out.push((value & 0xFF) as u8);
        out.push((value >> 8) as u8);
        out.extend_from_slice(literals);
    } else {
        // 3 バイト形式 (20 ビット)
        let value = (regenerated as u32) << 4 | 0b11_00;
        out.push((value & 0xFF) as u8);
        out.push(((value >> 8) & 0xFF) as u8);
        out.push(((value >> 16) & 0xFF) as u8);
        out.extend_from_slice(literals);
    }
}

/// 0..=255 のリテラル長からコードを直接引く表。
const LITERALS_LENGTH_LOOKUP: [u8; 256] = build_length_lookup(&LITERALS_LENGTH_BASE);
/// 0..=255 の一致長からコードを直接引く表。
const MATCH_LENGTH_LOOKUP: [u8; 256] = build_length_lookup(&MATCH_LENGTH_BASE);

/// 長さコードのベース値から、0..=255 用の直接参照表を作る。
///
/// 256 以上の長さはコード 0..=35 / 0..=52 の末尾側にしか現れないため、
/// 呼び出し側で二分探索にフォールバックする。
const fn build_length_lookup(bases: &[u32]) -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut code = 0usize;
    while code < bases.len() {
        let start = bases[code] as usize;
        let end = if code + 1 < bases.len() {
            bases[code + 1] as usize
        } else {
            256
        };
        let mut value = start;
        while value < end && value < 256 {
            table[value] = code as u8;
            value += 1;
        }
        code += 1;
    }
    table
}

/// リテラル長コードを求める (追加ビット値も返す)。
fn literals_length_code(length: u32) -> (u8, u32) {
    if let Some(&code) = LITERALS_LENGTH_LOOKUP.get(length as usize) {
        return (code, length - LITERALS_LENGTH_BASE[usize::from(code)]);
    }
    // ベース値は昇順なので、二分探索で該当コードを求める
    let code = LITERALS_LENGTH_BASE.partition_point(|&base| base <= length) - 1;
    let extra = length - LITERALS_LENGTH_BASE[code];
    (code as u8, extra)
}

/// 一致長コードを求める (追加ビット値も返す)。
fn match_length_code(length: u32) -> (u8, u32) {
    if length >= 3
        && let Some(&code) = MATCH_LENGTH_LOOKUP.get(length as usize)
    {
        return (code, length - MATCH_LENGTH_BASE[usize::from(code)]);
    }
    // ベース値は昇順なので、二分探索で該当コードを求める
    let code = MATCH_LENGTH_BASE.partition_point(|&base| base <= length) - 1;
    let extra = length - MATCH_LENGTH_BASE[code];
    (code as u8, extra)
}

/// シーケンス種別ごとのパラメータ (エンコーダ側)。
struct SequenceTypeSpec {
    /// 最大コード値
    max_code: usize,
    /// FSE_Compressed モードの accuracy log 上限
    max_log: u8,
    /// 既定分布 (Predefined モード用)
    default_distribution: &'static [i16],
    /// 既定分布の accuracy log
    default_log: u8,
}

const LITERALS_LENGTH_TYPE_SPEC: SequenceTypeSpec = SequenceTypeSpec {
    max_code: 35,
    max_log: 9,
    default_distribution: &fse::LITERALS_LENGTH_DEFAULT_DISTRIBUTION,
    default_log: 6,
};

const OFFSET_TYPE_SPEC: SequenceTypeSpec = SequenceTypeSpec {
    max_code: 31,
    max_log: 8,
    default_distribution: &fse::OFFSET_CODES_DEFAULT_DISTRIBUTION,
    default_log: 5,
};

const MATCH_LENGTH_TYPE_SPEC: SequenceTypeSpec = SequenceTypeSpec {
    max_code: 52,
    max_log: 9,
    default_distribution: &fse::MATCH_LENGTH_DEFAULT_DISTRIBUTION,
    default_log: 6,
};

/// シーケンスの FSE テーブルの符号化モード (エンコーダ側)。
enum SequenceTablePlan {
    /// 既定分布を使う (テーブル記述なし)
    Predefined,
    /// 単一シンボル (1 バイトのテーブル記述)
    Rle(u8),
    /// 独自の分布を書く (正規化済み確率と accuracy log)
    FseCompressed(Vec<i16>, u8),
    Repeat,
}

impl SequenceTablePlan {
    /// モードのビット値 (RFC 8878 Section 3.1.1.3.2.1 Table 15)。
    fn mode_bits(&self) -> u8 {
        match self {
            Self::Predefined => 0,
            Self::Rle(_) => 1,
            Self::FseCompressed(..) => 2,
            Self::Repeat => 3,
        }
    }
}

/// 既定分布に含まれるコードだけか。
///
/// オフセットの既定分布はコード 0..=28 までしか無い
/// (RFC 8878 Section 3.1.1.3.2.2.3)。辞書経由の長い距離は
/// 29 以上になるので、そのときは既定分布を選べない。
fn fits_predefined(counts: &[u32], spec: &SequenceTypeSpec) -> bool {
    counts
        .iter()
        .enumerate()
        .all(|(code, &count)| count == 0 || code < spec.default_distribution.len())
}

#[inline(always)]
fn log2_x8(v: u32) -> u64 {
    let k = 31 - v.leading_zeros();
    u64::from((k << 3) + ((v << 3) >> k) - 8)
}

fn estimate_template_bits_x8(
    count: usize,
    counts: &[u32],
    tpl: &StateWalkerTemplate,
) -> Option<u64> {
    if tpl.accuracy_log == 0 {
        for (sym, &c) in counts.iter().enumerate() {
            if c > 0 && tpl.frequencies[sym] == 0 {
                return None;
            }
        }
        return Some(0);
    }
    let log_x8 = u64::from(tpl.accuracy_log) << 3;
    let mut sum_log = 0u64;
    for (sym, &c) in counts.iter().enumerate() {
        if c > 0 {
            let f = u32::from(tpl.frequencies[sym]);
            if f == 0 {
                return None;
            }
            sum_log += u64::from(c) * log2_x8(f);
        }
    }
    let total = (count as u64 + 1) * log_x8;
    Some(total.saturating_sub(sum_log))
}

fn estimate_predefined_bits_x8(count: usize, counts: &[u32], spec: &SequenceTypeSpec) -> u64 {
    let log_x8 = u64::from(spec.default_log) << 3;
    let mut sum_log = 0u64;
    for (sym, &c) in counts.iter().enumerate() {
        if c > 0 {
            let p = spec.default_distribution[sym];
            let f = if p < 0 { 1u32 } else { p as u32 };
            sum_log += u64::from(c) * log2_x8(f);
        }
    }
    let total = (count as u64 + 1) * log_x8;
    total.saturating_sub(sum_log)
}

/// コード列から FSE テーブルのモードを選ぶ。
///
/// 参照実装 ZSTD_selectEncodingType (高速ストラテジ系) の移植である。
/// 直前のテーブルを再利用できる場合は Repeat モードも選ぶ。
/// どのモードでも書けないコード列は `None` を返す。
fn select_sequence_mode(
    count: usize,
    last: u8,
    counts: &[u32],
    spec: &SequenceTypeSpec,
    prev: Option<&StateWalkerTemplate>,
) -> Option<SequenceTablePlan> {
    let most_frequent = counts.iter().copied().max().expect("empty histogram");
    let repeat_cost = prev.and_then(|tpl| estimate_template_bits_x8(count, counts, tpl));

    if most_frequent == count as u32 {
        // 全シーケンスで同一コード。
        if let Some(rc) = repeat_cost
            && rc <= 8
        {
            return Some(SequenceTablePlan::Repeat);
        }
        // 2 個以下なら既定分布のほうが小さい (RLE は 1 バイトかかる)
        // (参照実装のコメントと同じ判断)。既定分布に無いコードは RLE にする
        if count <= 2 && fits_predefined(counts, spec) {
            return Some(SequenceTablePlan::Predefined);
        }
        return Some(SequenceTablePlan::Rle(last));
    }

    // accuracy log の決定 (FSE_optimalTableLog_internal (minus = 2) と同じ式)
    let max_bits_src = (31 - ((count as u32 - 1).leading_zeros())).saturating_sub(2);
    let min_bits_src = 31 - (count as u32).leading_zeros() + 1;
    let min_bits_symbol = 31 - (spec.max_code as u32).leading_zeros() + 2;
    let min_bits = min_bits_src.min(min_bits_symbol);
    let table_log = max_bits_src
        .min(u32::from(spec.max_log))
        .max(min_bits)
        .clamp(5, u32::from(spec.max_log)) as u8;

    let can_predefined = fits_predefined(counts, spec);
    let predef_cost = if can_predefined {
        Some(estimate_predefined_bits_x8(count, counts, spec))
    } else {
        None
    };

    let mut present = 0u64;
    let mut sum_c_log_c = 0u64;
    for &c in counts {
        if c > 0 {
            present += 1;
            sum_c_log_c += u64::from(c) * log2_x8(c);
        }
    }
    let ideal_bits_x8 = ((count as u64) * log2_x8(count as u32)).saturating_sub(sum_c_log_c)
        + (u64::from(table_log) << 3);
    let fse_cost = ideal_bits_x8 + present * 48 + 64;

    if let Some(rc) = repeat_cost {
        let best_other = predef_cost.map_or(fse_cost, |pc| pc.min(fse_cost));
        if rc <= best_other {
            return Some(SequenceTablePlan::Repeat);
        }
    }

    // 小さいブロックや偏りが大きい分布では既定分布のほうが得
    // (参照実装の動的 FSE 最低シーケンス数の計算と同じ式。mult = 7 は
    // ZSTD_fast 相当)
    let mult: u64 = 7;
    let dynamic_fse_nb_seq_min = ((1u64 << spec.default_log) * mult) >> 3;
    if can_predefined
        && ((count as u64) < dynamic_fse_nb_seq_min
            || (most_frequent as usize) < count >> (usize::from(spec.default_log) - 1)
            || predef_cost.expect("can_predefined") <= fse_cost)
    {
        return Some(SequenceTablePlan::Predefined);
    }

    // FSE_Compressed モード。
    // 最後のシンボルは最終 state を自由に選べるので、分布から 1 減らして
    // 確率を節約する (参照実装 ZSTD_buildCTable と同じ)
    let mut adjusted = [0u32; 64];
    let adj_slice = &mut adjusted[..counts.len()];
    adj_slice.copy_from_slice(counts);
    let last_code = usize::from(last);
    if adj_slice[last_code] > 1 {
        adj_slice[last_code] -= 1;
    }
    match fse::normalize_counts(adj_slice, spec.max_code, table_log) {
        Ok(normalized) => Some(SequenceTablePlan::FseCompressed(normalized, table_log)),
        // 正規化できない場合は Repeat または既定分布にフォールバックする。
        // どちらも使えないコードなら、このブロックは圧縮しない
        Err(_) if repeat_cost.is_some() => Some(SequenceTablePlan::Repeat),
        Err(_) if can_predefined => Some(SequenceTablePlan::Predefined),
        Err(_) => None,
    }
}

/// シーケンスの符号と、デコードの逆順で詰めた追加ビット。
#[derive(Clone, Copy)]
struct SequenceCode {
    ll: u8,
    ml: u8,
    of: u8,
    extra_bits: u8,
    extras: u64,
}

/// シーケンスセクションを書き込む。
///
/// FSE テーブルはコード列の分布に応じて RLE / Predefined / FSE_Compressed / Repeat
/// のいずれかのモードで書く。
///
/// コード列に適合するテーブルを用意できないときは `false` を返す。
/// その場合 `out` には途中までのバイトが残ることがある。呼び出し側は
/// 圧縮ブロック自体を捨てて raw ブロックにフォールバックする。
fn write_sequences_section(scratch: &mut EncoderScratch, out: &mut Vec<u8>) -> bool {
    let sequences = &scratch.sequences;
    let count = sequences.len();
    scratch.codes.clear();
    if scratch.codes.capacity() < count {
        scratch.codes.reserve(count - scratch.codes.len());
    }
    let mut ll_counts = [0u32; 36];
    let mut of_counts = [0u32; 32];
    let mut ml_counts = [0u32; 53];
    for sequence in sequences {
        let (ll_code, ll_extra) = literals_length_code(sequence.literals_length as u32);
        let offset_value = sequence.offset_value;
        let of_code = 31 - offset_value.leading_zeros();
        let of_extra = u64::from(offset_value - (1u32 << of_code));
        let (ml_code, ml_extra) = match_length_code(sequence.match_length as u32);
        let ll_extra_bits = u32::from(LITERALS_LENGTH_EXTRA_BITS[usize::from(ll_code)]);
        let ml_extra_bits = u32::from(MATCH_LENGTH_EXTRA_BITS[usize::from(ml_code)]);
        scratch.codes.push(SequenceCode {
            ll: ll_code,
            of: of_code as u8,
            ml: ml_code,
            extras: u64::from(ll_extra)
                | (u64::from(ml_extra) << ll_extra_bits)
                | (of_extra << (ll_extra_bits + ml_extra_bits)),
            extra_bits: (ll_extra_bits + ml_extra_bits + of_code) as u8,
        });
        ll_counts[usize::from(ll_code)] += 1;
        of_counts[usize::from(of_code as u8)] += 1;
        ml_counts[usize::from(ml_code)] += 1;
    }
    write_sequences_from_codes(scratch, &ll_counts, &of_counts, &ml_counts, out)
}

fn write_sequences_from_codes(
    scratch: &mut EncoderScratch,
    ll_counts: &[u32; 36],
    of_counts: &[u32; 32],
    ml_counts: &[u32; 53],
    out: &mut Vec<u8>,
) -> bool {
    let count = scratch.codes.len();
    // Number_of_Sequences (可変長)
    if count < 128 {
        out.push(count as u8);
    } else if count < 0x7F00 {
        out.push((128 + (count >> 8)) as u8);
        out.push((count & 0xFF) as u8);
    } else {
        out.push(255);
        let rest = count - 0x7F00;
        out.push((rest & 0xFF) as u8);
        out.push(((rest >> 8) & 0xFF) as u8);
    }

    let Some((last, rest)) = scratch.codes.split_last() else {
        return false;
    };
    let last_ll = last.ll;
    let last_of = last.of;
    let last_ml = last.ml;
    let last_extras = last.extras;
    let last_extra_bits = u32::from(last.extra_bits);

    // モード決定
    let Some(ll_plan) = select_sequence_mode(
        count,
        last_ll,
        ll_counts,
        &LITERALS_LENGTH_TYPE_SPEC,
        scratch.prev_ll.as_ref(),
    ) else {
        return false;
    };
    let Some(of_plan) = select_sequence_mode(
        count,
        last_of,
        of_counts,
        &OFFSET_TYPE_SPEC,
        scratch.prev_of.as_ref(),
    ) else {
        return false;
    };
    let Some(ml_plan) = select_sequence_mode(
        count,
        last_ml,
        ml_counts,
        &MATCH_LENGTH_TYPE_SPEC,
        scratch.prev_ml.as_ref(),
    ) else {
        return false;
    };
    let modes = ll_plan.mode_bits() << 6 | of_plan.mode_bits() << 4 | ml_plan.mode_bits() << 2;
    out.push(modes);

    // テーブル記述の順序は LL → OF → ML。各表の初期状態は最後のコードで決める。
    let mut ll_walk = prepare_sequence_table(
        ll_plan,
        last_ll,
        &LITERALS_LENGTH_TYPE_SPEC,
        &mut scratch.predefined_ll,
        scratch.prev_ll.as_ref(),
        &mut scratch.trial_ll,
        out,
    );
    let mut of_walk = prepare_sequence_table(
        of_plan,
        last_of,
        &OFFSET_TYPE_SPEC,
        &mut scratch.predefined_of,
        scratch.prev_of.as_ref(),
        &mut scratch.trial_of,
        out,
    );
    let mut ml_walk = prepare_sequence_table(
        ml_plan,
        last_ml,
        &MATCH_LENGTH_TYPE_SPEC,
        &mut scratch.predefined_ml,
        scratch.prev_ml.as_ref(),
        &mut scratch.trial_ml,
        out,
    );

    // RLE モードも同じ手順を使える。0 ビットのフィールドは出力されない。
    let base = out.len();
    let max_bytes = count * 12 + 32;
    out.resize(base + max_bytes, 0);
    let mut wbuf = &mut out[base..base + max_bytes];
    let mut buffer = 0u64;
    let mut buffered = 0u32;
    macro_rules! push_raw {
        ($val:expr, $nb:expr) => {{
            buffer |= ($val) << buffered;
            let total = buffered + ($nb);
            wbuf[..8].copy_from_slice(&buffer.to_le_bytes());
            let bytes = (total >> 3) as usize;
            wbuf = &mut wbuf[bytes..];
            buffer >>= bytes << 3;
            buffered = total & 7;
        }};
    }
    // デコード順のフィールドを逆順に書き出す。
    // 連続するフィールドは 1 回の push にまとめ、呼び出し回数を減らす。
    if last_extra_bits <= 56 {
        push_raw!(last_extras, last_extra_bits);
    } else {
        push_raw!(last_extras & ((1u64 << 56) - 1), 56);
        push_raw!(last_extras >> 56, last_extra_bits - 56);
    }
    for code in rest.iter().rev() {
        // state 更新 (デコード順は LL → ML → OF)。
        // 直後の追加ビットと合わせて 56 ビット以内なら 1 回で書く。
        let (of_bits, of_nb) = of_walk.step(code.of);
        let (ml_bits, ml_nb) = ml_walk.step(code.ml);
        let (ll_bits, ll_nb) = ll_walk.step(code.ll);
        let state_value = u64::from(of_bits)
            | (u64::from(ml_bits) << of_nb)
            | (u64::from(ll_bits) << (of_nb + ml_nb));
        let state_nb = of_nb + ml_nb + ll_nb;
        // 追加ビット (デコード順は offset → ML → LL)
        let extra_nb = u32::from(code.extra_bits);
        let total_nb = state_nb + extra_nb;
        if total_nb <= 56 {
            push_raw!(state_value | (code.extras << state_nb), total_nb);
        } else {
            // 全体が 56 ビットを超えたら state と追加ビットを分ける。
            // 追加ビットだけでも最大 63 ビットあるため、下位から順に書く。
            push_raw!(state_value, state_nb);
            let low = extra_nb.min(56);
            push_raw!(code.extras & ((1u64 << low) - 1), low);
            push_raw!(code.extras >> low, extra_nb - low);
        }
    }
    // 初期 state (デコード順は LL → OF → ML)
    let ml_nb = u32::from(ml_walk.template.accuracy_log);
    let of_nb = u32::from(of_walk.template.accuracy_log);
    let ll_nb = u32::from(ll_walk.template.accuracy_log);
    let ml_raw = ml_walk.state - (1u32 << ml_nb);
    let of_raw = of_walk.state - (1u32 << of_nb);
    let ll_raw = ll_walk.state - (1u32 << ll_nb);
    push_raw!(
        u64::from(ml_raw) | (u64::from(of_raw) << ml_nb) | (u64::from(ll_raw) << (ml_nb + of_nb)),
        ml_nb + of_nb + ll_nb
    );
    buffer |= 1u64 << buffered;
    let final_bytes = (buffered as usize / 8) + 1;
    wbuf[..final_bytes].copy_from_slice(&buffer.to_le_bytes()[..final_bytes]);
    let written = max_bytes - wbuf.len() + final_bytes;
    out.truncate(base + written);
    true
}

/// モードに応じたシーケンス用テーブルを用意し、テーブル記述を書き込む。
fn prepare_sequence_table<'a>(
    plan: SequenceTablePlan,
    last: u8,
    spec: &SequenceTypeSpec,
    predefined_cache: &'a mut Option<StateWalkerTemplate>,
    prev: Option<&'a StateWalkerTemplate>,
    trial_out: &'a mut Option<StateWalkerTemplate>,
    out: &mut Vec<u8>,
) -> StateWalker<'a> {
    match plan {
        SequenceTablePlan::Predefined => {
            let tpl = predefined_cache.get_or_insert_with(|| {
                StateWalkerTemplate::from_normalized(spec.default_distribution, spec.default_log)
            });
            let slot = trial_out.insert(tpl.clone());
            slot.instantiate(last)
        }
        SequenceTablePlan::Rle(symbol) => {
            out.push(symbol);
            let slot = trial_out.insert(StateWalkerTemplate::new_rle(symbol));
            slot.instantiate(symbol)
        }
        SequenceTablePlan::FseCompressed(normalized, table_log) => {
            let description = fse::write_normalized_counts(&normalized, table_log)
                .expect("invalid normalized counts");
            out.extend_from_slice(&description);
            let slot =
                trial_out.insert(StateWalkerTemplate::from_normalized(&normalized, table_log));
            slot.instantiate(last)
        }
        SequenceTablePlan::Repeat => {
            *trial_out = None;
            prev.expect("repeat requires previous table")
                .instantiate(last)
        }
    }
}

#[derive(Clone)]
struct StateWalkerTemplate {
    transforms: [u64; 64],
    states: [u16; 512],
    frequencies: [u16; 64],
    starts: [u16; 64],
    accuracy_log: u8,
}

impl StateWalkerTemplate {
    fn new_rle(symbol: u8) -> Self {
        let mut transforms = [0u64; 64];
        let mut frequencies = [0u16; 64];
        let idx = usize::from(symbol) & 63;
        frequencies[idx] = 1;
        let dfs = (-1i32) as u32;
        transforms[idx] = u64::from(dfs) << 32;
        let mut states = [0u16; 512];
        states[0] = 1;
        Self {
            transforms,
            states,
            frequencies,
            starts: [0u16; 64],
            accuracy_log: 0,
        }
    }

    fn from_normalized(probabilities: &[i16], accuracy_log: u8) -> Self {
        let table_size = 1usize << accuracy_log;
        let mask = table_size - 1;
        let mut frequencies = [0u16; 64];
        let mut transforms = [0u64; 64];
        let mut starts = [0u16; 64];
        let mut next = [0u16; 64];
        let mut symbols_at = [0u8; 512];
        let mut lowprob_count = 0usize;
        for &p in probabilities {
            if p == -1 {
                lowprob_count += 1;
            }
        }
        let boundary = table_size - lowprob_count;
        let mut next_reserved = table_size;
        let step = (table_size >> 1) + (table_size >> 3) + 3;
        let mut position = 0usize;
        let mut start = 0u16;
        for (sym, &p) in probabilities.iter().enumerate() {
            let f = if p == -1 {
                next_reserved -= 1;
                symbols_at[next_reserved] = sym as u8;
                1u16
            } else if p > 0 {
                for _ in 0..p {
                    symbols_at[position] = sym as u8;
                    loop {
                        position = (position + step) & mask;
                        if position < boundary {
                            break;
                        }
                    }
                }
                p as u16
            } else {
                0u16
            };
            if f != 0 {
                let s = sym & 63;
                frequencies[s] = f;
                next[s] = start;
                starts[s] = start;
                let max_bits = accuracy_log - f.ilog2() as u8;
                let threshold = u32::from(f) << max_bits;
                let dnb = if max_bits == 0 {
                    0u32
                } else {
                    (u32::from(max_bits) << 16).wrapping_sub(threshold)
                };
                let dfs = (i32::from(start) - i32::from(f)) as u32;
                transforms[s] = u64::from(dnb) | (u64::from(dfs) << 32);
                start += f;
            }
        }
        // 同じシンボルの状態を 1 区間に集める。
        let bias = 1u16 << accuracy_log;
        let mut states = [0u16; 512];
        for (state, &sym) in symbols_at[..table_size].iter().enumerate() {
            let cursor = &mut next[usize::from(sym) & 63];
            states[usize::from(*cursor) & 511] = (state as u16) + bias;
            *cursor += 1;
        }
        Self {
            transforms,
            states,
            frequencies,
            starts,
            accuracy_log,
        }
    }

    fn instantiate(&self, last: u8) -> StateWalker<'_> {
        let state = u32::from(self.states[usize::from(self.starts[usize::from(last) & 63]) & 511]);
        StateWalker {
            template: self,
            state,
        }
    }
}

/// 復号の逆順でシーケンスを書き出すための FSE 状態。
struct StateWalker<'a> {
    template: &'a StateWalkerTemplate,
    state: u32,
}

impl StateWalker<'_> {
    /// 復号表は同じシンボルの各状態に `f..2*f` の序数を昇順で割り当てる。
    /// 逆に、次の状態に表の長さを足した `x` を上位の序数と下位の追加ビットに
    /// 分ける。最大幅で割った序数が `f` に届かなければ幅を 1 減らす。
    /// 最大幅が 0 のときは `f` が表の長さに等しく、幅を減らすことはない。
    #[inline(always)]
    fn step(&mut self, symbol: u8) -> (u32, u32) {
        let tf = self.template.transforms[usize::from(symbol) & 63];
        let x = self.state;
        let width = x.wrapping_add(tf as u32) >> 16;
        let idx = ((x >> width) as i32).wrapping_add((tf >> 32) as i32) as usize;
        self.state = u32::from(self.template.states[idx & 511]);
        (x & ((1u32 << width) - 1), width)
    }
}

/// マッチのオフセットをオフセット値 (リピートコード込み) に解決し、
/// リピートオフセットを更新する (デコーダの resolve_offset と対になる操作)。
fn resolve_repeat(offset: u64, literals_length_zero: bool, repeat_offsets: &mut [u64; 3]) -> u64 {
    if !literals_length_zero {
        // Rep1 参照: 値 1 (リピートオフセットは変化しない)
        if offset == repeat_offsets[0] {
            return 1;
        }
        // Rep2 参照: 値 2 (Rep1 と Rep2 を入れ替える)
        if offset == repeat_offsets[1] {
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return 2;
        }
        // Rep3 参照: 値 3 (Rep3 を先頭に回す)
        if offset == repeat_offsets[2] {
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return 3;
        }
    } else {
        // リテラル長 0 の場合は参照が 1 つずれる (Rep1 は直接参照できない)
        // Rep2 参照: 値 1
        if offset == repeat_offsets[1] {
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return 1;
        }
        // Rep3 参照: 値 2
        if offset == repeat_offsets[2] {
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = offset;
            return 2;
        }
        // Rep1 - 1 参照: 値 3 (リテラル長 0 のときの「Rep1 - 1」表現)
        if repeat_offsets[0] >= 2 && offset == repeat_offsets[0] - 1 {
            let resolved = repeat_offsets[0] - 1;
            repeat_offsets[2] = repeat_offsets[1];
            repeat_offsets[1] = repeat_offsets[0];
            repeat_offsets[0] = resolved;
            return 3;
        }
    }
    // 実オフセット: 値 = offset + 3。リピートオフセットをずらす
    repeat_offsets[2] = repeat_offsets[1];
    repeat_offsets[1] = repeat_offsets[0];
    repeat_offsets[0] = offset;
    offset + 3
}
