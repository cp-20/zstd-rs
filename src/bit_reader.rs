//! ビットストリームの読み込み。
//!
//! zstd では 2 種類のビットストリームが現れる。
//!
//! - **後方読みビットストリーム**: FSE 復号・Huffman 復号・シーケンス復号で使う。
//!   エンコーダはビットを前方向き (バイト内は LSB から) に書き込むが、
//!   デコーダは末尾バイトの「終端 1 ビット」の下から順に、
//!   時系列で逆順にビットを読む (RFC 8878 Section 4.1 / 4.2.2)。
//! - **前方向きビットストリーム**: FSE テーブル記述の確率分布の読み取りに使う
//!   (RFC 8878 Section 4.1.1)。書き込まれた順に読む。
//!
//! 後方読みでは「時系列的に最初に読むビットが値の最上位ビット」になる累算を
//! 使う。FSE の state や追加ビットは RFC 上「little-endian 値」と表現されるが、
//! これはビットの格納位置 (フィールド内で LSB が低いビット位置) の話であり、
//! 後方読みの累算方向とは別の概念である。参照実装 (BIT_lookBits) も
//! 同じ累算方向で FSE・Huffman の両方を扱う。
//!
//! 後方読みは複数バイトをまとめて先読みする。

/// 後方読みビットリーダ。
///
/// ストリームの末尾バイトの最上位側にある「終端 1 ビット」を境界として、
/// その下のビットから順に読んでいく。バイト内では上位ビットから下位ビットへ、
/// バイト間では後ろから前へ進む。
pub struct BackwardBitReader<'a> {
    remaining: &'a [u8],
    container: u64,
    bits_consumed: u32,
    overflowed: bool,
}

impl<'a> BackwardBitReader<'a> {
    /// 新しいリーダを作る。
    ///
    /// 最終バイトが 0 の場合、終端 1 ビットが存在しないため不正データとして扱う
    /// (RFC 8878 Section 4.2.2)。
    pub fn new(data: &'a [u8]) -> Result<Self, crate::error::Error> {
        if data.is_empty() {
            return Err(crate::error::Error::IncompleteBitstream);
        }
        let last = data[data.len() - 1];
        if last == 0 {
            // 最終バイトが 0 は終端 1 ビットがないことを意味する
            return Err(crate::error::Error::IncompleteBitstream);
        }
        if let Some(&chunk) = data.last_chunk::<8>() {
            let mut remaining = data;
            let mut container = u64::from_le_bytes(chunk);
            let mut bits_consumed = last.leading_zeros() + 1;
            if bits_consumed == 8 && remaining.len() > 8 {
                remaining = &remaining[..remaining.len() - 1];
                if let Some(&prev) = remaining.last_chunk::<8>() {
                    container = u64::from_le_bytes(prev);
                }
                bits_consumed = 0;
            }
            Ok(Self {
                remaining,
                container,
                bits_consumed,
                overflowed: false,
            })
        } else {
            let mut buf = [0u8; 8];
            buf[..data.len()].copy_from_slice(data);
            let container = u64::from_le_bytes(buf);
            let bits_consumed = (8 - data.len()) as u32 * 8 + last.leading_zeros() + 1;
            Ok(Self {
                remaining: &[],
                container,
                bits_consumed,
                overflowed: false,
            })
        }
    }

    #[inline(always)]
    pub(crate) fn peek_fast(&self) -> u64 {
        if self.bits_consumed < 64 {
            self.container << self.bits_consumed
        } else {
            0
        }
    }

    /// 現在位置から最大 64 ビットを先読みし、最初のビットを最上位に揃える。
    ///
    /// 上位 `count` ビットだけが有効で、先頭を超えた部分は 0 になる。
    #[inline(always)]
    pub(crate) fn peek_left_aligned(&self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be peeked");
        if count == 0 || self.bits_consumed >= 64 {
            return 0;
        }
        let bits = self.container << self.bits_consumed;
        if count > 57
            && self.bits_consumed > 0
            && count > 64 - self.bits_consumed
            && self.remaining.len() > 8
        {
            bits | (u64::from(self.remaining[self.remaining.len() - 9]) >> (8 - self.bits_consumed))
        } else {
            bits
        }
    }

    /// 現在位置から `count` ビット (最大 64) を先読みする (位置は進めない)。
    ///
    /// 最初に読むビットが返値の最上位ビットになる。
    /// データの先頭を超えた部分は 0 ビットとして返す。
    /// `count` が 64 を超える場合は debug ビルドで panic する。
    #[inline(always)]
    pub fn peek_bits(&self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be peeked");
        if count == 0 {
            return 0;
        }
        self.peek_left_aligned(count) >> (64 - count)
    }

    #[inline(always)]
    pub(crate) fn raw_parts(&self) -> (&'a [u8], usize, u64, u32) {
        (
            self.remaining,
            self.remaining.len(),
            self.container,
            self.bits_consumed,
        )
    }

    #[inline(always)]
    pub(crate) fn restore_raw_parts(&mut self, len: usize, container: u64, bits_consumed: u32) {
        self.remaining = &self.remaining[..len];
        self.container = container;
        self.bits_consumed = bits_consumed;
    }

    #[inline(always)]
    pub(crate) fn skip_bits_fast(&mut self, count: u32) {
        let next = self.bits_consumed + count;
        let len = self.remaining.len();
        if len >= 16 {
            let bytes = (next >> 3) as usize;
            let new_len = len - bytes;
            self.remaining = &self.remaining[..new_len];
            let chunk: [u8; 8] = self.remaining[new_len - 8..new_len]
                .try_into()
                .expect("8 bytes");
            self.container = u64::from_le_bytes(chunk);
            self.bits_consumed = next & 7;
        } else {
            self.skip_bits_slow(count);
        }
    }

    #[inline(never)]
    fn skip_bits_slow(&mut self, count: u32) {
        self.skip_bits(count);
    }

    /// `count` ビット消費する (先読みした分を読み飛ばす)。
    /// 先頭を超えた場合は 0 ビットとして扱い `overflowed` を立てる。
    #[inline(always)]
    pub fn skip_bits(&mut self, count: u32) {
        if count == 0 {
            return;
        }
        let next = u64::from(self.bits_consumed) + u64::from(count);
        let len = self.remaining.len();
        if len > 8 {
            let bytes_u64 = next >> 3;
            let shift_bytes = len - 8;
            if bytes_u64 <= shift_bytes as u64 {
                let bytes = bytes_u64 as usize;
                if bytes > 0 {
                    let new_len = len - bytes;
                    self.remaining = &self.remaining[..new_len];
                    if let Some(&chunk) = self.remaining.last_chunk::<8>() {
                        self.container = u64::from_le_bytes(chunk);
                    }
                }
                self.bits_consumed = (next & 7) as u32;
                return;
            }
            self.remaining = &self.remaining[..8];
            if let Some(&chunk) = self.remaining.last_chunk::<8>() {
                self.container = u64::from_le_bytes(chunk);
            }
            let rem_consumed = next.saturating_sub((shift_bytes as u64) * 8);
            if rem_consumed > 64 {
                self.bits_consumed = 64;
                self.overflowed = true;
            } else {
                self.bits_consumed = rem_consumed as u32;
            }
        } else if next > 64 {
            self.bits_consumed = 64;
            self.overflowed = true;
        } else {
            self.bits_consumed = next as u32;
        }
    }

    /// `count` ビット (最大 64) 読み込む (先読みして消費する)。
    ///
    /// `count` が 64 を超える場合は debug ビルドで panic する。
    #[inline(always)]
    pub fn read_bits(&mut self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be read");
        let value = self.peek_bits(count);
        self.skip_bits(count);
        value
    }

    /// 先頭を超えて読み出した (有効ビットが足りなかった) かどうか。
    #[inline(always)]
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// 有効ビットを使い切ったかどうか。
    ///
    /// 先頭を超えて読んだ場合も `true` になるため、過不足の判定には
    /// [`Self::overflowed`] と組み合わせる。
    #[inline(always)]
    pub fn fully_consumed(&self) -> bool {
        self.remaining.len() <= 8 && self.bits_consumed == 64
    }
}

/// 前方向きビットリーダ。
///
/// FSE テーブル記述の確率分布の読み取りに使う (RFC 8878 Section 4.1.1)。
/// バイト境界から開始し、バイト内では下位ビットから上位ビットへ読む。
/// 読み出した最初のビットが最下位ビットになる (書き込み順どおりの累算)。
/// 終端パディングの概念は無く、消費ビット数がデータ長を超えた時点で不正とする。
pub struct ForwardBitReader<'a> {
    data: &'a [u8],
    /// 累積消費ビット数 (new で渡した既消費ビット数も含む)
    total_bits: u64,
    /// データ全体のビット数
    len: u64,
}

impl<'a> ForwardBitReader<'a> {
    /// 新しいリーダを作る。`bits_already_consumed` には
    /// 既に消費済みのビット数 (例: テーブル記述先頭の accuracy log の 4 ビット) を渡す。
    pub fn new(data: &'a [u8], bits_already_consumed: u32) -> Self {
        Self {
            data,
            total_bits: u64::from(bits_already_consumed),
            len: data.len() as u64 * 8,
        }
    }

    /// `count` ビット先読みする (位置は進めない)。
    /// 読み出した最初のビットが最下位ビットになる。
    /// データ末尾を超えた部分は 0 ビットとして返す
    /// (C 実装がバッファをゼロで埋める動作と整合させるため)。
    pub fn peek_bits(&self, count: u32) -> u64 {
        let mut value: u64 = 0;
        for i in 0..count {
            let bit_index = self.total_bits + u64::from(i);
            if bit_index >= self.len {
                break;
            }
            let bit = (self.data[(bit_index / 8) as usize] >> (bit_index % 8)) & 1;
            value |= u64::from(bit) << i;
        }
        value
    }

    /// `count` ビット消費する。データ末尾を超えた場合はエラー。
    pub fn skip_bits(&mut self, count: u32) -> Result<(), crate::error::Error> {
        if self.total_bits + u64::from(count) > self.len {
            return Err(crate::error::Error::BadFseTable);
        }
        self.total_bits += u64::from(count);
        Ok(())
    }

    /// 消費したバイト数 (端数ビットは 1 バイトに切り上げ)。
    pub fn consumed_bytes(&self) -> usize {
        self.total_bits.div_ceil(8) as usize
    }
}
