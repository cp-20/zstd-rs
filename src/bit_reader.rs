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
    /// 現在位置からデータ先頭までの有効ビット数。
    /// 次に読むビットはデータ全体の (remaining - 1) ビット目 (LSB 基準) である
    remaining: usize,
    /// すべての有効ビットを読み切ったかどうか
    consumed_all: bool,
    /// 先頭を超えて読もうとしたかどうか (読み過ぎた分は 0 ビットとして返す)
    overflowed: bool,
}

impl<'a> BackwardBitReader<'a> {
    /// 後方読みビットストリームを初期化する。
    ///
    /// 末尾バイトの最上位セットビット (終端フラグ) を探し、その直下から読み始める。
    /// 末尾バイトが 0 の場合は終端フラグが無いためエラーにする
    /// (RFC 8878 Section 4.1 / 4.2.2)。
    pub fn new(data: &'a [u8]) -> Result<Self, crate::error::Error> {
        let Some(&last) = data.last() else {
            return Err(crate::error::Error::IncompleteBitstream);
        };
        if last == 0 {
            return Err(crate::error::Error::IncompleteBitstream);
        }
        // 終端フラグより下の有効ビット数
        let flag_bit = 7 - last.leading_zeros() as usize;
        let remaining = (data.len() - 1) * 8 + flag_bit;
        Ok(Self {
            data,
            remaining,
            consumed_all: remaining == 0,
            overflowed: false,
        })
    }

    /// 現在位置から `count` ビット (最大 64) を、返値の最上位側に揃えて先読みする。
    ///
    /// 最初に読むビットが返値の最上位ビットになる。下位の余りビットは不定である。
    /// データの先頭を超えた部分は 0 ビットとして返す。
    #[inline(always)]
    pub(crate) fn peek_left_aligned(&self, count: u32) -> u64 {
        debug_assert!(count <= 64, "at most 64 bits can be peeked");
        // 高速経路: 未読ビットの上端に合わせた 8 バイトの窓には
        // 57 ビット以上の未読ビットが入る
        if count <= 57 && self.remaining >= 64 {
            let window_start = self.remaining.div_ceil(8) - 8;
            let word = u64::from_le_bytes(
                *self.data[window_start..]
                    .first_chunk::<8>()
                    .expect("window is in bounds"),
            );
            return word << (64 - (self.remaining - window_start * 8));
        }
        self.peek_left_aligned_slow(count)
    }

    /// ストリームの先頭付近、または 57 ビットを超える先読み。
    #[cold]
    #[inline(never)]
    fn peek_left_aligned_slow(&self, count: u32) -> u64 {
        if count == 0 || self.remaining == 0 {
            return 0;
        }
        // 次に読むビットを含むバイトと、そのバイト内の位置
        let byte_index = (self.remaining - 1) / 8;
        let bit_index = ((self.remaining - 1) % 8) as u32;
        let shift = 7 - bit_index;
        // 現在位置までの 8 バイトを安全なスライス操作で取り出す。
        // 先頭側が不足する場合だけ 0 で埋める。
        let bits = if byte_index >= 7 {
            let bytes: [u8; 8] = self.data[byte_index - 7..=byte_index]
                .try_into()
                .expect("8-byte peek");
            u64::from_le_bytes(bytes) << shift
        } else {
            let len = byte_index + 1;
            let mut bytes = [0u8; 8];
            bytes[8 - len..].copy_from_slice(&self.data[..len]);
            u64::from_le_bytes(bytes) << shift
        };
        // 8 バイトを左に揃えると、非整列時は下位に最大 7 ビット空く。
        // そこまで要求されたときだけ 9 バイト目から補う。
        if count > 57 && count > 64 - shift && byte_index >= 8 {
            bits | (u64::from(self.data[byte_index - 8]) >> (8 - shift))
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

    /// `count` ビット消費する (先読みした分を読み飛ばす)。
    /// 先頭を超えた場合は 0 ビットとして扱い `overflowed` を立てる。
    #[inline(always)]
    pub fn skip_bits(&mut self, count: u32) {
        let count = count as usize;
        // 高速経路: 消費後も未読ビットが残る
        if count < self.remaining {
            self.remaining -= count;
            return;
        }
        self.skip_bits_slow(count);
    }

    /// 未読ビットを使い切る、または超える消費。
    #[cold]
    #[inline(never)]
    fn skip_bits_slow(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        if count > self.remaining {
            self.overflowed = true;
        }
        self.remaining = 0;
        self.consumed_all = true;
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

    /// 読み出し対象のバイト列を返す。
    #[inline]
    pub(crate) fn data(&self) -> &'a [u8] {
        self.data
    }

    /// 未読のビット数を返す。
    #[inline]
    pub(crate) fn remaining_bits(&self) -> usize {
        self.remaining
    }

    /// 未読のビット数を `remaining` に設定する。
    ///
    /// 呼び出し側でビットを直接消費した後に、位置を書き戻すために使う。
    /// `remaining` は現在の未読ビット数以下でなければならない。
    #[inline]
    pub(crate) fn set_remaining_bits(&mut self, remaining: usize) {
        debug_assert!(remaining <= self.remaining);
        self.remaining = remaining;
        if remaining == 0 {
            self.consumed_all = true;
        }
    }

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
