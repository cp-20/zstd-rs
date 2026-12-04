//! decoder モジュールの単体テスト。
//!
//! `tests/fixtures/` の圧縮データは `zstd` CLI v1.6.0 を使って再生成できる。
//! 一部のフレームは手で組み立てる。生成手順は `scripts/README.md` を参照すること。
//! オリジナルデータは保存していないため、復号結果はバイト長と
//! XXH64 ハッシュで検証する (ハッシュ値は生成時に xxhsum -H1 で記録した)。

use shiguredo_zstd::decoder::{self, Decoder};
use shiguredo_zstd::encoder;
use shiguredo_zstd::error::Error;
use shiguredo_zstd::xxhash;

/// tests/fixtures/<name> の内容を読み込む
fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("フィクスチャ {name} の読み込みに失敗: {e}"))
}

/// 復号結果がサイズと XXH64 ハッシュと一致することを確認する
fn assert_decoded_matches(compressed: &[u8], expected_len: usize, expected_hash: u64) {
    let decoded = decoder::decode(compressed).expect("圧縮データを復号できるはず");
    assert_eq!(decoded.len(), expected_len, "復号後のバイト長が一致しない");
    assert_eq!(
        xxhash::xxh64(&decoded),
        expected_hash,
        "復号結果の XXH64 ハッシュが一致しない"
    );
}

#[test]
fn decodes_hello() {
    // 内容が分かっている小さなデータはバイト単位で比較する
    assert_eq!(
        decoder::decode(&fixture("hello_l3.zst")).expect("復号できる"),
        b"hello"
    );
}

#[test]
fn decodes_empty_input() {
    // 空データのフレーム (サイズ 0 の raw ブロック 1 個)
    assert_eq!(
        decoder::decode(&fixture("empty_l3.zst")).expect("復号できる"),
        b""
    );
}

#[test]
fn decodes_lorem_at_various_levels() {
    // 圧縮レベル違い (3 / 9 / 19)。レベル 19 は treeless リテラルや
    // FSE 圧縮テーブルを多用する
    for name in ["lorem_l3.zst", "lorem_l9.zst", "lorem_l19.zst"] {
        assert_decoded_matches(&fixture(name), 10240, 0xE0C6_4485_75CD_84A6);
    }
}

#[test]
fn decodes_lorem_without_checksum() {
    // Content_Checksum 無しのフレーム
    assert_decoded_matches(
        &fixture("lorem_l3_nocksum.zst"),
        10240,
        0xE0C6_4485_75CD_84A6,
    );
}

#[test]
fn decodes_lorem_streamed() {
    // Frame_Content_Size が無いフレーム (パイプ入力から生成)
    assert_decoded_matches(
        &fixture("lorem_stream_l3.zst"),
        10240,
        0xE0C6_4485_75CD_84A6,
    );
}

#[test]
fn decodes_incompressible_data() {
    // 圧縮不可能データは raw ブロックになる
    assert_decoded_matches(&fixture("random_l3.zst"), 4096, 0x2727_A1FB_BAE9_5315);
}

#[test]
fn decodes_repetitive_multiblock_data() {
    // 300KB の反復データ: 複数ブロック + RLE 的なブロック構成
    assert_decoded_matches(&fixture("repeat_l3.zst"), 307440, 0x06B9_91B5_4D12_F75F);
    assert_decoded_matches(&fixture("repeat_l19.zst"), 307440, 0x06B9_91B5_4D12_F75F);
    // チェックサム無しのマルチブロック
    assert_decoded_matches(
        &fixture("repeat_l3_nocksum.zst"),
        307440,
        0x06B9_91B5_4D12_F75F,
    );
}

#[test]
fn decodes_single_byte_runs() {
    // 単純反復データ (RLE ブロックや RLE シーケンステーブルが誘発しやすい)
    assert_decoded_matches(&fixture("runs_l3.zst"), 131071, 0x8831_E22E_EC36_315B);
    assert_decoded_matches(&fixture("runs_l19.zst"), 131071, 0x8831_E22E_EC36_315B);
}

#[test]
fn decodes_far_references() {
    // 約 512KB 先を参照するマッチを含むデータ (--long で大きなウィンドウを宣言)
    assert_decoded_matches(&fixture("far_l3.zst"), 526752, 0x979B_FF10_244A_2E12);
    assert_decoded_matches(
        &fixture("far_l19_long25.zst"),
        526752,
        0x979B_FF10_244A_2E12,
    );
}

#[test]
fn decodes_rle_blocks() {
    // 単一バイトのラン: RLE ブロック + RLE シーケンスモード
    assert_decoded_matches(&fixture("all_a_l3.zst"), 200000, 0xECD1_A3B9_346A_2936);
}

#[test]
fn decodes_uniform_sequences() {
    // 均一なシーケンス構造のデータ
    assert_decoded_matches(&fixture("uniform_l3.zst"), 130200, 0xCF77_EF06_26AC_442B);
    assert_decoded_matches(&fixture("uniform_l19.zst"), 130200, 0xCF77_EF06_26AC_442B);
}

#[test]
fn decodes_hand_crafted_rle_literals() {
    // scripts/craft_test_frames.py が手で組み立てた RLE リテラルのフレーム
    // (内容は既知なのでバイト単位で比較する)
    assert_eq!(
        decoder::decode(&fixture("craft_rle_lits.zst")).expect("復号できる"),
        vec![b'A'; 1000]
    );
}

#[test]
fn decodes_hand_crafted_treeless_literals() {
    // Compressed_Literals の直後に Treeless_Literals で同じテーブルを再利用する
    // 手作りフレーム (内容は既知)
    assert_eq!(
        decoder::decode(&fixture("craft_treeless.zst")).expect("復号できる"),
        b"AABAAB"
    );
}

#[test]
fn decodes_hand_crafted_four_streams() {
    // ジャンプテーブル付き 4 ストリーム Huffman の手作りフレーム (内容は既知)
    assert_eq!(
        decoder::decode(&fixture("craft_4stream.zst")).expect("復号できる"),
        b"AAABBBCC"
    );
}

#[test]
fn decodes_mixed_data_at_various_levels() {
    // テキスト / 乱数 / 長いラン / 長距離参照の混合データ
    // レベル 1 (raw リテラル中心) から 22 (--ultra) まで
    for name in [
        "mixed_l1.zst",
        "mixed_l3.zst",
        "mixed_l12.zst",
        "mixed_l19_long20.zst",
        "mixed_l22.zst",
    ] {
        assert_decoded_matches(&fixture(name), 300868, 0xBC18_65E9_0421_2848);
    }
}

#[test]
fn decodes_concatenated_frames() {
    // 複数フレームの連結は各フレームの復号結果の連結になる
    // (RFC 8878 Section 3.1)
    let decoded = decoder::decode(&fixture("multi_hello.zst")).expect("復号できる");
    assert_eq!(decoded, b"hellohellohello");
}

#[test]
fn skips_skippable_frames() {
    // skippable フレーム (マジック 0x184D2A50-0x184D2A5F) を読み飛ばせること
    let mut input = Vec::new();
    // マジックナンバー 0x184D2A50 (リトルエンディアン)
    input.extend_from_slice(&0x184D2A50u32.to_le_bytes());
    // ユーザデータ 4 バイト
    input.extend_from_slice(&4u32.to_le_bytes());
    input.extend_from_slice(b"META");
    // 通常フレームを後ろに付ける
    input.extend_from_slice(&fixture("hello_l3.zst"));
    assert_eq!(decoder::decode(&input).expect("復号できる"), b"hello");

    // 最上位のマジックナンバー (0x184D2A5F) も試す
    let mut input2 = Vec::new();
    input2.extend_from_slice(&0x184D2A5Fu32.to_le_bytes());
    input2.extend_from_slice(&0u32.to_le_bytes());
    input2.extend_from_slice(&fixture("hello_l3.zst"));
    assert_eq!(decoder::decode(&input2).expect("復号できる"), b"hello");
}

#[test]
fn rejects_empty_input() {
    assert_eq!(decoder::decode(b""), Err(Error::EmptyInput));
}

#[test]
fn rejects_bad_magic_number() {
    let mut input = fixture("hello_l3.zst");
    input[0] = 0x00;
    assert_eq!(decoder::decode(&input), Err(Error::BadMagicNumber));
}

#[test]
fn rejects_truncated_input() {
    let input = fixture("lorem_l3.zst");
    // 途中で切れた入力は必ずエラーになる
    for len in [0usize, 1, 4, 6, 10, 20, 50] {
        let result = decoder::decode(&input[..len.min(input.len())]);
        assert!(
            result.is_err(),
            "{len} バイトの切り詰め入力でエラーになるはず"
        );
    }
}

#[test]
fn rejects_corrupted_checksum() {
    // チェックサム領域 (最終 4 バイト) を壊すとエラーになる
    let mut input = fixture("hello_l3.zst");
    let last = input.len() - 1;
    input[last] ^= 0xFF;
    assert_eq!(decoder::decode(&input), Err(Error::ChecksumMismatch));
}

#[test]
fn rejects_reserved_bit_in_frame_header() {
    // フレームヘッダの予約ビット (bit 3) が立っているとエラーになる
    let mut input = fixture("hello_l3.zst");
    input[4] |= 0x08;
    assert_eq!(decoder::decode(&input), Err(Error::BadFrameHeader));
}

#[test]
fn rejects_content_size_mismatch() {
    // Frame_Content_Size を書き換えると復号サイズと不一致でエラーになる
    let mut input = fixture("hello_l3.zst");
    input[5] = 6; // 本来は 5
    assert_eq!(
        decoder::decode(&input),
        Err(Error::FrameContentSizeMismatch)
    );
}

#[test]
fn rejects_reserved_block_type() {
    // ブロック種別 3 (予約) は不正
    let mut input = fixture("hello_l3.zst");
    // ブロックヘッダ (マジック+ヘッダの直後 3 バイト) のブロック種別を 3 にする
    input[6] |= 0x06;
    assert_eq!(decoder::decode(&input), Err(Error::BadBlockHeader));
}

#[test]
fn rejects_reserved_bits_in_sequences_modes() {
    // Symbol_Compression_Modes の予約ビット (下位 2 ビット) が立っていると
    // エラーになること。
    // lorem_l3.zst は 単一圧縮ブロックで、シーケンスセクションは
    // ブロック先頭 + 83 バイトから始まる (リテラルヘッダ 3 + 圧縮リテラル 80)。
    // レイアウト: [nbseq (1 バイト)][modes (1 バイト)][ビットストリーム]
    let mut input = fixture("lorem_l3.zst");
    let modes_position = 4 + 1 + 2 + 3 + 3 + 80 + 1;
    assert_eq!(input[modes_position], 0x00, "modes は既定モードであること");
    input[modes_position] |= 0x03;
    assert_eq!(decoder::decode(&input), Err(Error::BadSequencesSection));
}

#[test]
fn rejects_dictionary_frames() {
    // 辞書を渡さない復号は、Dictionary_ID 付きフレームを拒否する
    // hello_l3.zst のフレームヘッダを手で構成して辞書 ID (4 バイト) を足す
    // descriptor 0x24 に did_flag=3 (4 バイト) を足すと 0x27 になる
    let mut input = Vec::new();
    input.extend_from_slice(&0xFD2FB528u32.to_le_bytes());
    input.push(0x27); // fcs_flag=0, single=1, checksum=1, did_flag=3
    input.extend_from_slice(&0x12345678u32.to_le_bytes());
    input.push(5); // Frame_Content_Size = 5
    // ここにブロックを置く (中身は何でもよい。辞書 ID 時点でエラーになる)
    input.extend_from_slice(&[0x29, 0x00, 0x00, b'h', b'e', b'l', b'l', b'o']);
    assert_eq!(decoder::decode(&input), Err(Error::DictionaryMismatch));
}

#[test]
fn decompresses_concatenated_frames_into_existing_output() {
    // 既存の内容を壊さずに追記する。空入力は 0 フレームとして扱う
    let mut decoder = Decoder::new();
    let mut output = b"prefix:".to_vec();
    decoder
        .decompress(&fixture("hello_l3.zst"), &mut output, usize::MAX)
        .expect("復号できるはず");
    decoder
        .decompress(b"", &mut output, usize::MAX)
        .expect("空入力は成功するはず");
    decoder
        .decompress(&fixture("hello_l3.zst"), &mut output, usize::MAX)
        .expect("復号できるはず");
    assert_eq!(output, b"prefix:hellohello");
}

#[test]
fn rejects_output_larger_than_limit() {
    let input = fixture("lorem_l3.zst"); // 展開後 10240 バイト
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    // 上限ぴったりなら成功する
    decoder
        .decompress(&input, &mut output, 10240)
        .expect("上限ぴったりのケースは成功するはず");
    assert_eq!(output.len(), 10240);
    // 1 バイトでも狭いとエラーになる
    let mut output = Vec::new();
    assert_eq!(
        decoder.decompress(&input, &mut output, 10239),
        Err(Error::OutputTooLarge)
    );
    // エラー時は output が変更されていないこと
    assert!(output.is_empty());
}

#[test]
fn never_exceeds_limit_with_multiblock_frames() {
    // 複数ブロックのフレームでも、追記バイト数の上限を超える入力は
    // ブロックの反映前の時点でエラーになり、output は呼び出し前の内容に戻る。
    // Vec の capacity はアモーティズドに伸びるため観測には使えないが、
    // 長さが上限以下に保たれること自体がメモリ安全性の保証になる
    let input = fixture("repeat_l3.zst"); // 展開後 307440 バイト (3 ブロック)
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    // 最初のブロックぶん (131072) を上限にする
    assert_eq!(
        decoder.decompress(&input, &mut output, 131072),
        Err(Error::OutputTooLarge)
    );
    assert!(output.is_empty(), "エラー時は output が呼び出し前に戻る");
    // 上限を広げれば完全に復号できる
    decoder
        .decompress(&input, &mut output, usize::MAX)
        .expect("十分な上限があれば復号できるはず");
    assert_eq!(output.len(), 307440);
    assert_eq!(
        decoder::decode(&input).expect("一括復号と一致するはず"),
        output
    );
}

#[test]
fn rejects_frames_declaring_larger_content_than_limit() {
    // Frame_Content_Size が上限を超えるフレームは復号前に拒否される
    let mut input = fixture("hello_l3.zst");
    input[5] = 100; // FCS を 100 に改変
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    assert_eq!(
        decoder.decompress(&input, &mut output, 10),
        Err(Error::OutputTooLarge)
    );
    assert!(output.is_empty());
}

#[test]
fn rejects_frames_requiring_larger_window_than_limit() {
    // lorem_stream_l3 は Window_Descriptor で windowLog 21 (2MB) を要求する
    let input = fixture("lorem_stream_l3.zst");
    let mut decoder = Decoder::new();
    // 上限を 8KB に絞ると拒否される
    decoder.set_max_window_size(8 * 1024);
    let mut output = Vec::new();
    assert_eq!(
        decoder.decompress(&input, &mut output, usize::MAX),
        Err(Error::WindowTooLarge)
    );
    assert!(output.is_empty());
    // 上限を広げると復号できる
    decoder.set_max_window_size(1 << 21);
    decoder
        .decompress(&input, &mut output, usize::MAX)
        .expect("十分な上限があれば復号できるはず");
    assert_eq!(
        decoder::decode(&input).expect("一括復号と一致するはず"),
        output
    );
}

#[test]
fn keeps_window_when_content_size_exceeds_the_window_limit() {
    // 内容サイズと窓は別である。内容サイズが 8 MB を超えても、
    // Window_Descriptor の窓が上限以内なら窓では拒否しない
    // (RFC 8878 Section 3.1.1.1.1.2)。Parquet のページは内容サイズを
    // 持ち、窓はそれより小さいことがある
    let mut frame = encoder::encode(b"hello hello hello").expect("圧縮できるはず");
    // 既定のエンコーダは 4 バイトの Frame_Content_Size を窓の直後に書く
    assert_eq!(frame[4] & 0xC0, 0x80, "FCS は 4 バイト形式である");
    frame[6..10].copy_from_slice(&16_000_000u32.to_le_bytes());
    let mut decoder = Decoder::new();
    decoder.set_max_window_size(decoder::RECOMMENDED_MAX_WINDOW_SIZE);
    let mut output = Vec::new();
    assert_eq!(
        decoder.decompress(&frame, &mut output, usize::MAX),
        Err(Error::FrameContentSizeMismatch)
    );
    assert!(output.is_empty());
}

#[test]
fn rejects_single_segment_frame_whose_content_size_exceeds_window_limit() {
    // Single_Segment では窓が内容サイズそのものになる
    let mut frame = Vec::new();
    frame.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    frame.push(0xA0); // Single_Segment かつ 4 バイトの内容サイズ
    frame.extend_from_slice(&16_000_000u32.to_le_bytes());
    frame.extend_from_slice(&[0x01, 0x00, 0x00]); // 空の最終 raw ブロック
    let mut decoder = Decoder::new();
    decoder.set_max_window_size(decoder::RECOMMENDED_MAX_WINDOW_SIZE);
    let mut output = Vec::new();
    assert_eq!(
        decoder.decompress(&frame, &mut output, usize::MAX),
        Err(Error::WindowTooLarge)
    );
    assert!(output.is_empty());
}

#[test]
fn restores_output_on_any_error() {
    // 復号の途中でエラーになった場合も output は呼び出し前の内容に戻る
    let mut input = fixture("lorem_l3.zst");
    // チェックサムを壊す (最終ブロックの後で失敗する)
    let last = input.len() - 1;
    input[last] ^= 0xFF;
    let mut decoder = Decoder::new();
    let mut output = b"keep".to_vec();
    assert_eq!(
        decoder.decompress(&input, &mut output, usize::MAX),
        Err(Error::ChecksumMismatch)
    );
    assert_eq!(output, b"keep");
}

#[test]
fn rejects_skippable_frame_with_huge_size() {
    // Frame_Size が u32 の最大値でも、長さ計算が折り返さずに終端エラーになる
    // (32 ビット環境で 8 + size が 0 に回り込むと無限ループになるため)
    let mut input = Vec::new();
    input.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    input.extend_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decoder::decode(&input), Err(Error::UnexpectedEof));
}

#[test]
fn rejects_four_stream_literals_below_minimum() {
    // 4 ストリーム形式は 6 リテラル未満では使えない (Errata 7297)。
    // リテラル数 4 の 4 ストリーム指定は、ジャンプテーブルを読む前に拒否する。
    let input = [
        0x28, 0xB5, 0x2F, 0xFD, // マジックナンバー
        0x20, 0x04, // single segment、Frame_Content_Size = 4
        0x1D, 0x00, 0x00, // 最終ブロック、圧縮、サイズ 3
        0x46, 0x00, 0x00, // 圧縮リテラル、4 ストリーム、リテラル数 4
    ];
    assert_eq!(
        decoder::decode(&input),
        Err(Error::BadLiteralsSection),
        "4 ストリームの最小リテラル数を下回る入力は拒否するはず"
    );
}

fn build_tiny_compressed_blocks_frame(num_blocks: usize) -> Vec<u8> {
    let payload: [u8; 11] = [
        0x20, b'a', b'b', b'c', b'd', 0x01, 0x54, 0x04, 0x00, 0x01, 0x01,
    ];
    let mut frame = Vec::with_capacity(6 + num_blocks * 14);
    frame.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    frame.push(0x00);
    frame.push(0x38);
    for i in 0..num_blocks {
        let is_last = u32::from(i + 1 == num_blocks);
        let header = ((payload.len() as u32) << 3) | (2 << 1) | is_last;
        frame.push((header & 0xFF) as u8);
        frame.push(((header >> 8) & 0xFF) as u8);
        frame.push(((header >> 16) & 0xFF) as u8);
        frame.extend_from_slice(&payload);
    }
    frame
}

#[test]
fn decodes_many_tiny_compressed_blocks_without_quadratic_zeroing() {
    let num_blocks = 10_000;
    let frame = build_tiny_compressed_blocks_frame(num_blocks);
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    decoder
        .decompress(&frame, &mut output, num_blocks * 8)
        .expect("大量の小圧縮ブロックを復号できるはず");
    assert_eq!(output.len(), num_blocks * 8);
    assert_eq!(&output[..8], b"abcddddd");
    assert_eq!(&output[output.len() - 8..], b"abcddddd");
}

#[test]
fn clamps_reservation_to_small_max_output_size() {
    let frame = build_tiny_compressed_blocks_frame(8);
    let mut decoder = Decoder::new();
    let mut output = Vec::new();
    decoder
        .decompress(&frame, &mut output, 64)
        .expect("上限内の小ブロック列を復号できるはず");
    assert_eq!(output.len(), 64);
    assert!(
        output.capacity() <= 256,
        "小さい上限で 128 KiB を確保しないはず (capacity = {})",
        output.capacity()
    );
}

#[test]
fn handles_two_byte_zero_sequence_count_without_underflow() {
    let mut ok_frame = Vec::new();
    ok_frame.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    ok_frame.push(0x00);
    ok_frame.push(0x00);
    let ok_payload: [u8; 7] = [0x20, b'a', b'b', b'c', b'd', 0x80, 0x00];
    let ok_header = ((ok_payload.len() as u32) << 3) | (2 << 1) | 1;
    ok_frame.extend_from_slice(&ok_header.to_le_bytes()[..3]);
    ok_frame.extend_from_slice(&ok_payload);
    assert_eq!(
        decoder::decode(&ok_frame).expect("2 バイト表現の 0 シーケンスを復号できるはず"),
        b"abcd"
    );

    let mut bad_frame = Vec::new();
    bad_frame.extend_from_slice(&0xFD2F_B528u32.to_le_bytes());
    bad_frame.push(0x00);
    bad_frame.push(0x00);
    let bad_payload: [u8; 10] = [0x20, b'a', b'b', b'c', b'd', 0x80, 0x00, 0x54, 0x00, 0x01];
    let bad_header = ((bad_payload.len() as u32) << 3) | (2 << 1) | 1;
    bad_frame.extend_from_slice(&bad_header.to_le_bytes()[..3]);
    bad_frame.extend_from_slice(&bad_payload);
    let mut decoder = Decoder::new();
    let mut output = b"keep".to_vec();
    assert_eq!(
        decoder.decompress(&bad_frame, &mut output, usize::MAX),
        Err(Error::BadSequencesSection)
    );
    assert_eq!(output, b"keep");
}
