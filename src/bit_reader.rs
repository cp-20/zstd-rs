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
    /// 対象データ
    data: &'a [u8],
    /// 次に読むバイトのインデックス (末尾から減少していく)
    byte_index: usize,
    /// 次に読むビット位置 (バイト内、7 から減少していく)
    bit_index: u8,
    /// 現在位置からデータ先頭までの有効ビット数
    remaining: usize,
    /// すべての有効ビットを読み切ったかどうか
    consumed_all: bool,
    /// 先頭を超えて読もうとしたかどうか (読み過ぎた分は 0 ビットとして返す)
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
        // 最上位のセットビットが終端 1 ビット
        let flag_bit = 7 - last.leading_zeros() as i8;
        if flag_bit == 0 {
            // 有効ビットは最終バイトに無いので、1 つ前のバイトの最上位ビットから始める
            if data.len() == 1 {
                return Ok(Self {
                    data,
                    byte_index: 0,
                    bit_index: 0,
                    remaining: 0,
                    consumed_all: true,
                    overflowed: false,
                });
            }
            return Ok(Self {
                data,
                byte_index: data.len() - 2,
                bit_index: 7,
                remaining: (data.len() - 1) * 8,
                consumed_all: false,
                overflowed: false,
            });
        }
        Ok(Self {
            data,
            byte_index: data.len() - 1,
            bit_index: (flag_bit - 1) as u8,
            remaining: (data.len() - 1) * 8 + flag_bit as usize,
            consumed_all: false,
            overflowed: false,
        })
    }

    /// 現在位置から最大 64 ビットを先読みし、最初のビットを最上位に揃える。
    ///
    /// 上位 `count` ビットだけが有効で、先頭を超えた部分は 0 になる。
    #[inline]
    pub(crate) fn peek_left_aligned(&self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be peeked");
        if count == 0 || self.remaining == 0 {
            return 0;
        }
        let shift = u32::from(7 - self.bit_index);
        // 現在位置までの 8 バイトを安全なスライス操作で取り出す。
        // 先頭側が不足する場合だけ 0 で埋める。
        let bits = if self.byte_index >= 7 {
            let bytes: [u8; 8] = self.data[self.byte_index - 7..=self.byte_index]
                .try_into()
                .expect("8-byte peek");
            u64::from_le_bytes(bytes) << shift
        } else {
            let len = self.byte_index + 1;
            let mut bytes = [0u8; 8];
            bytes[8 - len..].copy_from_slice(&self.data[..len]);
            u64::from_le_bytes(bytes) << shift
        };
        // 8 バイトを左に揃えると、非整列時は下位に最大 7 ビット空く。
        // そこまで要求されたときだけ 9 バイト目から補う。
        if count > 57 && count > 64 - shift && self.byte_index >= 8 {
            bits | (u64::from(self.data[self.byte_index - 8]) >> (8 - shift))
        } else {
            bits
        }
    }

    /// 現在位置から `count` ビット (最大 64) を先読みする (位置は進めない)。
    ///
    /// 最初に読むビットが返値の最上位ビットになる。
    /// データの先頭を超えた部分は 0 ビットとして返す。
    /// `count` が 64 を超える場合は debug ビルドで panic する。
    #[inline]
    pub fn peek_bits(&self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be peeked");
        if count == 0 {
            return 0;
        }
        self.peek_left_aligned(count) >> (64 - count)
    }

    /// `count` ビット消費する (先読みした分を読み飛ばす)。
    /// 先頭を超えた場合は 0 ビットとして扱い `overflowed` を立てる。
    #[inline]
    pub fn skip_bits(&mut self, count: u32) {
        let count = count as usize;
        if count == 0 {
            return;
        }
        if self.remaining == 0 {
            self.overflowed = true;
            return;
        }
        if count > self.remaining {
            self.remaining = 0;
            self.consumed_all = true;
            self.overflowed = true;
            self.byte_index = 0;
            self.bit_index = 0;
            return;
        }
        self.remaining -= count;
        if self.remaining == 0 {
            self.consumed_all = true;
            self.byte_index = 0;
            self.bit_index = 0;
            return;
        }
        let total = self.byte_index * 8 + usize::from(self.bit_index);
        let next = total - count;
        self.byte_index = next / 8;
        self.bit_index = (next % 8) as u8;
    }

    /// `count` ビット (最大 64) 読み込む (先読みして消費する)。
    ///
    /// `count` が 64 を超える場合は debug ビルドで panic する。
    #[inline]
    pub fn read_bits(&mut self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be read");
        let value = self.peek_bits(count);
        self.skip_bits(count);
        value
    }

    /// 先頭を超えて読み出した (有効ビットが足りなかった) かどうか。
    pub fn overflowed(&self) -> bool {
        self.overflowed
    }

    /// 有効ビットを使い切ったかどうか。
    ///
    /// 先頭を超えて読んだ場合も `true` になるため、過不足の判定には
    /// [`Self::overflowed`] と組み合わせる。
    pub fn fully_consumed(&self) -> bool {
        self.consumed_all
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
