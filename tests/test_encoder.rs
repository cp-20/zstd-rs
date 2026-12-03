//! encoder モジュールの単体テスト。
//!
//! ラウンドトリップ (encode → decode で元データに戻る) と、
//! 出力が Zstandard フレームとして妥当なことを確認する。
//! libzstd との相互運用は tests/interop.rs で確認する。

use shiguredo_zstd::{decoder, encoder};

/// ラウンドトリップを確認する
fn assert_round_trip(data: &[u8]) {
    let compressed = encoder::encode(data).expect("圧縮できるはず");
    // 出力は Zstandard フレームであること
    assert_eq!(
        &compressed[..4],
        &0xFD2FB528u32.to_le_bytes(),
        "マジックナンバーが正しい"
    );
    let decoded = decoder::decode(&compressed).expect("復号できるはず");
    assert_eq!(decoded, data, "ラウンドトリップで元データに戻らない");
}

#[test]
fn round_trips_empty_input() {
    assert_round_trip(b"");
}

#[test]
fn round_trips_tiny_inputs() {
    for data in [b"a".as_slice(), b"ab", b"abc", b"hello"] {
        assert_round_trip(data);
    }
}

#[test]
fn round_trips_short_repetition() {
    assert_round_trip(b"abcabcabcabc");
    assert_round_trip(b"abcabcabcXYZabcabcabc");
}

#[test]
fn round_trips_text() {
    let lorem = b"Lorem ipsum dolor sit amet, consectetur. ".repeat(300);
    assert_round_trip(&lorem);
}

#[test]
fn round_trips_single_byte_runs() {
    // RLE ブロックの経路
    assert_round_trip(&vec![b'A'; 200000]);
}

#[test]
fn round_trips_repetitive_pattern() {
    // 複数ブロック + リピートオフセットの経路
    let patterned = b"The quick brown fox jumps over the lazy dog. ".repeat(7000);
    assert_eq!(patterned.len(), 315000);
    assert_round_trip(&patterned);
}

#[test]
fn round_trips_incompressible_data() {
    // 圧縮不可能データは raw ブロックにフォールバックする
    let mut state = 987654321u64;
    let data: Vec<u8> = (0..8192)
        .map(|_| {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (state >> 33) as u8
        })
        .collect();
    let compressed = encoder::encode(&data).expect("圧縮できるはず");
    // raw ブロックなのでヘッダぶんだけ膨らむ
    assert!(
        compressed.len() <= data.len() + 32,
        "圧縮不可能データの肥大化は小幅に留まる"
    );
    assert_round_trip(&data);
}

#[test]
fn round_trips_mixed_data() {
    // テキスト + 乱数 + 反復の混合 (複数ブロック)
    let lorem = b"Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(3000);
    let mut state = 42u64;
    let mut random_part = Vec::with_capacity(70000);
    for _ in 0..70000 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        random_part.push((state >> 33) as u8);
    }
    let mut data = Vec::new();
    data.extend_from_slice(&lorem);
    data.extend_from_slice(&random_part);
    data.extend_from_slice(&lorem[..40000]);
    assert!(
        data.len() > 2 * 128 * 1024,
        "複数ブロックになるデータであること"
    );
    assert_round_trip(&data);
}

#[test]
fn encodes_without_content_size_and_checksum() {
    // オプションで FCS とチェックサムを省いたフレームも復号できる
    // (RFC 8878 で任意とされている要素を持たない構成)
    let options = encoder::EncoderOptions {
        write_content_size: false,
        write_checksum: false,
    };
    let compressed = encoder::encode_with_options(b"hello hello", options).expect("圧縮できるはず");
    // Frame_Header_Descriptor: FCS 無し + チェックサム無し + Single_Segment 無し
    assert_eq!(compressed[4], 0x00);
    let decoded = decoder::decode(&compressed).expect("復号できるはず");
    assert_eq!(decoded, b"hello hello");
    // FCS を書いた場合との整合も確認する
    let with_options =
        encoder::encode_with_options(b"hello hello", encoder::EncoderOptions::default())
            .expect("圧縮できるはず");
    assert_eq!(
        decoder::decode(&with_options).expect("復号できるはず"),
        b"hello hello"
    );
}

#[test]
fn round_trips_binary_with_long_matches() {
    // 約 512KB 先を参照するマッチを含むデータ (ウィンドウ上限内)
    let part = b"The quick brown fox jumps over the lazy dog. ".repeat(16);
    let mut state = 7u64;
    let mut random_part = Vec::with_capacity(512 * 1024);
    for _ in 0..512 * 1024 {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        random_part.push((state >> 33) as u8);
    }
    let mut data = Vec::new();
    data.extend_from_slice(&part);
    data.extend_from_slice(&random_part);
    data.extend_from_slice(&part);
    assert_round_trip(&data);
}

#[test]
fn append_frame_uses_the_parquet_page_shape() {
    // Parquet のページ本体は、内容サイズもチェックサムも辞書も持たない
    // 1 フレームである。既存の出力の後ろへ追記する。
    let mut output = b"keep".to_vec();
    encoder::append_frame(b"hello hello hello", &mut output).expect("圧縮できるはず");
    assert_eq!(&output[..4], b"keep");
    let frame = &output[4..];
    assert_eq!(
        &frame[..4],
        &0xFD2FB528u32.to_le_bytes(),
        "マジックナンバーが正しい"
    );
    // Frame_Header_Descriptor の FCS / チェックサム / Dictionary_ID は 0
    assert_eq!(frame[4], 0, "任意ヘッダを書かない");
    let decoded = decoder::decode(frame).expect("復号できるはず");
    assert_eq!(decoded, b"hello hello hello");
}

#[test]
fn append_frame_of_empty_input_decodes_to_empty() {
    let mut output = Vec::new();
    encoder::append_frame(b"", &mut output).expect("空入力もフレームになる");
    assert_eq!(decoder::decode(&output).expect("復号できるはず"), b"");
}

#[test]
fn append_frame_stores_incompressible_bytes_with_headers_only() {
    // 4 バイトの繰り返しが無い列はマッチせず、raw ブロックになる。
    // 増えるのはフレームヘッダ 6 バイトとブロックヘッダ 3 バイトだけである
    let input: Vec<u8> = (0..64u8)
        .map(|i| i.wrapping_mul(37).wrapping_add(11))
        .collect();
    let mut output = Vec::new();
    encoder::append_frame(&input, &mut output).expect("圧縮できるはず");
    assert_eq!(output.len(), input.len() + 9);
    assert_eq!(decoder::decode(&output).expect("復号できるはず"), input);
}

#[test]
fn append_frame_round_trips_multiple_blocks_without_checksum() {
    // 128 KB を超えると複数ブロックになる。チェックサム無しでも戻る
    let data = b"parquet page ".repeat(20_000);
    let mut output = Vec::new();
    encoder::append_frame(&data, &mut output).expect("圧縮できるはず");
    assert!(output.len() > 9, "複数ブロックのフレームである");
    assert_eq!(output[4], 0, "任意ヘッダを書かない");
    let mut decoder = decoder::Decoder::new();
    decoder.set_max_window_size(decoder::RECOMMENDED_MAX_WINDOW_SIZE);
    let mut decoded = Vec::new();
    decoder
        .decompress(&output, &mut decoded, usize::MAX)
        .expect("推奨ウィンドウ上限で復号できるはず");
    assert_eq!(decoded, data);
}

#[test]
fn round_trips_with_dictionary_and_uses_dictionary_matches() {
    // 辞書と同じ内容で始まる入力を、辞書を参照するマッチで圧縮できることを確認する
    let mut state = 123456789u64;
    let mut random_bytes = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    };
    let dictionary = random_bytes(64 * 1024);
    let mut data = dictionary.clone();
    data.extend_from_slice(&random_bytes(32 * 1024));

    let without_dictionary = encoder::encode(&data).expect("辞書なしで圧縮できるはず");
    let with_dictionary =
        encoder::encode_using_dictionary(&data, &dictionary).expect("辞書ありで圧縮できるはず");
    assert!(
        with_dictionary.len() < without_dictionary.len(),
        "辞書を参照するマッチで圧縮後のサイズが小さくならない"
    );

    let decoded = decoder::decode_using_dictionary(&with_dictionary, &dictionary)
        .expect("辞書ありで復号できるはず");
    assert_eq!(
        decoded, data,
        "辞書ありのラウンドトリップで元データに戻らない"
    );
}

#[test]
fn round_trips_with_dictionary_across_multiple_blocks() {
    // 128 KB を超えると複数ブロックになる。辞書への距離はフレーム先頭基準で
    // 数えるため、ブロック先頭がフレーム先頭でない場合は距離がずれる。
    // 2 ブロック目と 3 ブロック目に辞書の断片を置き、距離が正しいことを確かめる。
    let mut state = 987654321u64;
    let mut random_bytes = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    };
    let dictionary = random_bytes(16 * 1024);
    // ブロックの境界 (128 KB) を越えた位置に、辞書の先頭・中央・末尾を置く
    let mut data = vec![0x5Au8; 300_000];
    for (position, start) in [
        (150_000usize, 0usize),
        (200_000, 8 * 1024),
        (280_000, 16 * 1024 - 64),
    ] {
        data[position..position + 64].copy_from_slice(&dictionary[start..start + 64]);
    }

    let compressed =
        encoder::encode_using_dictionary(&data, &dictionary).expect("辞書ありで圧縮できるはず");
    let decoded = decoder::decode_using_dictionary(&compressed, &dictionary)
        .expect("辞書ありで復号できるはず");
    assert_eq!(
        decoded, data,
        "複数ブロックの辞書ありラウンドトリップで元データに戻らない"
    );
}

#[test]
fn round_trips_with_dictionary_match_ending_at_dictionary_end() {
    // 辞書の末尾ちょうどで終わる一致は、デコーダが辞書を使い切った直後で
    // 止まる。ブロック先頭がフレーム先頭でない位置でも距離と一致長が正しいこと。
    let mut state = 24680u64;
    let mut random_bytes = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    };
    let dictionary = random_bytes(8 * 1024);
    let mut data = vec![0x33u8; 200_000];
    // 辞書の末尾 64 バイトとちょうど一致させる (2 ブロック目の途中)
    data[150_000..150_064].copy_from_slice(&dictionary[8 * 1024 - 64..]);

    let compressed =
        encoder::encode_using_dictionary(&data, &dictionary).expect("辞書ありで圧縮できるはず");
    let decoded = decoder::decode_using_dictionary(&compressed, &dictionary)
        .expect("辞書ありで復号できるはず");
    assert_eq!(
        decoded, data,
        "辞書末尾で終わる一致のラウンドトリップで元データに戻らない"
    );
}

#[test]
fn round_trips_with_dictionary_when_dictionary_leaves_the_window() {
    // RFC 8878 Section 5: 展開量が Window_Size を超えると辞書は参照できない。
    // 窓の外に出た後のブロックに辞書と同じ断片を置いても、辞書外を指す
    // 参照を出さずに往復できること。
    let mut state = 13579u64;
    let mut random_bytes = |len: usize| -> Vec<u8> {
        (0..len)
            .map(|_| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                (state >> 33) as u8
            })
            .collect()
    };
    let dictionary = random_bytes(16 * 1024);
    // 入力が 2 MiB を超えるため、ウィンドウは上限の 2 MiB (MAX_WINDOW_LOG = 21) になる。
    // 辞書が有効なのはフレーム先頭から 2 MiB までで、その後のブロックでは
    // 参照できない。
    let mut data = vec![0x42u8; 3 * 1024 * 1024 + 4096];
    for position in [1_000_000usize, 2_200_000, 3_000_000] {
        data[position..position + 64].copy_from_slice(&dictionary[..64]);
    }

    let compressed =
        encoder::encode_using_dictionary(&data, &dictionary).expect("辞書ありで圧縮できるはず");
    let decoded = decoder::decode_using_dictionary(&compressed, &dictionary)
        .expect("辞書ありで復号できるはず");
    assert_eq!(
        decoded, data,
        "辞書が窓から外れた後のラウンドトリップで元データに戻らない"
    );
}

#[test]
fn rejects_invalid_huffman_parameters() {
    // 表せない深さの上限では None を返す (無限ループしない)
    let mut counts = [0u32; 256];
    counts[..3].fill(1);
    assert!(
        encoder::build_huffman_table(&counts, 1).is_none(),
        "シンボル数を表せない深さでは None になるはず"
    );
    assert!(
        encoder::build_huffman_table(&counts, 12).is_none(),
        "上限外の深さでは None になるはず"
    );
    // 空の重み列と範囲外の重みでは None を返す
    assert!(
        encoder::build_fse_weight_description(&[]).is_none(),
        "空の重み列では None になるはず"
    );
    assert!(
        encoder::build_fse_weight_description(&[1, 1, 12]).is_none(),
        "範囲外の重みでは None になるはず"
    );
}
