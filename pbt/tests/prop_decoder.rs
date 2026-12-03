//! decoder モジュールの PBT。
//!
//! 検証する性質:
//!
//! 1. **skippable フレーム挿入の不変性**: 有効なフレーム列の前後に
//!    任意の skippable フレームを挿入しても復号結果は変わらない
//!    (RFC 8878 Section 3.1.2: デコーダは skippable フレームを読み飛ばす)。
//! 2. **切り詰めプレフィックス性**: 有効な入力の前方部分列を復号した結果は、
//!    全体を復号した結果の前置か、エラーのどちらかである
//!    (フレームは独立して復号できるため)。
//!
//! 任意入力に対するパニック耐性は fuzzing の役割なのでここでは検証しない。

use std::cell::Cell;
use std::fs;

use shiguredo_zstd::decoder;
use shiguredo_zstd::error::Error;

/// ../tests/fixtures/<name> の内容を読み込む (pbt クレートから見た相対位置)
fn fixture(name: &str) -> Vec<u8> {
    let path = format!("{}/../tests/fixtures/{}", env!("CARGO_MANIFEST_DIR"), name);
    fs::read(&path).unwrap_or_else(|e| panic!("フィクスチャ {name} の読み込みに失敗: {e}"))
}

/// テスト対象の有効入力 (複数フレーム連結も含む)
const BASE_INPUTS: [&str; 5] = [
    "hello_l3.zst",
    "lorem_l3.zst",
    "lorem_stream_l3.zst",
    "multi_hello.zst",
    "repeat_l3.zst",
];

#[test]
fn skippable_frame_insertion_preserves_output() -> noprop::TestResult {
    let seed = noprop::seed_from_env_or_time("ZSTD_RS_PBT_SEED")?;
    // 挿入位置 (前 / 後) とマジックナンバー変種の到達確認用
    let insertions = Cell::new(0usize);
    let magics = Cell::new(0usize);

    let bases: Vec<Vec<u8>> = BASE_INPUTS.iter().map(|name| fixture(name)).collect();
    let expected: Vec<Vec<u8>> = bases
        .iter()
        .map(|input| decoder::decode(input).expect("ベース入力は復号できるはず"))
        .collect();

    let mut runner = noprop::Runner::new(seed);
    runner.run(128, |ctx| {
        let index = noprop::sample_usize_in(ctx, 0..bases.len());
        let base = &bases[index];
        let expected = &expected[index];

        // 挿入位置: 0 = 先頭, 1 = 末尾
        let position = noprop::sample_weighted_index(ctx, &[1, 1]);
        // skippable フレームの数とマジックナンバー変種
        let count = noprop::sample_usize_in(ctx, 1..=3);
        let mut skips = Vec::new();
        for _ in 0..count {
            let magic = noprop::sample_u64_in(ctx, 0x184D2A50..=0x184D2A5F) as u32;
            let payload_len = noprop::sample_usize_in(ctx, 0..=256);
            let payload = noprop::sample_bytes_vec(ctx, payload_len);
            skips.extend_from_slice(&magic.to_le_bytes());
            skips.extend_from_slice(&(payload_len as u32).to_le_bytes());
            skips.extend_from_slice(&payload);
            magics.set(magics.get() + 1);
        }
        let mut input = Vec::new();
        if position == 0 {
            input.extend_from_slice(&skips);
            input.extend_from_slice(base);
        } else {
            input.extend_from_slice(base);
            input.extend_from_slice(&skips);
        }
        insertions.set(insertions.get() + 1);

        let decoded = decoder::decode(&input).expect("skippable 挿入後も復号できるはず");
        assert_eq!(
            decoded, *expected,
            "skippable フレーム挿入で復号結果が変わった"
        );
        Ok(())
    })?;

    assert!(
        insertions.get() > 0,
        "skippable フレーム挿入が 1 件も実行されなかった\n{runner}"
    );
    assert!(
        magics.get() >= insertions.get(),
        "マジックナンバー変種の生成が挿入より少ない (異常)\n{runner}"
    );
    Ok(())
}

#[test]
fn truncated_input_decodes_as_prefix_or_error() -> noprop::TestResult {
    let seed = noprop::seed_from_env_or_time("ZSTD_RS_PBT_SEED_TRUNC")?;
    let ok_count = Cell::new(0usize);
    let err_count = Cell::new(0usize);

    let bases: Vec<Vec<u8>> = BASE_INPUTS.iter().map(|name| fixture(name)).collect();
    let full_outputs: Vec<Vec<u8>> = bases
        .iter()
        .map(|input| decoder::decode(input).expect("ベース入力は復号できるはず"))
        .collect();

    let mut runner = noprop::Runner::new(seed);
    runner.run(256, |ctx| {
        let index = noprop::sample_usize_in(ctx, 0..bases.len());
        let base = &bases[index];
        let full = &full_outputs[index];

        // 切り詰め位置: 端点 (0 と全体長) を意味的な境界として高確率で含める
        let cut = noprop::sample_with_boundaries(
            ctx,
            &[0usize, base.len()],
            noprop::Ratio::one_nth(4),
            |ctx| noprop::sample_usize_in(ctx, 0..=base.len()),
        );

        let result = decoder::decode(&base[..cut]);
        match result {
            Ok(decoded) => {
                // 前置性: 切り詰めた入力の復号結果は全体の復号結果の前置
                assert!(
                    full.len() >= decoded.len() && full[..decoded.len()] == decoded[..],
                    "切り詰め入力の復号結果が全体の前置になっていない (cut={cut})"
                );
                ok_count.set(ok_count.get() + 1);
            }
            Err(_) => {
                err_count.set(err_count.get() + 1);
            }
        }
        Ok(())
    })?;

    // 両分岐に十分到達すること (フレーム境界で切れた場合は成功する)
    assert!(
        ok_count.get() > 0,
        "完全入力 (cut=len) のケースが 1 件も通らなかった\n{runner}"
    );
    assert!(
        err_count.get() > 0,
        "切り詰めエラーのケースが 1 件も通らなかった\n{runner}"
    );
    Ok(())
}

#[test]
fn bounded_decompress_respects_exact_output_size() -> noprop::TestResult {
    // エンコーダの出力に対して、展開サイズぴったりの上限なら成功し、
    // 1 バイトでも狭いとエラーになって output が変わらないことを確認する。
    // 追記後の長さが上限を超えないこと (上限チェックが機能している証拠) も見る。
    let seed = noprop::seed_from_env_or_time("ZSTD_RS_PBT_SEED_BOUNDED")?;
    let ok_count = Cell::new(0usize);
    let cap_count = Cell::new(0usize);

    let mut runner = noprop::Runner::new(seed);
    runner.run(64, |ctx| {
        // 入力は反復・乱数・混合のいずれか (エンコーダをフレームの生成に使う)
        let len = noprop::sample_usize_in(ctx, 0..=48 * 1024);
        let kind = noprop::sample_weighted_index(ctx, &[1, 1, 1]);
        let data: Vec<u8> = match kind {
            0 => noprop::sample_bytes_vec(ctx, len),
            1 => {
                let byte = noprop::sample_u8(ctx);
                vec![byte; len]
            }
            _ => {
                let unit_len = noprop::sample_usize_in(ctx, 1..=32);
                let unit = noprop::sample_bytes_vec(ctx, unit_len);
                unit.repeat(len.div_ceil(unit_len))
                    .into_iter()
                    .take(len)
                    .collect()
            }
        };

        let compressed = shiguredo_zstd::encoder::encode(&data).expect("圧縮できるはず");
        let mut decoder = shiguredo_zstd::decoder::Decoder::new();

        // 上限ぴったりなら成功する
        let mut output: Vec<u8> = Vec::new();
        decoder
            .decompress(&compressed, &mut output, data.len())
            .expect("上限ぴったりのケースは成功するはず");
        assert_eq!(output, data, "展開結果が入力データと一致するはず");
        ok_count.set(ok_count.get() + 1);

        // 1 バイトでも狭いとエラーになり output は空のまま
        if data.is_empty() {
            return Ok(());
        }
        let mut output: Vec<u8> = Vec::new();
        assert_eq!(
            decoder.decompress(&compressed, &mut output, data.len() - 1),
            Err(Error::OutputTooLarge),
            "上限未満のケースはエラーになるはず"
        );
        assert!(
            output.is_empty(),
            "エラー時の output は呼び出し前の状態に戻るはず"
        );
        cap_count.set(cap_count.get() + 1);
        Ok(())
    })?;

    assert!(ok_count.get() > 0, "成功ケースが 1 件もなかった\n{runner}");
    assert!(
        cap_count.get() > 0,
        "上限エラーのケースが 1 件もなかった\n{runner}"
    );
    Ok(())
}
