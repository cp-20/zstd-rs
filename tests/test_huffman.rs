//! huffman モジュールの単体テスト。
//!
//! テーブル構築の妥当性検証 (エラーパス) と、既知の重み列からの
//! 復号テーブル構築を確認する。

use shiguredo_zstd::bit_reader::BackwardBitReader;
use shiguredo_zstd::huffman;

#[test]
fn builds_table_from_rfc_example_weights() {
    // RFC 8878 Section 4.2.1.3 Table 24 の重み列
    // (最後のシンボル 5 の重みは推定で 1)
    let weights = [4u8, 3, 2, 0, 1];
    let table = huffman::build_table_from_weights(&weights).expect("テーブルを構築できるはず");
    assert_eq!(table.max_bits(), 4);
    assert_eq!(table.entries().len(), 16);
    // Table 25 の符号割り当てと一致すること (テーブル上の位置で確認)
    // 4 → 0000 (index 0), 5 → 0001 (index 1), 2 → 001 (index 2-3),
    // 1 → 01 (index 4-7), 0 → 1 (index 8-15)
    assert_eq!(table.entries()[0].symbol, 4);
    assert_eq!(table.entries()[1].symbol, 5);
    assert_eq!(table.entries()[2].symbol, 2);
    assert_eq!(table.entries()[3].symbol, 2);
    for index in 4..8 {
        assert_eq!(table.entries()[index].symbol, 1);
    }
    for index in 8..16 {
        assert_eq!(table.entries()[index].symbol, 0);
    }
    // コード長の確認
    assert_eq!(table.entries()[0].nb_bits, 4);
    assert_eq!(table.entries()[2].nb_bits, 3);
    assert_eq!(table.entries()[4].nb_bits, 2);
    assert_eq!(table.entries()[8].nb_bits, 1);
}

#[test]
fn decodes_rfc_example_stream() {
    // RFC 8878 Section 4.2.2 の例 (Table 26)。
    // ビットストリーム "00010000 00001101" は表の記述どおりなら
    // "0145" を表すはずだが、この例は同 weight の符号割り当てが
    // Table 25 と矛盾している (参照実装の挙動が正)。
    // 参照実装の割り当て (Table 25 準拠) では
    // "1"→0, "01"→1, "0001"→5, "0000"→4 となる。
    let weights = [4u8, 3, 2, 0, 1];
    let table = huffman::build_table_from_weights(&weights).expect("テーブルを構築できるはず");
    let stream = [0x10u8, 0x0D];
    let mut reader = BackwardBitReader::new(&stream).expect("リーダを作れるはず");
    let mut out = Vec::new();
    table
        .decode_stream(&mut reader, 4, &mut out)
        .expect("復号できるはず");
    assert_eq!(out, vec![0, 1, 5, 4]);
}

#[test]
fn rejects_invalid_weights() {
    // 重みが上限を超える (コード長 11 ビット制約: RFC 8878 Section 4.2.1)
    assert_eq!(
        huffman::build_table_from_weights(&[12]),
        Err(shiguredo_zstd::error::Error::BadHuffmanTable)
    );
    // 合計が 2 の冪にならない (rest が 2 の冪でない)
    // 2^(w-1) の合計 = 3 → max_bits 2 → rest = 1 → 有効。
    // 合計 = 5 → max_bits 3 → rest = 3 → 2 の冪でないため不正
    assert_eq!(
        huffman::build_table_from_weights(&[3, 1]), // 4 + 1 = 5
        Err(shiguredo_zstd::error::Error::BadHuffmanTable)
    );
    // weight 1 のシンボルが 1 個だけ (奇数) は不正
    // 合計 = 2 → max_bits 2 → rest = 2 → 最後の重み 2 → rank1 合計 1
    assert_eq!(
        huffman::build_table_from_weights(&[2]),
        Err(shiguredo_zstd::error::Error::BadHuffmanTable)
    );
    // 全重みが 0 (weight_total = 0) は不正
    assert_eq!(
        huffman::build_table_from_weights(&[0, 0]),
        Err(shiguredo_zstd::error::Error::BadHuffmanTable)
    );
    // 空の重み列は不正
    assert_eq!(
        huffman::build_table_from_weights(&[]),
        Err(shiguredo_zstd::error::Error::BadHuffmanTable)
    );
}

#[test]
fn rejects_incomplete_stream() {
    // ビットストリームが正確に消費されない場合はエラー
    let weights = [4u8, 3, 2, 0, 1];
    let table = huffman::build_table_from_weights(&weights).expect("テーブルを構築できるはず");
    // 有効な 2 シンボル分のストリーム (0 → "1"、1 → "01"、計 3 ビット)。
    // 3 シンボル目の復号で先端を超えて読むことになりエラーになる
    let stream = [0x0Du8];
    let mut reader = BackwardBitReader::new(&stream).expect("リーダを作れるはず");
    let mut out = Vec::new();
    let result = table.decode_stream(&mut reader, 3, &mut out);
    assert_eq!(
        result,
        Err(shiguredo_zstd::error::Error::IncompleteBitstream)
    );
}

#[test]
fn rejects_over_consuming_stream() {
    // シンボル数が足りない (有効ビットが余る) ストリームはエラー
    let weights = [4u8, 3, 2, 0, 1];
    let table = huffman::build_table_from_weights(&weights).expect("テーブルを構築できるはず");
    // 4 シンボル分のストリームで 3 シンボルだけ復号すると余りが出る
    let stream = [0x10u8, 0x0D];
    let mut reader = BackwardBitReader::new(&stream).expect("リーダを作れるはず");
    let mut out = Vec::new();
    let result = table.decode_stream(&mut reader, 3, &mut out);
    assert_eq!(
        result,
        Err(shiguredo_zstd::error::Error::IncompleteBitstream)
    );
}
