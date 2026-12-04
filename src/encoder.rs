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
//!   参照実装 ZSTD_selectEncodingType の判断基準で選ぶ (Repeat は使わない)
//! - リピートオフセット (RFC 8878 Section 3.1.1.5) を活用する
//! - 辞書を渡した場合、その内容をフレーム直前の過去として参照する
//!   (RFC 8878 Section 5)。整形済み辞書のリピートオフセットと
//!   Dictionary_ID もフレームに反映する。エントロピー表の Repeat モードは
//!   書かない
//!
//! 性能より正しさを優先するため、以下を参照実装から意図的に簡単化している。
//!
//! - 深度上限超過時の再均衡 (HUF_setMaxHeight) の代わりに
//!   頻度を半減して構築し直す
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
use crate::fse::{self, FseTable};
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

    let mut output = Vec::new();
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
        last_tree_weights: None,
    };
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

/// 1 ブロックを圧縮して書き込む。
///
/// `dictionary_content` は辞書の内容で、ブロック先頭からのマッチの参照先になる。
/// `frame_offset` はこのブロックのフレーム先頭からの位置である。辞書への距離は
/// フレーム先頭基準で数える必要があるため、探索側へ渡す。ブロックをまたぐ
/// 出力履歴は探索対象にしていない。圧縮が効かない場合は raw ブロックに
/// フォールバックする。
fn emit_block(
    block: &[u8],
    dictionary_content: &[u8],
    frame_offset: usize,
    window_size: usize,
    is_last: bool,
    state: &mut FrameState,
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
    let mut trial_state = state.clone();
    match build_compressed_block(
        block,
        dictionary_content,
        frame_offset,
        window_size,
        &mut trial_state,
    ) {
        Some(compressed) if compressed.len() < block.len() => {
            write_block_header(compressed.len(), 2, is_last, output);
            output.extend_from_slice(&compressed);
            *state = trial_state;
        }
        _ => emit_raw_block(block, is_last, output),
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
    let mut trial_state = state.clone();
    let sequences =
        find_sequences_history(block, block_start, finder, &mut trial_state.repeat_offsets);
    let compressed = sequences.and_then(|sequences| {
        build_compressed_block_from_sequences(block, &sequences, &mut trial_state)
    });
    match compressed {
        Some(compressed) if compressed.len() < block.len() => {
            write_block_header(compressed.len(), 2, is_last, output);
            output.extend_from_slice(&compressed);
            *state = trial_state;
        }
        _ => emit_raw_block(block, is_last, output),
    }
}

/// フレーム全体で持ち回るエンコーダの状態。
#[derive(Clone)]
struct FrameState {
    /// リピートオフセットはフレームを通して引き継ぐ
    /// (RFC 8878 Section 3.1.1.5: 各 Compressed_Block は直前の
    /// Compressed_Block の終了値を引き継ぐ)
    repeat_offsets: [u64; 3],
    /// 直前に書いた Huffman テーブルの重み列 (Treeless モード判定用)。
    /// Compressed_Literals_Block を書いたときに更新し、
    /// フレーム開始時にリセットする
    last_tree_weights: Option<Vec<u8>>,
}

/// 圧縮ブロックの内容 (リテラルセクション + シーケンスセクション) を組み立てる。
///
/// シーケンスが 1 つも見つからない場合は `None` を返す。
fn build_compressed_block(
    block: &[u8],
    dictionary_content: &[u8],
    frame_offset: usize,
    window_size: usize,
    state: &mut FrameState,
) -> Option<Vec<u8>> {
    let sequences = find_sequences(
        block,
        dictionary_content,
        window_size,
        frame_offset,
        &mut state.repeat_offsets,
    )?;
    build_compressed_block_from_sequences(block, &sequences, state)
}

/// シーケンス列から圧縮ブロックを組み立てる。
fn build_compressed_block_from_sequences(
    block: &[u8],
    sequences: &[Sequence],
    state: &mut FrameState,
) -> Option<Vec<u8>> {
    // マッチで覆われないリテラルを集める。WebAssembly では可変長のコピーが
    // memory.copy の呼び出しになり、短いコピーでは固定費が大きい。
    // 16 バイト単位の固定長でコピーし、長さを超えた分は切り詰める。
    // ブロック末尾にかかる分だけ通常のコピーにする。
    let mut literals: Vec<u8> = Vec::with_capacity(block.len() + 16);
    let mut cursor = 0usize;
    for sequence in sequences {
        let start = cursor;
        let end = start + sequence.literals_length;
        cursor = end + sequence.match_length;
        let base = literals.len();
        let mut src = start;
        while src < end {
            if let Some(chunk) = block[src..].first_chunk::<16>() {
                literals.extend_from_slice(chunk);
                src += 16;
            } else {
                literals.extend_from_slice(&block[src..end]);
                break;
            }
        }
        literals.truncate(base + sequence.literals_length);
    }
    literals.extend_from_slice(&block[cursor..]);

    let mut out = Vec::new();
    // リテラルセクション: Huffman 圧縮が有効なら使う
    match build_huffman_plan(&literals, state.last_tree_weights.as_deref()) {
        Some(plan) if plan.total_size() < raw_literals_section_size(literals.len()) => {
            write_compressed_literals_section(&literals, &plan, &mut out);
            if plan.new_tree {
                state.last_tree_weights = Some(plan.weights);
            }
        }
        _ => {
            write_raw_literals_section(&literals, &mut out);
        }
    }
    // シーケンスの作業領域を確保する前に、リテラル用の領域を返す。
    drop(literals);
    if !write_sequences_section(sequences, &mut out) {
        return None;
    }
    Some(out)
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
    debug_assert!(cand < pos && pos <= input.len() && max_length <= input.len() - pos);
    // 一致長を数える。オーバーラップするマッチも生メモリ比較で正しい
    // (2 つの領域が等しいことは入力自身の周期性を意味し、
    // オーバーラップするコピーの結果と一致する)
    let left = &input[cand..cand + max_length];
    let right = &input[pos..pos + max_length];
    let mut length = 0usize;
    // 8 バイトずつ比較して、長い一致をまとめて進める。
    // chunks_exact はチャンク長が型から分かるため、ループ内の境界検査が消える
    for (l, r) in left.chunks_exact(8).zip(right.chunks_exact(8)) {
        let l = u64::from_le_bytes(l.try_into().expect("8-byte chunk"));
        let r = u64::from_le_bytes(r.try_into().expect("8-byte chunk"));
        if l != r {
            // 最初に異なるバイトは特定済みなので、バイト単位で読み直さない。
            return length + ((l ^ r).trailing_zeros() as usize) / 8;
        }
        length += 8;
    }
    for (l, r) in left[length..].iter().zip(&right[length..]) {
        if l != r {
            break;
        }
        length += 1;
    }
    length
}

/// 辞書を使わず、フレーム全体を履歴として探索する。
struct HistoryMatchFinder<'a> {
    input: &'a [u8],
    /// 各バケットには直近の位置とハッシュのタグを 32 ビットに詰めて保存する。
    /// 下位 24 ビットが「位置 + 1」を 2^24 で割った余り (0 は未登録)、
    /// 上位 8 ビットがバケット選択に使わなかったハッシュのビット。
    ///
    /// タグが一致しない候補は入力を読まずに捨てられる。入力のランダムな
    /// 読み出しはキャッシュミスになりやすく、探索の待ち時間の大半を占めていた。
    /// 窓は 2^23 以下なので、距離は 24 ビットの剰余から復元できる。
    /// 2^24 以上古い位置は別の位置に化けるが、候補は必ず入力で照合するため
    /// 正しさには影響しない。
    slots: Vec<u32>,
    hash_shift: u32,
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
            slots: vec![0; slots],
            hash_shift: 64 - slots.ilog2(),
            window_size,
        }
    }

    /// 参照実装の ZSTD_hash7 と同じく、下位 7 バイトを使ってバケットを選ぶ。
    /// 戻り値はバケットの添字と、エントリに詰めたタグ (上位 8 ビット) である。
    #[inline]
    fn hash(&self, word: u64) -> (usize, u32) {
        let product = (word << 8).wrapping_mul(58_295_818_150_454_627);
        // 添字の下の 8 ビットまでを 1 回のシフトで取り出し、上位を添字、
        // 下位 8 ビットをタグにする。変数によるシフトを 1 回にするため
        let bits = product >> (self.hash_shift - 8);
        let index = (bits >> 8) as usize;
        let tag = (bits as u32) << SLOT_POSITION_BITS;
        (index, tag)
    }

    /// 位置 `pos` から 8 バイトを読む (ハッシュ計算用)。
    ///
    /// 呼び出し側は `pos + HISTORY_HASH_READ_SIZE <= self.input.len()` を
    /// 保証すること。探索範囲とハッシュ表の候補位置はこの条件を満たす。
    #[inline]
    fn word_at(&self, pos: usize) -> u64 {
        u64::from_le_bytes(
            *self.input[pos..]
                .first_chunk::<HISTORY_HASH_READ_SIZE>()
                .expect("history hash requires eight input bytes"),
        )
    }

    /// `pos` から 4 位置を順に登録する。
    ///
    /// 16 バイトを 1 回読み、各位置の 8 バイトをシフトで取り出す。
    /// 登録順は 1 位置ずつ呼んだ場合と同じである。
    #[inline]
    fn insert4(&mut self, pos: usize) {
        let Some(bytes) = self
            .input
            .get(pos..)
            .and_then(|rest| rest.first_chunk::<16>())
        else {
            for offset in 0..4 {
                self.insert(pos + offset);
            }
            return;
        };
        let low = u64::from_le_bytes(*bytes[..8].first_chunk::<8>().expect("8 bytes"));
        let high = u64::from_le_bytes(*bytes[8..].first_chunk::<8>().expect("8 bytes"));
        for offset in 0..4 {
            let word = if offset == 0 {
                low
            } else {
                (low >> (offset * 8)) | (high << (64 - offset * 8))
            };
            let (index, tag) = self.hash(word);
            self.slots[index] = slot_entry(pos + offset, tag);
        }
    }

    #[inline]
    fn insert(&mut self, pos: usize) {
        if pos + HISTORY_HASH_READ_SIZE <= self.input.len() {
            let word = self.word_at(pos);
            let (index, tag) = self.hash(word);
            self.slots[index] = slot_entry(pos, tag);
        }
    }

    /// ハッシュ候補とリピート候補の先頭 4 バイトを先に照合し、
    /// 合った候補だけブロック終端までの一致長を調べる。
    #[inline]
    fn best_match(
        &mut self,
        pos: usize,
        max_length: usize,
        repeat: usize,
    ) -> Option<(usize, usize)> {
        let word = self.word_at(pos);
        let (index, tag) = self.hash(word);
        let entry = core::mem::replace(&mut self.slots[index], slot_entry(pos, tag));
        self.evaluate(pos, word, entry, tag, max_length, repeat)
    }

    /// 連続して探索する 2 つの位置 `pos` と `next` を、まとめて探索する。
    ///
    /// 2 つのバケットを先に両方読んでおき、ハッシュ表の読み出しの待ち時間を
    /// 重ねる。結果は `pos`、`next` の順に [`best_match`](Self::best_match) を
    /// 呼んだ場合と同じである。`pos` で見つかれば `next` は探索も登録もしない。
    ///
    /// 戻り値は、見つかった位置 (`pos` か `next`) とマッチである。
    #[inline]
    fn best_match_pair(
        &mut self,
        pos: usize,
        next: usize,
        block_end: usize,
        repeat: usize,
        next_repeat: usize,
    ) -> (usize, Option<(usize, usize)>) {
        let word = self.word_at(pos);
        let next_word = self.word_at(next);
        let (index, tag) = self.hash(word);
        let (next_index, next_tag) = self.hash(next_word);
        let entry = self.slots[index];
        let next_entry = self.slots[next_index];
        let new_entry = slot_entry(pos, tag);
        self.slots[index] = new_entry;
        // 同じバケットなら、順に処理した場合は pos の登録後の値を読む
        let next_entry = if next_index == index {
            new_entry
        } else {
            next_entry
        };
        if let Some(found) = self.evaluate(pos, word, entry, tag, block_end - pos, repeat) {
            return (pos, Some(found));
        }
        self.slots[next_index] = slot_entry(next, next_tag);
        (
            next,
            self.evaluate(next, next_word, next_entry, next_tag, block_end - next, next_repeat),
        )
    }

    /// `pos` のバケットから読んだ `entry` とリピートオフセットを照合して、
    /// マッチを選ぶ。
    #[inline(always)]
    fn evaluate(
        &self,
        pos: usize,
        word: u64,
        entry: u32,
        tag: u32,
        max_length: usize,
        repeat: usize,
    ) -> Option<(usize, usize)> {
        // 未登録 (下位 24 ビットが 0) とタグ不一致は入力を読まずに捨てる。
        // 距離 0 は 2^24 前の位置が化けたもので、候補にならない
        let distance = (pos + 1).wrapping_sub(entry as usize) & SLOT_POSITION_MASK;
        let hash_hit = entry & !(SLOT_POSITION_MASK as u32) == tag
            && entry & SLOT_POSITION_MASK as u32 != 0
            && distance != 0
            && distance <= pos
            && distance <= self.window_size
            && self.word_at(pos - distance) as u32 == word as u32;
        let candidate = pos.wrapping_sub(distance);
        let repeat_hit = repeat != 0
            && repeat <= self.window_size
            && repeat <= pos
            && self.word_at(pos - repeat) as u32 == word as u32;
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
}

/// ハッシュ表のエントリで位置に使うビット数。窓の上限 (2^23) より大きくする。
const SLOT_POSITION_BITS: u32 = 24;
/// ハッシュ表のエントリの位置部分のマスク。
const SLOT_POSITION_MASK: usize = (1 << SLOT_POSITION_BITS) - 1;
const _: () = assert!(MAX_WINDOW_LOG < SLOT_POSITION_BITS);

/// ハッシュ表の 1 エントリ (下位 24 ビットが「位置 + 1」の剰余、上位 8 ビットがタグ)。
#[inline]
fn slot_entry(pos: usize, tag: u32) -> u32 {
    tag | ((pos + 1) & SLOT_POSITION_MASK) as u32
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
) -> Option<Vec<Sequence>> {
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

    let mut sequences: Vec<Sequence> = Vec::new();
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
                let frame_distance = if pos - distance < dictionary_len {
                    distance.checked_add(frame_offset)?
                } else {
                    distance
                };
                sequences.push(Sequence {
                    literals_length: pos - literals_start,
                    offset_value: u32::try_from(resolve_repeat(
                        frame_distance as u64,
                        pos == literals_start,
                        repeat_offsets,
                    ))
                    .ok()?,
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
    if sequences.is_empty() {
        return None;
    }
    Some(sequences)
}

/// ブロックをまたぐ履歴を参照してシーケンス列を求める。
///
/// `finder` はフレーム全体の入力を参照し、処理済みブロックの位置も
/// ハッシュ表に登録済みである。`block_start` は入力全体でのブロック先頭位置。
///
/// ブロック末の未登録位置も、次のブロックから参照できるように登録する。
fn find_sequences_history(
    block: &[u8],
    block_start: usize,
    finder: &mut HistoryMatchFinder<'_>,
    repeat_offsets: &mut [u64; 3],
) -> Option<Vec<Sequence>> {
    let block_end = block_start + block.len();
    // マッチはブロック内に収めるが、ハッシュはフレーム末尾まで読み出せる。
    let search_end = block_end.min(
        finder
            .input
            .len()
            .saturating_sub(HISTORY_HASH_READ_SIZE - MIN_MATCH),
    );
    let mut sequences: Vec<Sequence> = Vec::new();
    let mut literals_start = block_start;
    let mut pos = block_start;
    // リピートオフセットはループ中ローカルに持つ。参照のまま使うと、
    // ハッシュ表への書き込みのたびに線形メモリから読み直すコードになる
    let mut reps = *repeat_offsets;
    while pos + MIN_MATCH <= search_end {
        // マッチはブロックの終端を超えて伸ばせない
        let max_length = block_end - pos;
        let repeat_distance = reps[usize::from(pos == literals_start)] as usize;
        // 次に探索する位置も同時に引く。next は literals_start より後なので、
        // そこで試すリピートオフセットは Repeated_Offset1 である
        let next = pos + 1 + ((pos - literals_start) >> 7);
        let selected = if next + MIN_MATCH <= search_end {
            let (found_at, selected) =
                finder.best_match_pair(pos, next, block_end, repeat_distance, reps[0] as usize);
            pos = found_at;
            selected
        } else {
            finder.best_match(pos, max_length, repeat_distance)
        };
        match selected {
            Some((distance, length)) => {
                // 同じ距離のまま、まだ消費していないリテラルをマッチに取り込む。
                let mut match_start = pos;
                while match_start > literals_start
                    && match_start > distance
                    && finder.input[match_start - 1] == finder.input[match_start - distance - 1]
                {
                    match_start -= 1;
                }
                let literals_length = match_start - literals_start;
                // 後方延長でリテラル長が 0 になることがある。延長後の長さで
                // 距離を一度だけ符号化する。状態は圧縮ブロック採用時に確定する。
                let offset_value = u32::try_from(resolve_repeat(
                    distance as u64,
                    literals_length == 0,
                    &mut reps,
                ))
                .ok()?;
                sequences.push(Sequence {
                    literals_length,
                    offset_value,
                    match_length: length + (pos - match_start),
                });
                // pos は探索時に登録済み。両端だけを位置順に登録し、次の探索に
                // 近い候補を残す。短いマッチでは両端が重なるので全体を 1 回辿る。
                if length > 6 {
                    finder.insert4(pos + 1);
                    finder.insert(pos + length - 2);
                    finder.insert(pos + length - 1);
                } else {
                    for offset in 1..length {
                        finder.insert(pos + offset);
                    }
                }
                pos += length;
                literals_start = pos;
            }
            None => {
                // マッチの直後は密に探索し、不一致が続くと探索間隔を広げる。
                pos += 1 + ((pos - literals_start) >> 7);
            }
        }
    }
    *repeat_offsets = reps;
    // ブロック末の未登録位置を、次ブロックの履歴として登録する。
    // ループを抜けた時点の pos はまだ未登録である。
    while pos < block_end {
        finder.insert(pos);
        pos += 1;
    }
    if sequences.is_empty() {
        return None;
    }
    Some(sequences)
}

/// Huffman コード長の上限 (RFC 8878 Section 4.2.1)。
const MAX_CODE_LENGTH: u8 = 11;
/// 4 ストリーム形式に切り替えるリテラル数の閾値
/// (参照実装 ZSTD_compressLiterals と同じ 256)。
const FOUR_STREAMS_MIN_LITERALS: usize = 256;

/// Huffman 符号化したリテラルセクションの計画。
struct HuffmanPlan {
    /// シンボルごとの重み (0 は不在)。長さ = 最後の present シンボル + 1
    weights: Vec<u8>,
    /// シンボルごとの (コード値, ビット数)
    codes: Vec<(u32, u8)>,
    /// テーブル記述を新たに書くか (false なら Treeless モード)
    new_tree: bool,
    /// テーブル記述のバイト列 (Treeless モードでは None)
    tree_description: Option<Vec<u8>>,
    /// 4 ストリーム形式かどうか
    four_streams: bool,
    /// 各ストリームの (シンボル数, ビットストリームのバイト数)
    streams: Vec<(usize, usize)>,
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
fn build_huffman_depths(counts: &[u32; 256]) -> ([u8; 256], u8) {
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
    leaves[..leaf_count].sort_unstable();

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
    let mut max_depth = 0u8;
    for index in (0..node_total).rev() {
        let parent = parents[index];
        if parent != u16::MAX {
            node_depths[index] = node_depths[usize::from(parent)] + 1;
        }
    }
    let mut depths = [0u8; 256];
    for index in 0..leaf_count {
        let symbol = (leaves[index] & 0xFF) as u8;
        depths[usize::from(symbol)] = node_depths[index];
        max_depth = max_depth.max(node_depths[index]);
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
/// 最大深度が `max_table_log` を超えるときは頻度を半分に丸めながら
/// 構築し直す (シンプルで常に有効な木が得られる方法)。
/// 参照実装の HUF_setMaxHeight (深度上限後の再均衡) は使わない。
pub fn build_huffman_table(counts: &[u32; 256], max_table_log: u8) -> Option<HuffmanEncoding> {
    let present = counts.iter().filter(|&&c| c > 0).count();
    if present < 2 {
        // シンボルが 2 つ未満では Huffman 符号を作れない
        return None;
    }
    // 表せる深さの範囲と、シンボル数を表すのに必要な最小の深さを検査する。
    // これを満たさないと頻度を半減しても木が浅くならず、ループが終わらない。
    let min_depth = (usize::BITS - (present - 1).leading_zeros()) as u8;
    if !(5..=MAX_CODE_LENGTH).contains(&max_table_log) || max_table_log < min_depth {
        return None;
    }

    let mut adjusted = *counts;
    let (depths, max_bits) = loop {
        let (depths, max_bits) = build_huffman_depths(&adjusted);
        if max_bits <= max_table_log {
            break (depths, max_bits);
        }
        // 出現シンボルの頻度を半分に丸めて (最低 1 を維持して) 構築し直す
        for count in adjusted.iter_mut() {
            if *count > 1 {
                *count = count.div_ceil(2);
            }
        }
    };

    // 重みへの変換 (RFC 8878 Section 4.2.1: Weight = Max_Number_of_Bits + 1 - Number_of_Bits)
    let last_present = (0..256)
        .rev()
        .find(|&s| counts[s] > 0)
        .expect("present is at least 2");
    let mut weights = vec![0u8; last_present + 1];
    for symbol in 0..=last_present {
        if adjusted[symbol] > 0 {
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

/// リテラルを Huffman 圧縮する計画を立てる。
///
/// Huffman が使えない・得にならない場合は `None` を返す。
/// `last_tree_weights` は直前のブロックの Huffman テーブルの重み列で、
/// 同一なら Treeless モードとして計画する。
fn build_huffman_plan(literals: &[u8], last_tree_weights: Option<&[u8]>) -> Option<HuffmanPlan> {
    if literals.is_empty() {
        return None;
    }

    // ストリーム構成 (参照実装 ZSTD_compressLiterals と同じ 256 の閾値)
    let four_streams = literals.len() >= FOUR_STREAMS_MIN_LITERALS;
    let chunk = if four_streams {
        literals.len().div_ceil(4)
    } else {
        literals.len()
    };
    // 頻度表をストリームごとに作る。各ストリームのビット数は、
    // この頻度と符号長の積和で求まるので、リテラルを走査し直さなくてよい
    let mut stream_counts = [[0u32; 256]; 4];
    for (counts, part) in stream_counts.iter_mut().zip(literals.chunks(chunk)) {
        for &byte in part {
            counts[usize::from(byte)] += 1;
        }
    }
    let mut counts = [0u32; 256];
    for (symbol, total) in counts.iter_mut().enumerate() {
        *total = stream_counts.iter().map(|counts| counts[symbol]).sum();
    }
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

    // テーブルログの決定 (参照実装 HUF_optimalTableLog の安価な評価と同じ式)
    let max_symbol = (0..256)
        .rev()
        .find(|&s| counts[s] > 0)
        .expect("counts are not empty");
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

    // 木を構築する (深度上限を満たすまで頻度を半減してやり直す)
    let encoding = build_huffman_table(&counts, table_log)?;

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
        // 直接表現が使えず FSE 圧縮も条件を満たさないなら Huffman を諦める
        _ => None,
    }?;

    // 各ストリームのビット数とバイト数を正確に計算する
    let mut streams: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    let stream_count = if four_streams { 4 } else { 1 };
    for (stream_index, counts) in stream_counts.iter().enumerate().take(stream_count) {
        let count = if stream_index < 3 && four_streams {
            chunk
        } else {
            literals.len() - cursor
        };
        let bits: u64 = counts
            .iter()
            .zip(&encoding.codes)
            .map(|(&n, &(_, nb))| u64::from(n) * u64::from(nb))
            .sum();
        // 終端 1 ビットを含めてバイト境界に切り上げる
        let bytes = (bits + 1).div_ceil(8);
        streams.push((count, bytes as usize));
        cursor += count;
    }

    // 新しいテーブルを書くか、Treeless で再利用するか
    let new_tree = last_tree_weights != Some(encoding.weights.as_slice());

    // セクション全体のサイズを見積もる (ヘッダ + テーブル記述 + ストリーム)
    let tree_size = if new_tree { tree_description.len() } else { 0 };
    let jump_size = if four_streams { 6 } else { 0 };
    let streams_size: usize = streams.iter().map(|&(_, bytes)| bytes).sum();
    let compressed_size = tree_size + jump_size + streams_size;
    let total = literals_header_size(literals.len()) + compressed_size;

    Some(HuffmanPlan {
        weights: encoding.weights,
        codes: encoding.codes,
        new_tree,
        tree_description: if new_tree {
            Some(tree_description)
        } else {
            None
        },
        four_streams,
        streams,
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
    // シンボルから (コード | ビット数 << 16) を引く表。u8 で引く 256 要素の
    // 固定長にして境界検査を省く
    let mut codes = [0u32; 256];
    for (slot, &(code, nb)) in codes.iter_mut().zip(&plan.codes) {
        debug_assert!(nb <= MAX_CODE_LENGTH && code < (1u32 << nb));
        *slot = code | (u32::from(nb) << 16);
    }
    // 出力は先に計画したサイズ + 8 バイトまで広げ、8 バイトの固定長で書く。
    // WebAssembly では可変長の追記が memory.copy の呼び出しと容量確認になる
    let streams_start = out.len();
    let streams_len: usize = plan.streams.iter().map(|&(_, bytes)| bytes).sum();
    out.resize(streams_start + streams_len + 8, 0);
    let mut pos = streams_start;
    let mut cursor = 0usize;
    for &(count, bytes) in &plan.streams {
        let stream_start = pos;
        let mut buffer = 0u64;
        let mut buffered = 0u32;
        // 末尾のシンボルから順に、下位ビットから詰める。
        // 4 シンボル (最大 44 ビット) ごとに、完成したバイトを書き出す。
        // 書き出し後の残りは 7 ビット以下なので、u64 に必ず収まる
        let mut quads = literals[cursor..cursor + count].rchunks_exact(4);
        for quad in &mut quads {
            for &byte in quad.iter().rev() {
                let entry = codes[usize::from(byte)];
                buffer |= u64::from(entry & 0xFFFF) << buffered;
                buffered += entry >> 16;
            }
            out[pos..pos + 8].copy_from_slice(&buffer.to_le_bytes());
            let complete = (buffered / 8) as usize;
            pos += complete;
            buffer >>= complete * 8;
            buffered -= complete as u32 * 8;
        }
        // 先頭側の端数 (3 シンボル以下) と終端 1 ビット
        for &byte in quads.remainder().iter().rev() {
            let entry = codes[usize::from(byte)];
            buffer |= u64::from(entry & 0xFFFF) << buffered;
            buffered += entry >> 16;
        }
        buffer |= 1u64 << buffered;
        out[pos..pos + 8].copy_from_slice(&buffer.to_le_bytes());
        pos += (buffered as usize / 8) + 1;
        debug_assert_eq!(pos - stream_start, bytes);
        cursor += count;
    }
    out.truncate(pos);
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

/// デコードの逆順で渡されたフィールドを、下位ビットから順に書く。
///
/// 出力先の `Vec` に直接書き込み、完成したビット列を別バッファへ
/// コピーしない。
struct BitWriter<'a> {
    out: &'a mut Vec<u8>,
    /// 次に書き込むバイト位置 (`out` は余白を含めて先に広げてある)
    pos: usize,
    buffer: u64,
    buffered: u32,
}

impl<'a> BitWriter<'a> {
    /// `max_bytes` は書き込むバイト数の上限 (終端を含む)。
    ///
    /// 出力を上限 + 8 バイトまで先に広げ、書き込みのたびに `Vec` の
    /// 容量を確かめないようにする。`finish` で実際の長さに切り詰める。
    fn new(out: &'a mut Vec<u8>, max_bytes: usize) -> Self {
        let pos = out.len();
        out.resize(pos + max_bytes + 8, 0);
        Self {
            out,
            pos,
            buffer: 0,
            buffered: 0,
        }
    }

    /// `value` の下位 `nb_bits` ビットを LSB から順に追加する。
    #[inline(always)]
    fn push(&mut self, value: u64, nb_bits: u32) {
        debug_assert!(nb_bits <= 56);
        // nb_bits が 0 でも 64 ビットのシフトにならないよう 2 回に分ける
        let mask = ((1u64 << 1) << nb_bits).wrapping_sub(1) >> 1;
        self.buffer |= (value & mask) << self.buffered;
        self.buffered += nb_bits;
        // 8 バイトを固定長で書き、完成したバイト数だけ位置を進める。
        // 可変長のコピーは WebAssembly で memory.copy の呼び出しになる
        let bytes = (self.buffered / 8) as usize;
        self.out[self.pos..self.pos + 8].copy_from_slice(&self.buffer.to_le_bytes());
        self.pos += bytes;
        // bytes は最大 7 なので 64 ビットのシフトにはならない
        self.buffer >>= bytes * 8;
        self.buffered -= (bytes * 8) as u32;
        debug_assert!(self.buffered < 8);
    }

    /// 終端 1 ビットとパディングを付けて書き出しを終える。
    fn finish(mut self) {
        self.buffer |= 1u64 << self.buffered;
        self.buffered += 1;
        let bytes = self.buffered.div_ceil(8) as usize;
        self.out[self.pos..self.pos + 8].copy_from_slice(&self.buffer.to_le_bytes());
        self.out.truncate(self.pos + bytes);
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
}

impl SequenceTablePlan {
    /// モードのビット値 (RFC 8878 Section 3.1.1.3.2.1 Table 15)。
    fn mode_bits(&self) -> u8 {
        match self {
            Self::Predefined => 0,
            Self::Rle(_) => 1,
            Self::FseCompressed(..) => 2,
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

/// コード列から FSE テーブルのモードを選ぶ。
///
/// 参照実装 ZSTD_selectEncodingType (高速ストラテジ系) の移植である。
/// Repeat モードは使わない (書いても得になる場面が限られるため)。
/// どのモードでも書けないコード列は `None` を返す。
fn select_sequence_mode(
    count: usize,
    last: u8,
    counts: &[u32],
    spec: &SequenceTypeSpec,
) -> Option<SequenceTablePlan> {
    let most_frequent = counts.iter().copied().max().expect("empty histogram");
    if most_frequent == count as u32 {
        // 全シーケンスで同一コード。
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

    // 小さいブロックや偏りが大きい分布では既定分布のほうが得
    // (参照実装の動的 FSE 最低シーケンス数の計算と同じ式。mult = 7 は
    // ZSTD_fast 相当)
    let mult: u64 = 7;
    let dynamic_fse_nb_seq_min = ((1u64 << spec.default_log) * mult) >> 3;
    if fits_predefined(counts, spec)
        && ((count as u64) < dynamic_fse_nb_seq_min
            || (most_frequent as usize) < count >> (usize::from(spec.default_log) - 1))
    {
        return Some(SequenceTablePlan::Predefined);
    }

    // FSE_Compressed モード。
    // 最後のシンボルは最終 state を自由に選べるので、分布から 1 減らして
    // 確率を節約する (参照実装 ZSTD_buildCTable と同じ)
    let mut adjusted = counts.to_vec();
    let last_code = usize::from(last);
    if adjusted[last_code] > 1 {
        adjusted[last_code] -= 1;
    }
    match fse::normalize_counts(&adjusted, spec.max_code, table_log) {
        Ok(normalized) => Some(SequenceTablePlan::FseCompressed(normalized, table_log)),
        // 正規化できない場合は既定分布にフォールバックする。
        // 既定分布にも無いコードなら、このブロックは圧縮しない
        Err(_) if fits_predefined(counts, spec) => Some(SequenceTablePlan::Predefined),
        Err(_) => None,
    }
}

/// シーケンスの符号と、デコードの逆順で詰めた追加ビット。
struct SequenceCode {
    ll: u8,
    ml: u8,
    of: u8,
    extra_bits: u8,
    extras: u64,
}

/// シーケンスセクションを書き込む。
///
/// FSE テーブルはコード列の分布に応じて RLE / Predefined / FSE_Compressed
/// のいずれかのモードで書く。
///
/// コード列に適合するテーブルを用意できないときは `false` を返す。
/// その場合 `out` には途中までのバイトが残ることがある。呼び出し側は
/// 圧縮ブロック自体を捨てて raw ブロックにフォールバックする。
fn write_sequences_section(sequences: &[Sequence], out: &mut Vec<u8>) -> bool {
    let count = sequences.len();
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

    // 頻度表は 64 要素にして、コードを 63 でマスクして数える。
    // コードは最大 52 なのでマスクは値を変えず、境界検査だけが消える
    let mut ll_counts = [0u32; 64];
    let mut of_counts = [0u32; 64];
    let mut ml_counts = [0u32; 64];
    let codes: Vec<SequenceCode> = sequences
        .iter()
        .map(|sequence| {
            let (ll_code, ll_extra) = literals_length_code(sequence.literals_length as u32);
            let offset_value = sequence.offset_value;
            let of_code = 31 - offset_value.leading_zeros();
            let of_extra = u64::from(offset_value - (1u32 << of_code));
            let (ml_code, ml_extra) = match_length_code(sequence.match_length as u32);
            let ll_extra_bits = u32::from(LITERALS_LENGTH_EXTRA_BITS[usize::from(ll_code)]);
            let ml_extra_bits = u32::from(MATCH_LENGTH_EXTRA_BITS[usize::from(ml_code)]);
            ll_counts[usize::from(ll_code) & 63] += 1;
            of_counts[of_code as usize & 63] += 1;
            ml_counts[usize::from(ml_code) & 63] += 1;
            SequenceCode {
                ll: ll_code,
                of: of_code as u8,
                ml: ml_code,
                extras: u64::from(ll_extra)
                    | (u64::from(ml_extra) << ll_extra_bits)
                    | (of_extra << (ll_extra_bits + ml_extra_bits)),
                extra_bits: (ll_extra_bits + ml_extra_bits + of_code) as u8,
            }
        })
        .collect();
    let ll_counts = &ll_counts[..LITERALS_LENGTH_BASE.len()];
    let of_counts = &of_counts[..32];
    let ml_counts = &ml_counts[..MATCH_LENGTH_BASE.len()];

    let Some((last, rest)) = codes.split_last() else {
        return false;
    };
    // モード決定
    let Some(ll_plan) = select_sequence_mode(count, last.ll, ll_counts, &LITERALS_LENGTH_TYPE_SPEC)
    else {
        return false;
    };
    let Some(of_plan) = select_sequence_mode(count, last.of, of_counts, &OFFSET_TYPE_SPEC) else {
        return false;
    };
    let Some(ml_plan) = select_sequence_mode(count, last.ml, ml_counts, &MATCH_LENGTH_TYPE_SPEC)
    else {
        return false;
    };
    let modes = ll_plan.mode_bits() << 6 | of_plan.mode_bits() << 4 | ml_plan.mode_bits() << 2;
    out.push(modes);

    // テーブル記述の順序は LL → OF → ML。各表の初期状態は最後のコードで決める。
    let mut ll_walk = prepare_sequence_table(ll_plan, last.ll, &LITERALS_LENGTH_TYPE_SPEC, out);
    let mut of_walk = prepare_sequence_table(of_plan, last.of, &OFFSET_TYPE_SPEC, out);
    let mut ml_walk = prepare_sequence_table(ml_plan, last.ml, &MATCH_LENGTH_TYPE_SPEC, out);

    // RLE モードも同じ手順を使える。0 ビットのフィールドは出力されない。
    // 1 シーケンスは最大で state 26 ビットと追加ビット 63 ビット、
    // 最後に初期 state 26 ビットと終端 1 ビットを書く
    let max_bytes = (count * (26 + 63)).div_ceil(8) + 8;
    let mut writer = BitWriter::new(out, max_bytes);
    // デコード順のフィールドを逆順に書き出す。
    // 連続するフィールドは 1 回の push にまとめ、呼び出し回数を減らす。
    for (index, code) in codes.iter().enumerate().rev() {
        // state 更新 (デコード順は LL → ML → OF)。
        // 直後の追加ビットと合わせて 56 ビット以内なら 1 回で書く。
        let (state_value, state_nb) = if index < rest.len() {
            let (of_bits, of_nb) = of_walk.step(code.of);
            let (ml_bits, ml_nb) = ml_walk.step(code.ml);
            let (ll_bits, ll_nb) = ll_walk.step(code.ll);
            let of_nb_u = u32::from(of_nb);
            let ml_nb_u = u32::from(ml_nb);
            let value = u64::from(of_bits)
                | (u64::from(ml_bits) << of_nb_u)
                | (u64::from(ll_bits) << (of_nb_u + ml_nb_u));
            (value, of_nb_u + ml_nb_u + u32::from(ll_nb))
        } else {
            (0, 0)
        };
        // 追加ビット (デコード順は offset → ML → LL)
        let total_nb = state_nb + u32::from(code.extra_bits);
        if total_nb <= 56 {
            writer.push(state_value | (code.extras << state_nb), total_nb);
        } else {
            // 全体が 56 ビットを超えたら state と追加ビットを分ける。
            // 追加ビットだけでも最大 63 ビットあるため、下位から順に書く。
            writer.push(state_value, state_nb);
            let extra_nb = u32::from(code.extra_bits);
            let low = extra_nb.min(56);
            writer.push(code.extras, low);
            writer.push(code.extras >> low, extra_nb - low);
        }
    }
    // 初期 state (デコード順は LL → OF → ML)
    let ml_nb = u32::from(ml_walk.accuracy_log);
    let of_nb = u32::from(of_walk.accuracy_log);
    let ll_nb = u32::from(ll_walk.accuracy_log);
    writer.push(
        ml_walk.state() | (of_walk.state() << ml_nb) | (ll_walk.state() << (ml_nb + of_nb)),
        ml_nb + of_nb + ll_nb,
    );
    writer.finish();
    true
}

/// モードに応じたシーケンス用テーブルを用意し、テーブル記述を書き込む。
fn prepare_sequence_table(
    plan: SequenceTablePlan,
    last: u8,
    spec: &SequenceTypeSpec,
    out: &mut Vec<u8>,
) -> StateWalker {
    let table = match plan {
        SequenceTablePlan::Predefined => {
            fse::predefined_table(spec.default_distribution, spec.default_log)
                .expect("invalid predefined distribution")
        }
        SequenceTablePlan::Rle(symbol) => {
            out.push(symbol);
            FseTable::new_rle(symbol)
        }
        SequenceTablePlan::FseCompressed(normalized, table_log) => {
            let description = fse::write_normalized_counts(&normalized, table_log)
                .expect("invalid normalized counts");
            out.extend_from_slice(&description);
            fse::build_decode_table(&normalized, table_log)
                .expect("invalid normalized distribution")
        }
    };
    StateWalker::new(&table, last)
}

/// シンボルごとの状態遷移の定数 (参照実装の `FSE_symbolCompressionTransform`)。
#[derive(Clone, Copy, Default)]
struct SymbolTransform {
    /// `(x + delta_nb_bits) >> 16` が出力するビット数になる
    delta_nb_bits: u32,
    /// `(x >> ビット数) + delta_find_state` が状態表の添字になる
    delta_find_state: i32,
}

/// [`StateWalker`] の状態表の長さ (accuracy log の上限 9 に対応)。
const STATE_TABLE_LEN: usize = 1 << fse::MAX_ACCURACY_LOG;

/// 復号の逆順でシーケンスを書き出すための FSE 状態。
///
/// 状態は表の長さを足した値 `x` (表の長さ以上、その 2 倍未満) で持つ。
/// 復号の逆順に書くループで境界検査を省くため、変換表はシンボル (u8) の
/// 全範囲、状態表は accuracy log の上限 (9) に合わせた固定長にする。
struct StateWalker {
    transforms: [SymbolTransform; 256],
    /// 序数から次の `x` を引く表
    states: [u16; STATE_TABLE_LEN],
    accuracy_log: u8,
    x: u32,
}

impl StateWalker {
    fn new(table: &FseTable, last: u8) -> Self {
        let table_size = 1u32 << table.accuracy_log;
        let mut frequencies = [0u16; 256];
        for entry in &table.entries {
            frequencies[usize::from(entry.symbol)] += 1;
        }
        // 同じシンボルの状態を 1 区間に集める。必要な要素数は復号表と同じ。
        //
        // 復号表は同じシンボルの各状態に `f..2*f` の序数を昇順で割り当てる。
        // 逆に `x` を上位の序数と下位の追加ビットに分ける。最大幅 `m` で
        // 割った序数が `f` に届かない (`x < f << m`) なら幅を 1 減らす。
        // この判定を、`x` に定数を足して 16 ビット右シフトするだけで行えるよう
        // `delta_nb_bits = (m << 16) - (f << m)` を前もって求める。
        let mut transforms = [SymbolTransform::default(); 256];
        let mut next = [0u16; 256];
        let mut start = 0i32;
        for ((cursor, transform), &f) in next.iter_mut().zip(&mut transforms).zip(&frequencies) {
            if f != 0 {
                let max_bits = u32::from(table.accuracy_log) - f.ilog2();
                let threshold = u32::from(f) << max_bits;
                *cursor = start as u16;
                *transform = SymbolTransform {
                    delta_nb_bits: (max_bits << 16).wrapping_sub(threshold),
                    delta_find_state: start - i32::from(f),
                };
                start += i32::from(f);
            }
        }
        debug_assert!(table.entries.len() <= STATE_TABLE_LEN);
        let mut states = [0u16; STATE_TABLE_LEN];
        for (state, entry) in table.entries.iter().enumerate() {
            let cursor = &mut next[usize::from(entry.symbol)];
            states[usize::from(*cursor) & (STATE_TABLE_LEN - 1)] =
                (state as u32 + table_size) as u16;
            *cursor += 1;
        }
        // 最後のシンボルの区間の先頭の状態から始める
        let last_start = transforms[usize::from(last)].delta_find_state
            + i32::from(frequencies[usize::from(last)]);
        let x = u32::from(states[last_start as usize & (STATE_TABLE_LEN - 1)]);
        Self {
            transforms,
            states,
            accuracy_log: table.accuracy_log,
            x,
        }
    }

    /// シンボルを 1 つ符号化し、出力するビットとその数を返す。
    #[inline]
    fn step(&mut self, symbol: u8) -> (u32, u8) {
        let t = self.transforms[usize::from(symbol)];
        let width = self.x.wrapping_add(t.delta_nb_bits) >> 16;
        let bits = self.x & ((1 << width) - 1);
        let index = ((self.x >> width) as i32 + t.delta_find_state) as usize;
        // 添字は構築上つねに表の長さ未満で、マスクは境界検査を消すためだけのもの
        self.x = u32::from(self.states[index & (STATE_TABLE_LEN - 1)]);
        (bits, width as u8)
    }

    /// 復号側の初期状態 (表の長さを引いた値) を返す。
    fn state(&self) -> u64 {
        u64::from(self.x - (1 << self.accuracy_log))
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
