//! encoder モジュールの PBT。
//!
//! 検証する性質:
//!
//! - **ラウンドトリップ**: 任意の入力 (構成を変えて生成) に対して
//!   decode(encode(x)) == x が常に成り立つ。
//! - 出力は必ず Zstandard フレームの形式で始まる。
//!
//! 入力の生成は、乱数・反復・単一バイトラン・変化を含む反復・それらの混合など、
//! マッチングとリテラルの両方が伸びる構成を意識的に含める。

use std::cell::Cell;

use shiguredo_zstd::{decoder, encoder};

#[test]
fn round_trip_preserves_arbitrary_data() -> noprop::TestResult {
    let seed = noprop::seed_from_env_or_time("ZSTD_RS_PBT_ENCODER_SEED")?;
    // 各入力構成の到達確認用
    let random_cases = Cell::new(0usize);
    let repetitive_cases = Cell::new(0usize);
    let run_cases = Cell::new(0usize);
    let changed_repeat_cases = Cell::new(0usize);
    let mixed_cases = Cell::new(0usize);
    let multi_block_cases = Cell::new(0usize);

    let mut runner = noprop::Runner::new(seed);
    runner.run(192, |ctx| {
        // フレームの開始、8 バイトのハッシュ読み出し、ブロック境界を含める。
        let len = noprop::sample_with_boundaries(
            ctx,
            &[
                0usize,
                1,
                2,
                3,
                4,
                7,
                8,
                9,
                128 * 1024 - 1,
                128 * 1024,
                128 * 1024 + 1,
                128 * 1024 + 7,
                128 * 1024 + 8,
                200 * 1024,
            ],
            noprop::Ratio::one_nth(3),
            |ctx| noprop::sample_usize_in(ctx, 0..=64 * 1024),
        );

        // 入力構成を選ぶ
        let kind = noprop::sample_weighted_index(ctx, &[2, 2, 1, 1, 2]);
        let data: Vec<u8> = match kind {
            0 => {
                // 乱数 (圧縮不可能 → raw ブロック経路)
                random_cases.set(random_cases.get() + 1);
                noprop::sample_bytes_vec(ctx, len)
            }
            1 => {
                // 反復パターン (マッチとリテラルの混合)
                repetitive_cases.set(repetitive_cases.get() + 1);
                let unit_len = noprop::sample_usize_in(ctx, 1..=64);
                let unit = noprop::sample_bytes_vec(ctx, unit_len);
                unit.repeat(len.div_ceil(unit_len))
                    .into_iter()
                    .take(len)
                    .collect()
            }
            2 => {
                // 単一バイトのラン (RLE ブロック経路)
                run_cases.set(run_cases.get() + 1);
                let byte = noprop::sample_u8(ctx);
                vec![byte; len]
            }
            3 => {
                // 同じ距離を繰り返し参照できるが、コピーごとに異なるバイトが
                // 混じる。リテラルで分断されるマッチとブロック境界を組み合わせる。
                changed_repeat_cases.set(changed_repeat_cases.get() + 1);
                let unit_len = noprop::sample_usize_in(ctx, 16..=256);
                let unit = noprop::sample_bytes_vec(ctx, unit_len);
                let mut data = unit.repeat(len.div_ceil(unit_len));
                for copy in data.chunks_exact_mut(unit_len) {
                    let changed = noprop::sample_usize_in(ctx, 0..unit_len);
                    copy[changed] ^= 1;
                }
                data.truncate(len);
                data
            }
            _ => {
                // 混合: 反復と乱数とランを連結する
                mixed_cases.set(mixed_cases.get() + 1);
                let mut data = Vec::new();
                while data.len() < len {
                    let part_kind = noprop::sample_weighted_index(ctx, &[1, 1, 1]);
                    let part_len = noprop::sample_usize_in(ctx, 0..=4096).min(len - data.len());
                    match part_kind {
                        0 => data.extend(noprop::sample_bytes_vec(ctx, part_len)),
                        1 => {
                            let byte = noprop::sample_u8(ctx);
                            data.extend(std::iter::repeat_n(byte, part_len));
                        }
                        _ => {
                            let unit_len = noprop::sample_usize_in(ctx, 1..=32);
                            let unit = noprop::sample_bytes_vec(ctx, unit_len);
                            let repeated = unit.repeat(part_len.div_ceil(unit_len));
                            data.extend(repeated.into_iter().take(part_len));
                        }
                    }
                }
                data
            }
        };
        if len > 128 * 1024 {
            multi_block_cases.set(multi_block_cases.get() + 1);
        }

        let compressed = encoder::encode(&data).expect("圧縮できるはず");
        assert_eq!(
            &compressed[..4],
            &0xFD2FB528u32.to_le_bytes(),
            "出力が Zstandard フレームで始まらない"
        );
        let decoded = decoder::decode(&compressed).expect("自デコーダで復号できるはず");
        assert_eq!(decoded, data, "ラウンドトリップで元データに戻らない");
        Ok(())
    })?;

    // 各構成に実際に到達したことを確認する (空白な成功を防ぐ)
    assert!(
        random_cases.get() > 0,
        "乱数データのケースが 1 件もなかった\n{runner}"
    );
    assert!(
        repetitive_cases.get() > 0,
        "反復パターンのケースが 1 件もなかった\n{runner}"
    );
    assert!(
        run_cases.get() > 0,
        "単一バイトランのケースが 1 件もなかった\n{runner}"
    );
    assert!(
        changed_repeat_cases.get() > 0,
        "変化を含む反復のケースが 1 件もなかった\n{runner}"
    );
    assert!(
        mixed_cases.get() > 0,
        "混合データのケースが 1 件もなかった\n{runner}"
    );
    assert!(
        multi_block_cases.get() > 0,
        "複数ブロックになるケースが 1 件もなかった\n{runner}"
    );
    Ok(())
}
