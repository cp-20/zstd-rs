//! 後方ビットリーダの先読みを、ビット単位の参照計算と照合する。

use shiguredo_zstd::bit_reader::BackwardBitReader;

#[test]
fn backward_peek_matches_bit_by_bit_reading() -> noprop::TestResult {
    let seed = noprop::seed_from_env_or_time("ZSTD_RS_PBT_BACKWARD_PEEK_SEED")?;
    let mut runner = noprop::Runner::new(seed);
    runner.run(128, |ctx| {
        // 末尾に終端ビットを付け、64 ビットの先読みが 9 バイトにまたがる
        // 位置と、先頭に届いてゼロ埋めが必要になる位置の両方を調べる。
        let len = noprop::sample_usize_in(ctx, 8..=24);
        let mut data = noprop::sample_bytes_vec(ctx, len);
        let end_bit = noprop::sample_usize_in(ctx, 0..=7);
        let flag = 1u8 << end_bit;
        data[len - 1] = data[len - 1] & (flag - 1) | flag;
        let available = (len - 1) * 8 + end_bit;

        for remaining in [available, available.min(64), available.min(63), 55, 0] {
            let mut reader = BackwardBitReader::new(&data).expect("終端ビットがある");
            reader.skip_bits((available - remaining) as u32);
            for count in 0..=64u32 {
                let mut expected = 0;
                for index in 0..count as usize {
                    // ストリーム先頭より前のビットは 0 として数える。
                    let bit = if index < remaining {
                        let position = remaining - 1 - index;
                        (data[position / 8] >> (position % 8)) & 1
                    } else {
                        0
                    };
                    expected = (expected << 1) | u64::from(bit);
                }
                assert_eq!(
                    reader.peek_bits(count),
                    expected,
                    "残り {remaining} ビットの位置で {count} ビット先読みした値が異なる"
                );
            }
        }
        Ok(())
    })?;
    Ok(())
}
