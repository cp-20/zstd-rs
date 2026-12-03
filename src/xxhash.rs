//! XXH64 の実装。
//!
//! zstd フレームの Content_Checksum は「復号済み内容に対するシード 0 の
//! XXH64 の下位 32 ビット」である (RFC 8878 Section 3.1.1)。
//! チェックサム検証と圧縮時のチェックサム生成のために最小限の実装を置く。
//!
//! XXH64 は <https://github.com/Cyan4973/xxHash> の実装を参考にしている。
//! 本実装は XXH64 のみを対象とする。

/// XXH64 を計算する (シードは 0 固定)。
pub fn xxh64(data: &[u8]) -> u64 {
    xxh64_with_seed(data, 0)
}

/// XXH64 を計算する (シード指定)。
pub fn xxh64_with_seed(data: &[u8], seed: u64) -> u64 {
    const PRIME1: u64 = 0x9E3779B185EBCA87;
    const PRIME2: u64 = 0xC2B2AE3D27D4EB4F;
    const PRIME3: u64 = 0x165667B19E3779F9;
    const PRIME4: u64 = 0x85EBCA77C2B2AE63;
    const PRIME5: u64 = 0x27D4EB2F165667C5;

    let len = data.len() as u64;
    let mut cursor = data;

    let mut hash: u64;
    if cursor.len() >= 32 {
        // 4 つのアキュムレータで 32 バイトずつ処理する
        let mut acc1 = seed.wrapping_add(PRIME1).wrapping_add(PRIME2);
        let mut acc2 = seed.wrapping_add(PRIME2);
        let mut acc3 = seed;
        let mut acc4 = seed.wrapping_sub(PRIME1);
        while cursor.len() >= 32 {
            let lanes: [u64; 4] = [
                u64::from_le_bytes(cursor[0..8].try_into().expect("at least 32 bytes remain")),
                u64::from_le_bytes(cursor[8..16].try_into().expect("at least 32 bytes remain")),
                u64::from_le_bytes(cursor[16..24].try_into().expect("at least 32 bytes remain")),
                u64::from_le_bytes(cursor[24..32].try_into().expect("at least 32 bytes remain")),
            ];
            acc1 = round(acc1, lanes[0]);
            acc2 = round(acc2, lanes[1]);
            acc3 = round(acc3, lanes[2]);
            acc4 = round(acc4, lanes[3]);
            cursor = &cursor[32..];
        }
        hash = acc1
            .rotate_left(1)
            .wrapping_add(acc2.rotate_left(7))
            .wrapping_add(acc3.rotate_left(12))
            .wrapping_add(acc4.rotate_left(18));
        for acc in [acc1, acc2, acc3, acc4] {
            hash = (hash ^ round(0, acc))
                .wrapping_mul(PRIME1)
                .wrapping_add(PRIME4);
        }
    } else {
        hash = seed.wrapping_add(PRIME5);
    }

    hash = hash.wrapping_add(len);

    // 残り 31 バイト以下のテール処理
    let tail = cursor;
    let mut index = 0;
    while tail.len() - index >= 8 {
        let lane = u64::from_le_bytes(
            tail[index..index + 8]
                .try_into()
                .expect("at least 8 bytes remain"),
        );
        hash ^= round(0, lane);
        hash = hash
            .rotate_left(27)
            .wrapping_mul(PRIME1)
            .wrapping_add(PRIME4);
        index += 8;
    }
    if tail.len() - index >= 4 {
        let lane = u32::from_le_bytes(
            tail[index..index + 4]
                .try_into()
                .expect("at least 4 bytes remain"),
        );
        hash ^= u64::from(lane).wrapping_mul(PRIME1);
        hash = hash
            .rotate_left(23)
            .wrapping_mul(PRIME2)
            .wrapping_add(PRIME3);
        index += 4;
    }
    while index < tail.len() {
        hash ^= u64::from(tail[index]).wrapping_mul(PRIME5);
        hash = hash.rotate_left(11).wrapping_mul(PRIME1);
        index += 1;
    }

    // 最終アバランチ
    hash ^= hash >> 33;
    hash = hash.wrapping_mul(PRIME2);
    hash ^= hash >> 29;
    hash = hash.wrapping_mul(PRIME3);
    hash ^= hash >> 32;
    hash
}

/// 1 レーン (8 バイト) のラウンド処理。
fn round(acc: u64, lane: u64) -> u64 {
    const PRIME1: u64 = 0x9E3779B185EBCA87;
    const PRIME2: u64 = 0xC2B2AE3D27D4EB4F;
    (acc.wrapping_add(lane.wrapping_mul(PRIME2)))
        .rotate_left(31)
        .wrapping_mul(PRIME1)
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn known_vectors() {
        // xxHash の公式テストベクタ (シード 0)
        assert_eq!(xxh64(b""), 0xEF46DB3751D8E999);
        assert_eq!(xxh64(b"a"), 0xD24EC4F1A98C6E5B);
        assert_eq!(xxh64(b"abc"), 0x44BC2CF5AD770999);
    }

    #[test]
    fn long_input_matches_reference() {
        // 0..=255 に周回ごとのずれを加えた 768 バイトの入力
        // 事前に計算した期待値と一致すること
        let mut data = Vec::new();
        for round in 0..3u32 {
            for i in 0..256u32 {
                data.push((i + round * 7) as u8);
            }
        }
        assert_eq!(xxh64(&data), 0x782E_6E10_E00B_C2C2);
    }
}
