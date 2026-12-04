//! zstd-rs の圧縮結果を `libzstd` で復号できることを確認する。
//!
//! zstd-rs 同士の往復テストだけでは、エンコーダーとデコーダーが同じ誤りを
//! 共有している場合に検出できない。ここでは Rust の `zstd`
//! クレートを経由して、`zstd-sys` が同梱する Zstandard の公式 C 実装
//! (`libzstd`) で復号する。`libzstd` のバージョンは `Cargo.lock` の
//! `zstd-sys` エントリーで確認できる。
//! 逆に、`zstd` CLI で生成したフレームを zstd-rs が復号できることは
//! `tests/test_decoder.rs` で確認する。

use std::fs;
use std::path::{Path, PathBuf};

use shiguredo_zstd::{decoder, encoder};

/// `zstd` クレートを経由して `libzstd` で復号する。
///
/// `capacity` は展開後のサイズの上限である。Frame_Content_Size を持たない
/// フレームもあるため、呼び出し側が展開後のサイズを渡す。
fn decode_with_libzstd(compressed: &[u8], capacity: usize) -> Vec<u8> {
    zstd::bulk::decompress(compressed, capacity).expect("libzstd が復号できるはず")
}

/// 決定的な乱数で、圧縮が効きにくいデータを作る。
fn incompressible(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| {
            // xorshift64
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 33) as u8
        })
        .collect()
}

/// zstd-rs で圧縮したデータが、`libzstd` で復号すると元に戻ることを確認する。
fn assert_libzstd_round_trip(data: &[u8], label: &str) {
    let compressed = encoder::encode(data).expect("圧縮できるはず");
    let decoded = decode_with_libzstd(&compressed, data.len().max(1));
    assert_eq!(
        decoded, data,
        "libzstd の復号結果が元データと一致しない ({label})"
    );
    println!(
        "libzstd で復号できることを確認 ({label}): {} バイト -> {} バイト",
        data.len(),
        compressed.len()
    );
}

#[test]
fn libzstd_decodes_frames_of_various_shapes() {
    // 空・極小・短い反復・長いラン・圧縮が効きにくいデータ・複数ブロックを
    // 一通り通す。ブロック種別 (raw / RLE / 圧縮) とリテラル種別の分岐が
    // すべて libzstd で復号できることを確認する。
    assert_libzstd_round_trip(b"", "空");
    assert_libzstd_round_trip(b"a", "1 バイト");
    assert_libzstd_round_trip(b"hello", "短い文字列");
    assert_libzstd_round_trip(b"abcabcabcabcXYZabcabcabc", "短い反復");
    assert_libzstd_round_trip(&vec![b'A'; 200_000], "単一バイトのラン");
    assert_libzstd_round_trip(
        &b"The quick brown fox jumps over the lazy dog. ".repeat(7000),
        "長い反復",
    );
    assert_libzstd_round_trip(&incompressible(8192, 987_654_321), "圧縮が効きにくい 8 KiB");
    assert_libzstd_round_trip(&incompressible(300_000, 42), "圧縮が効きにくい 300 KiB");

    // ブロック境界 (128 KB) をまたぐ複数ブロックのデータ
    let mut mixed = b"Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(3000);
    mixed.extend_from_slice(&incompressible(70_000, 7));
    mixed.extend_from_slice(&b"Lorem ipsum dolor sit amet. ".repeat(3000));
    assert_libzstd_round_trip(&mixed, "複数ブロックの混合データ");

    // ウィンドウの上限 (2 MiB) を超える入力で、遠い位置の一致を扱えること
    let mut large = b"0123456789abcdef".repeat(200_000);
    large.extend_from_slice(&incompressible(600_000, 11));
    large.extend_from_slice(&b"0123456789abcdef".repeat(100_000));
    assert_libzstd_round_trip(&large, "2 MiB を超える入力");
}

#[test]
fn libzstd_decodes_frames_without_content_size_and_checksum() {
    // Frame_Content_Size と Content_Checksum を書かないフレームも、
    // libzstd で復号できること。`append_frame` が作る形と同じである。
    let data = b"hello hello hello world world world";
    let options = encoder::EncoderOptions {
        write_content_size: false,
        write_checksum: false,
    };
    let compressed = encoder::encode_with_options(data, options).expect("圧縮できるはず");
    let decoded = decode_with_libzstd(&compressed, data.len());
    assert_eq!(decoded, data, "任意要素を持たないフレームを復号できない");
    println!("libzstd で復号できることを確認 (FCS とチェックサム無し)");

    // 既存の Vec へ追記する形でも同じフレームになる
    let mut output = Vec::new();
    encoder::append_frame(data, &mut output).expect("追記できるはず");
    assert_eq!(
        output, compressed,
        "append_frame の出力が encode_with_options と違う"
    );
}

#[test]
fn libzstd_decodes_dictionary_frames() {
    // 生の内容辞書を使った圧縮結果を、libzstd が同じ辞書で復号できること
    let dictionary = b"the quick brown fox jumps over the lazy dog";
    let data = b"the quick brown fox jumps over the lazy dog! the quick brown fox";
    let compressed =
        encoder::encode_using_dictionary(data, dictionary).expect("辞書ありで圧縮できるはず");

    let mut decompressor =
        zstd::bulk::Decompressor::with_dictionary(dictionary).expect("辞書を用意できるはず");
    let decoded = decompressor
        .decompress(&compressed, data.len())
        .expect("libzstd が辞書ありで復号できるはず");
    assert_eq!(decoded, data, "辞書ありの復号結果が元データと一致しない");

    // zstd-rs 自身でも復号できること (往復の確認)
    let own = decoder::decode_using_dictionary(&compressed, dictionary).expect("復号できるはず");
    assert_eq!(own, data, "zstd-rs 自身の復号結果が元データと一致しない");
    println!("libzstd で復号できることを確認 (生の内容辞書)");
}

#[test]
fn libzstd_decodes_frames_with_trained_dictionary() {
    // zstd --train が作る整形済み辞書 (エントロピー表とリピートオフセットを持つ)
    // と同じ形式の辞書を使った圧縮結果を、libzstd が復号できること。
    let samples: Vec<Vec<u8>> = (0..64u64)
        .map(|index| {
            let mut sample = format!("user{index}: ").into_bytes();
            sample.extend_from_slice(&incompressible(64, index + 1));
            sample.extend_from_slice(b" status=ok path=/api/v1/items\n");
            sample
        })
        .collect();
    let dictionary = zstd::dict::from_samples(&samples, 4096).expect("辞書を作れるはず");

    // 辞書の内容をそのまま含む入力を圧縮する
    let mut data = Vec::new();
    data.extend_from_slice(&samples[0]);
    data.extend_from_slice(&samples[1]);
    data.extend_from_slice(&samples[2]);

    let compressed =
        encoder::encode_using_dictionary(&data, &dictionary).expect("辞書ありで圧縮できるはず");
    let mut decompressor =
        zstd::bulk::Decompressor::with_dictionary(&dictionary).expect("辞書を用意できるはず");
    let decoded = decompressor
        .decompress(&compressed, data.len())
        .expect("libzstd が整形済み辞書で復号できるはず");
    assert_eq!(
        decoded, data,
        "整形済み辞書の復号結果が元データと一致しない"
    );
    println!(
        "libzstd で復号できることを確認 (整形済み辞書 {} バイト)",
        dictionary.len()
    );
}

/// Silesia コーパスの場所を返す。用意されていなければ `None`。
///
/// コーパスはリポジトリに含めない。`ZSTD_INTEROP_CORPUS` で場所を指定でき、
/// 指定が無ければワークスペース直下の `target/zstd-interop-corpus` を探す。
fn corpus_dir() -> Option<PathBuf> {
    let dir = match std::env::var_os("ZSTD_INTEROP_CORPUS") {
        Some(path) => PathBuf::from(path),
        None => Path::new(env!("CARGO_MANIFEST_DIR")).join("target/zstd-interop-corpus"),
    };
    if dir.is_dir() { Some(dir) } else { None }
}

#[test]
fn libzstd_decodes_silesia_frames() {
    // 実データでの相互運用を確認する。コーパスはリポジトリに含めないため、
    // 用意されている場合だけ実行する (CI では取得してから実行する)。
    let Some(dir) = corpus_dir() else {
        println!("Silesia コーパスが無いため、実データの確認は省略する");
        return;
    };

    // wasm-bench と同じ 6 ファイルと切り出し位置を使う
    let files = [
        ("dickens", None),
        ("xml", None),
        ("ooffice", None),
        ("nci", Some(8 * 1024 * 1024)),
        ("mozilla", Some(8 * 1024 * 1024)),
        ("samba", Some(8 * 1024 * 1024)),
    ];
    for (name, limit) in files {
        let path = dir.join(name);
        assert!(
            path.is_file(),
            "コーパスのファイルが無い: {}",
            path.display()
        );
        let mut data = fs::read(&path).expect("コーパスを読めるはず");
        if let Some(limit) = limit {
            data.truncate(limit);
        }
        assert_libzstd_round_trip(&data, name);
    }
}

/// 4 ストリームの Huffman リテラルで、各ストリームの末尾に長い符号が並ぶ
/// フレームを `libzstd` で作り、zstd-rs で復号できることを確認する。
///
/// 4 ストリームの高速経路は、各ストリームの残りが 64 ビット以上ある間、
/// 数シンボルずつ固定長でまとめて書き込む。末尾のシンボルがすべて長い符号だと、
/// 残りのシンボル数が少ないまま高速経路が続く。そのときに書き込みが
/// 隣のストリームの領域にはみ出さないことを確かめる。
#[test]
fn decodes_huffman_streams_ending_with_long_codes() {
    for stream_len in 1000..1006 {
        for tail in 5..10 {
            let mut data = Vec::new();
            let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ (stream_len * 16 + tail) as u64;
            let mut rare = 0x80u8;
            for _ in 0..4 {
                for _ in 0..stream_len - tail {
                    state ^= state << 13;
                    state ^= state >> 7;
                    state ^= state << 17;
                    // 32 種類の頻出シンボルは短い符号になる。
                    // 種類を多くして、マッチが見つからないようにする
                    data.push(b'@' + (state >> 59) as u8);
                }
                // 1 回だけ現れるシンボルは最長に近い符号になる
                for _ in 0..tail {
                    data.push(rare);
                    rare += 1;
                }
            }
            for level in [1, 3] {
                let compressed =
                    zstd::bulk::compress(&data, level).expect("libzstd が圧縮できるはず");
                let decoded = decoder::decode(&compressed).expect("復号できるはず");
                assert!(
                    decoded == data,
                    "stream_len {stream_len} tail {tail} level {level} で復号結果が一致しない"
                );
            }
        }
    }
}
