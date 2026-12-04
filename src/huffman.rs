//! Huffman 符号の復号。
//!
//! リテラルセクションの圧縮に使われる (RFC 8878 Section 4.2)。
//! Section 4.2.1 のテーブル記述 (重み列) をパースして復号テーブルを構築し、
//! Section 4.2.2 の後方読みビットストリームからリテラルを復号する。
//! 注意: RFC 8878 Section 4.2.2 の具体例 (Table 25 / Table 26) は
//! 同一 weight のシンボルへのコード割り当てが相互に矛盾しており、
//! 参照実装 (HUF_readDTableX1 / HUF_buildCTable) の挙動を正とする。

use alloc::boxed::Box;
use alloc::vec::Vec;

use crate::bit_reader::BackwardBitReader;
use crate::error::Error;
use crate::fse;

/// Huffman コード長の上限 (RFC 8878 Section 4.2.1)。
pub const MAX_CODE_LENGTH: u8 = 11;
/// 重みの最大値。
pub const MAX_WEIGHT: u8 = 11;
const TABLE_CAP: usize = 1 << MAX_CODE_LENGTH;
const TABLE_MASK: usize = TABLE_CAP - 1;

/// Huffman 復号テーブルの 1 エントリ。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HufEntry {
    /// このインデックスに対応するシンボル
    pub symbol: u8,
    /// このシンボルのコード長 (ビット数)
    pub nb_bits: u8,
}

/// Huffman 復号テーブル。
#[derive(Debug, Clone)]
pub struct HuffmanTable {
    /// コード長の最大値 (テーブルサイズは 2^max_bits)
    max_bits: u8,
    /// テーブル実体 (先頭 2^max_bits 要素が有効)
    entries: Box<[HufEntry; TABLE_CAP]>,
    x2: Option<Box<[u32; TABLE_CAP]>>,
    x2_ready: bool,
}

impl PartialEq for HuffmanTable {
    fn eq(&self, other: &Self) -> bool {
        if self.max_bits != other.max_bits {
            return false;
        }
        let len = if self.max_bits == 0 {
            0
        } else {
            1usize << self.max_bits
        };
        self.entries[..len] == other.entries[..len]
    }
}

impl Eq for HuffmanTable {}

/// Huffman テーブル記述のパース結果。
pub struct ParsedTree {
    /// 構築した復号テーブル
    pub table: HuffmanTable,
    /// テーブル記述が消費したバイト数 (この後ろにビットストリームが続く)
    pub consumed_bytes: usize,
}

/// Huffman テーブル記述をパースして復号テーブルを構築する。
///
/// `data` はテーブル記述の開始位置から始まるスライス (後続の
/// ビットストリームが含まれていてもよい)。
///
/// (RFC 8878 Section 4.2.1.1: headerByte >= 128 なら 4 ビット直接表現、
/// それ未満なら FSE 圧縮された重み列)
pub fn parse_tree_description(data: &[u8]) -> Result<ParsedTree, Error> {
    let mut slot = None;
    let consumed_bytes = parse_tree_description_into(data, &mut slot)?;
    Ok(ParsedTree {
        table: slot.expect("table initialized"),
        consumed_bytes,
    })
}

pub(crate) fn parse_tree_description_into(
    data: &[u8],
    slot: &mut Option<HuffmanTable>,
) -> Result<usize, Error> {
    if data.is_empty() {
        return Err(Error::BadHuffmanTable);
    }
    let header_byte = data[0];
    let mut direct_buf = [0u8; 256];
    let fse_weights: Vec<u8>;
    let (weights, consumed_bytes): (&[u8], usize);

    if header_byte >= 128 {
        // 直接表現: 1 シンボル 4 ビット。重みは 2 つずつ 1 バイトに詰められる
        // (RFC 8878 Section 4.2.1.1)
        let explicit_count = usize::from(header_byte) - 127;
        let weights_bytes = explicit_count.div_ceil(2);
        if data.len() < 1 + weights_bytes {
            return Err(Error::UnexpectedEof);
        }
        for i in 0..explicit_count {
            let byte = data[1 + i / 2];
            // 奇数個の場合、末尾バイトの下位ニブルは無視する (C 実装と同じ)
            direct_buf[i] = if i % 2 == 0 { byte >> 4 } else { byte & 0xF };
        }
        weights = &direct_buf[..explicit_count];
        consumed_bytes = 1 + weights_bytes;
    } else {
        // FSE 圧縮された重み列 (RFC 8878 Section 4.2.1.2)
        let fse_size = usize::from(header_byte);
        if fse_size == 0 {
            return Err(Error::BadHuffmanTable);
        }
        if data.len() < 1 + fse_size {
            return Err(Error::UnexpectedEof);
        }
        let region = &data[1..1 + fse_size];
        // 重み値のアルファベットは 0..=12 (C 実装 HUF_readStats と同じ上限)、
        // accuracy log の上限は 6 (RFC 8878 Section 4.2.1.2)
        let (normalized, table_bytes) = fse::parse_normalized_counts(region, 12, 6)?;
        if table_bytes >= region.len() {
            // テーブル記述がビットストリーム領域を食い潰した
            return Err(Error::BadHuffmanTable);
        }
        let fse_table =
            fse::build_decode_table(&normalized.probabilities, normalized.accuracy_log)?;
        let mut reader = BackwardBitReader::new(&region[table_bytes..])?;
        // 明示される重みは最大 255 個 (最後の 1 個は推定されるため)
        fse_weights = fse::decode_two_state_symbols(&mut reader, &fse_table, 255)?;
        weights = &fse_weights;
        consumed_bytes = 1 + fse_size;
    }

    if let Some(existing) = slot.as_mut() {
        fill_table_from_weights(weights, existing)?;
    } else {
        *slot = Some(build_table_from_weights(weights)?);
    }
    Ok(consumed_bytes)
}

/// 重み列から Huffman 復号テーブルを構築する。
///
/// 最後のシンボルの重みは「合計を 2 の冪に完成させる」ことで決定する
/// (RFC 8878 Section 4.2.1)。
pub fn build_table_from_weights(weights: &[u8]) -> Result<HuffmanTable, Error> {
    let mut table = HuffmanTable {
        max_bits: 0,
        entries: Box::new(
            [HufEntry {
                symbol: 0,
                nb_bits: 0,
            }; TABLE_CAP],
        ),
        x2: None,
        x2_ready: false,
    };
    fill_table_from_weights(weights, &mut table)?;
    Ok(table)
}

fn fill_table_from_weights(weights: &[u8], table: &mut HuffmanTable) -> Result<(), Error> {
    if weights.is_empty() || weights.len() > 256 {
        // シンボルは 256 種類までである (最後の 1 個は推定する)
        return Err(Error::BadHuffmanTable);
    }
    // 重みの値域チェックと合計の計算
    let mut weight_total: u32 = 0;
    let mut rank1_count: u32 = 0;
    for &w in weights {
        if w > MAX_WEIGHT {
            return Err(Error::BadHuffmanTable);
        }
        if w > 0 {
            weight_total += 1u32 << (w - 1);
            if w == 1 {
                rank1_count += 1;
            }
        }
    }
    if weight_total == 0 {
        return Err(Error::BadHuffmanTable);
    }
    // Max_Number_of_Bits = 最上位セットビット位置 + 1 (RFC 8878 Section 4.2.1)
    let max_bits = (31 - weight_total.leading_zeros()) + 1;
    if max_bits > u32::from(MAX_CODE_LENGTH) {
        return Err(Error::BadHuffmanTable);
    }
    let total = 1u32 << max_bits;
    let rest = total - weight_total;
    // 最後のシンボルの重みは 2 の冪で完成することを要求する
    // (RFC 8878 Section 4.2.1: completing to the nearest power of 2)
    if rest == 0 || (rest & (rest - 1)) != 0 {
        return Err(Error::BadHuffmanTable);
    }
    let last_weight = (31 - rest.leading_zeros()) + 1;

    // weight 1 のシンボルは 2 個以上かつ偶数個でなければならない
    // (完全なプレフィックス木の最深部は兄弟ペアで現れる。
    //  参照実装 HUF_readStats も同じ条件で検証する)
    let rank1_total = rank1_count + u32::from(last_weight == 1);
    if rank1_total < 2 || !rank1_total.is_multiple_of(2) {
        return Err(Error::BadHuffmanTable);
    }

    // シンボル総数 (明示 + 推定の 1 個) は 256 以下
    let num_symbols = weights.len() + 1;
    if num_symbols > 256 {
        return Err(Error::BadHuffmanTable);
    }

    // テーブルを埋める: 重み昇順 (同一重み内はシンボル昇順) で、
    // 低い位置 (=値の小さいコード) から順に割り当てる。
    // 最後のシンボル (推定した重み) も同じ重みグループ内の自然順に置く。
    // 参照実装 HUF_readDTableX1 と同じ順序である。
    let mut all_weights = [0u8; 256];
    all_weights[..weights.len()].copy_from_slice(weights);
    all_weights[weights.len()] = last_weight as u8;
    let table_size = 1usize << max_bits;
    let mut rank_count = [0usize; MAX_WEIGHT as usize + 2];
    for &w in &all_weights[..num_symbols] {
        rank_count[usize::from(w)] += 1;
    }
    let mut rank_pos = [0usize; MAX_WEIGHT as usize + 2];
    let mut position = 0usize;
    for w in 1..=max_bits as usize {
        rank_pos[w] = position;
        // 重み w のシンボルは 2^(w-1) 個のテーブルエントリを占有する
        position += rank_count[w] << (w - 1);
    }
    // 合計が 2 の冪に一致しているので必ずテーブルがちょうど埋まる
    debug_assert_eq!(position, table_size);
    let entries = &mut *table.entries;
    for (symbol, &w) in all_weights[..num_symbols].iter().enumerate() {
        if w > 0 {
            let wu = usize::from(w);
            let slots = 1usize << (wu - 1);
            let start = rank_pos[wu];
            rank_pos[wu] = start + slots;
            let entry = HufEntry {
                symbol: symbol as u8,
                nb_bits: (max_bits + 1 - u32::from(w)) as u8,
            };
            entries[start..start + slots].fill(entry);
        }
    }

    table.max_bits = max_bits as u8;
    table.x2_ready = false;
    Ok(())
}

impl HuffmanTable {
    /// コード長の最大値 (ビット数) を返す。
    pub fn max_bits(&self) -> u8 {
        self.max_bits
    }

    /// 復号テーブルの実体を返す。長さは `2^max_bits` である。
    pub fn entries(&self) -> &[HufEntry] {
        &self.entries[..(1usize << self.max_bits)]
    }

    fn ensure_x2(&mut self) -> &[u32; TABLE_CAP] {
        if !self.x2_ready {
            let max_bits = usize::from(self.max_bits);
            let pad = usize::from(MAX_CODE_LENGTH) - max_bits;
            let entries = &*self.entries;
            let x2 = self.x2.get_or_insert_with(|| Box::new([0u32; TABLE_CAP]));
            if pad == 0 {
                for (idx, dst) in x2.iter_mut().enumerate() {
                    let e1 = entries[idx];
                    let nb1 = usize::from(e1.nb_bits);
                    if nb1 < usize::from(MAX_CODE_LENGTH) {
                        let e2 = entries[(idx << nb1) & TABLE_MASK];
                        let total_nb = nb1 + usize::from(e2.nb_bits);
                        if total_nb <= usize::from(MAX_CODE_LENGTH) {
                            *dst = u32::from(e1.symbol)
                                | (u32::from(e2.symbol) << 8)
                                | ((total_nb as u32) << 16)
                                | (16u32 << 24);
                            continue;
                        }
                    }
                    *dst = u32::from(e1.symbol) | ((nb1 as u32) << 16) | (8u32 << 24);
                }
            } else {
                for (idx, dst) in x2.iter_mut().enumerate() {
                    let e1 = entries[idx >> pad];
                    let nb1 = usize::from(e1.nb_bits);
                    if nb1 < usize::from(MAX_CODE_LENGTH) {
                        let rem = (idx << nb1) & TABLE_MASK;
                        let e2 = entries[rem >> pad];
                        let total_nb = nb1 + usize::from(e2.nb_bits);
                        if total_nb <= usize::from(MAX_CODE_LENGTH) {
                            *dst = u32::from(e1.symbol)
                                | (u32::from(e2.symbol) << 8)
                                | ((total_nb as u32) << 16)
                                | (16u32 << 24);
                            continue;
                        }
                    }
                    *dst = u32::from(e1.symbol) | ((nb1 as u32) << 16) | (8u32 << 24);
                }
            }
            self.x2_ready = true;
        }
        self.x2.as_deref().expect("x2 initialized")
    }

    /// 後方読みビットストリームからシンボルを 1 個復号する。
    ///
    /// 4 ストリームを交互に復号するために使う。ストリームの消費状態は
    /// 呼び出し側で `fully_consumed` と `overflowed` を確認する。
    #[inline(always)]
    pub fn decode_symbol(&self, reader: &mut BackwardBitReader<'_>) -> u8 {
        let shift = 64 - u32::from(self.max_bits);
        let index = ((reader.peek_fast() >> shift) as usize) & TABLE_MASK;
        let entry = self.entries[index];
        reader.skip_bits(u32::from(entry.nb_bits));
        entry.symbol
    }

    pub(crate) fn decode_four_streams(
        &mut self,
        r1: &mut BackwardBitReader<'_>,
        r2: &mut BackwardBitReader<'_>,
        r3: &mut BackwardBitReader<'_>,
        r4: &mut BackwardBitReader<'_>,
        out: &mut [u8],
        chunk: usize,
    ) -> Result<(), Error> {
        if out.len() >= 2048 {
            return self.decode_four_streams_x2(r1, r2, r3, r4, out, chunk);
        }
        self.decode_four_streams_x1(r1, r2, r3, r4, out, chunk)
    }

    fn decode_four_streams_x2(
        &mut self,
        r1: &mut BackwardBitReader<'_>,
        r2: &mut BackwardBitReader<'_>,
        r3: &mut BackwardBitReader<'_>,
        r4: &mut BackwardBitReader<'_>,
        out: &mut [u8],
        chunk: usize,
    ) -> Result<(), Error> {
        if chunk < 8 || out.len().saturating_sub(chunk.saturating_mul(3)) < 8 {
            return self.decode_four_streams_x1(r1, r2, r3, r4, out, chunk);
        }
        let x2 = self.ensure_x2();
        let (o1, rest) = out.split_at_mut(chunk);
        let (o2, rest) = rest.split_at_mut(chunk);
        let (o3, o4) = rest.split_at_mut(chunk);

        let limit1 = o1.len().saturating_sub(8);
        let limit2 = o2.len().saturating_sub(8);
        let limit3 = o3.len().saturating_sub(8);
        let limit4 = o4.len().saturating_sub(8);
        let (d1_all, len1, mut c1, mut bc1) = r1.raw_parts();
        let (d2_all, len2, mut c2, mut bc2) = r2.raw_parts();
        let (d3_all, len3, mut c3, mut bc3) = r3.raw_parts();
        let (d4_all, len4, mut c4, mut bc4) = r4.raw_parts();

        let mut s1 = &d1_all[..len1];
        let mut s2 = &d2_all[..len2];
        let mut s3 = &d3_all[..len3];
        let mut s4 = &d4_all[..len4];

        let (mut p1, mut p2, mut p3, mut p4) = {
            let mut w1 = &mut *o1;
            let mut w2 = &mut *o2;
            let mut w3 = &mut *o3;
            let mut w4 = &mut *o4;

            while w1.len() >= 8
                && w2.len() >= 8
                && w3.len() >= 8
                && w4.len() >= 8
                && s1.len() >= 16
                && s2.len() >= 16
                && s3.len() >= 16
                && s4.len() >= 16
            {
                let mut b1 = c1 << bc1;
                let mut b2 = c2 << bc2;
                let mut b3 = c3 << bc3;
                let mut b4 = c4 << bc4;

                let e1 = x2[(b1 >> 53) as usize];
                let e2 = x2[(b2 >> 53) as usize];
                let e3 = x2[(b3 >> 53) as usize];
                let e4 = x2[(b4 >> 53) as usize];
                let mut out1 = u64::from(e1 as u16);
                let mut out2 = u64::from(e2 as u16);
                let mut out3 = u64::from(e3 as u16);
                let mut out4 = u64::from(e4 as u16);
                let mut sh1 = e1 >> 24;
                let mut sh2 = e2 >> 24;
                let mut sh3 = e3 >> 24;
                let mut sh4 = e4 >> 24;
                let n1 = (e1 >> 16) & 0xFF;
                let n2 = (e2 >> 16) & 0xFF;
                let n3 = (e3 >> 16) & 0xFF;
                let n4 = (e4 >> 16) & 0xFF;
                b1 <<= n1;
                b2 <<= n2;
                b3 <<= n3;
                b4 <<= n4;
                bc1 += n1;
                bc2 += n2;
                bc3 += n3;
                bc4 += n4;

                let e1 = x2[(b1 >> 53) as usize];
                let e2 = x2[(b2 >> 53) as usize];
                let e3 = x2[(b3 >> 53) as usize];
                let e4 = x2[(b4 >> 53) as usize];
                out1 |= u64::from(e1 as u16) << sh1;
                out2 |= u64::from(e2 as u16) << sh2;
                out3 |= u64::from(e3 as u16) << sh3;
                out4 |= u64::from(e4 as u16) << sh4;
                sh1 += e1 >> 24;
                sh2 += e2 >> 24;
                sh3 += e3 >> 24;
                sh4 += e4 >> 24;
                let n1 = (e1 >> 16) & 0xFF;
                let n2 = (e2 >> 16) & 0xFF;
                let n3 = (e3 >> 16) & 0xFF;
                let n4 = (e4 >> 16) & 0xFF;
                b1 <<= n1;
                b2 <<= n2;
                b3 <<= n3;
                b4 <<= n4;
                bc1 += n1;
                bc2 += n2;
                bc3 += n3;
                bc4 += n4;

                let e1 = x2[(b1 >> 53) as usize];
                let e2 = x2[(b2 >> 53) as usize];
                let e3 = x2[(b3 >> 53) as usize];
                let e4 = x2[(b4 >> 53) as usize];
                out1 |= u64::from(e1 as u16) << sh1;
                out2 |= u64::from(e2 as u16) << sh2;
                out3 |= u64::from(e3 as u16) << sh3;
                out4 |= u64::from(e4 as u16) << sh4;
                sh1 += e1 >> 24;
                sh2 += e2 >> 24;
                sh3 += e3 >> 24;
                sh4 += e4 >> 24;
                let n1 = (e1 >> 16) & 0xFF;
                let n2 = (e2 >> 16) & 0xFF;
                let n3 = (e3 >> 16) & 0xFF;
                let n4 = (e4 >> 16) & 0xFF;
                b1 <<= n1;
                b2 <<= n2;
                b3 <<= n3;
                b4 <<= n4;
                bc1 += n1;
                bc2 += n2;
                bc3 += n3;
                bc4 += n4;

                let e1 = x2[(b1 >> 53) as usize];
                let e2 = x2[(b2 >> 53) as usize];
                let e3 = x2[(b3 >> 53) as usize];
                let e4 = x2[(b4 >> 53) as usize];
                out1 |= u64::from(e1 as u16) << sh1;
                out2 |= u64::from(e2 as u16) << sh2;
                out3 |= u64::from(e3 as u16) << sh3;
                out4 |= u64::from(e4 as u16) << sh4;
                sh1 += e1 >> 24;
                sh2 += e2 >> 24;
                sh3 += e3 >> 24;
                sh4 += e4 >> 24;
                bc1 += (e1 >> 16) & 0xFF;
                bc2 += (e2 >> 16) & 0xFF;
                bc3 += (e3 >> 16) & 0xFF;
                bc4 += (e4 >> 16) & 0xFF;

                w1[..8].copy_from_slice(&out1.to_le_bytes());
                w2[..8].copy_from_slice(&out2.to_le_bytes());
                w3[..8].copy_from_slice(&out3.to_le_bytes());
                w4[..8].copy_from_slice(&out4.to_le_bytes());
                w1 = &mut w1[(sh1 >> 3) as usize..];
                w2 = &mut w2[(sh2 >> 3) as usize..];
                w3 = &mut w3[(sh3 >> 3) as usize..];
                w4 = &mut w4[(sh4 >> 3) as usize..];

                s1 = &s1[..s1.len() - (((bc1 >> 3) as usize) & 7)];
                bc1 &= 7;
                c1 = u64::from_le_bytes(s1[s1.len() - 8..].try_into().expect("8 bytes"));

                s2 = &s2[..s2.len() - (((bc2 >> 3) as usize) & 7)];
                bc2 &= 7;
                c2 = u64::from_le_bytes(s2[s2.len() - 8..].try_into().expect("8 bytes"));

                s3 = &s3[..s3.len() - (((bc3 >> 3) as usize) & 7)];
                bc3 &= 7;
                c3 = u64::from_le_bytes(s3[s3.len() - 8..].try_into().expect("8 bytes"));

                s4 = &s4[..s4.len() - (((bc4 >> 3) as usize) & 7)];
                bc4 &= 7;
                c4 = u64::from_le_bytes(s4[s4.len() - 8..].try_into().expect("8 bytes"));
            }
            (w1.len(), w2.len(), w3.len(), w4.len())
        };
        p1 = o1.len() - p1;
        p2 = o2.len() - p2;
        p3 = o3.len() - p3;
        p4 = o4.len() - p4;

        r1.restore_raw_parts(s1.len(), c1, bc1);
        r2.restore_raw_parts(s2.len(), c2, bc2);
        r3.restore_raw_parts(s3.len(), c3, bc3);
        r4.restore_raw_parts(s4.len(), c4, bc4);

        self.decode_tail_x2(r1, o1, p1, limit1);
        self.decode_tail_x2(r2, o2, p2, limit2);
        self.decode_tail_x2(r3, o3, p3, limit3);
        self.decode_tail_x2(r4, o4, p4, limit4);

        if !r1.fully_consumed()
            || r1.overflowed()
            || !r2.fully_consumed()
            || r2.overflowed()
            || !r3.fully_consumed()
            || r3.overflowed()
            || !r4.fully_consumed()
            || r4.overflowed()
        {
            return Err(Error::IncompleteBitstream);
        }
        Ok(())
    }

    #[inline(never)]
    fn decode_tail_x2(
        &self,
        reader: &mut BackwardBitReader<'_>,
        out: &mut [u8],
        mut pos: usize,
        limit: usize,
    ) {
        if let Some(x2) = self.x2.as_deref() {
            while pos <= limit {
                let mut b = reader.peek_fast();
                let e = x2[(b >> 53) as usize];
                let mut out_w = u64::from(e as u16);
                let mut sh = e >> 24;
                let mut u = (e >> 16) & 0xFF;
                b <<= u;
                let e = x2[(b >> 53) as usize];
                out_w |= u64::from(e as u16) << sh;
                sh += e >> 24;
                let n = (e >> 16) & 0xFF;
                b <<= n;
                u += n;
                let e = x2[(b >> 53) as usize];
                out_w |= u64::from(e as u16) << sh;
                sh += e >> 24;
                let n = (e >> 16) & 0xFF;
                b <<= n;
                u += n;
                let e = x2[(b >> 53) as usize];
                out_w |= u64::from(e as u16) << sh;
                sh += e >> 24;
                u += (e >> 16) & 0xFF;
                out[pos..pos + 8].copy_from_slice(&out_w.to_le_bytes());
                pos += (sh >> 3) as usize;
                reader.skip_bits_fast(u);
            }
        }
        for byte in &mut out[pos..] {
            *byte = self.decode_symbol(reader);
        }
    }

    fn decode_four_streams_x1(
        &self,
        r1: &mut BackwardBitReader<'_>,
        r2: &mut BackwardBitReader<'_>,
        r3: &mut BackwardBitReader<'_>,
        r4: &mut BackwardBitReader<'_>,
        out: &mut [u8],
        chunk: usize,
    ) -> Result<(), Error> {
        let (o1, rest) = out.split_at_mut(chunk);
        let (o2, rest) = rest.split_at_mut(chunk);
        let (o3, o4) = rest.split_at_mut(chunk);
        self.decode_stream_into(r1, o1)?;
        self.decode_stream_into(r2, o2)?;
        self.decode_stream_into(r3, o3)?;
        self.decode_stream_into(r4, o4)
    }

    pub(crate) fn decode_stream_into(
        &self,
        reader: &mut BackwardBitReader<'_>,
        out: &mut [u8],
    ) -> Result<(), Error> {
        let entries = &*self.entries;
        let shift = 64u32 - u32::from(self.max_bits);
        let mut iter = out.chunks_exact_mut(4);
        for chunk in iter.by_ref() {
            let mut bits = reader.peek_fast();
            let mut used = 0u32;
            for dst in chunk.iter_mut() {
                let entry = entries[((bits >> shift) as usize) & TABLE_MASK];
                *dst = entry.symbol;
                let nb = u32::from(entry.nb_bits);
                bits <<= nb;
                used += nb;
            }
            reader.skip_bits(used);
        }
        for dst in iter.into_remainder() {
            let entry = entries[((reader.peek_fast() >> shift) as usize) & TABLE_MASK];
            *dst = entry.symbol;
            reader.skip_bits(u32::from(entry.nb_bits));
        }
        if !reader.fully_consumed() || reader.overflowed() {
            // 有効ビットを使い切っていない、または先頭を超えて読んだ場合は不正
            return Err(Error::IncompleteBitstream);
        }
        Ok(())
    }

    /// 後方読みビットストリームから `count` 個のシンボルを復号して `out` に追記する。
    ///
    /// ストリームが正確に消費されない場合はエラーを返す
    /// (RFC 8878 Section 4.2.2)。
    pub fn decode_stream(
        &self,
        reader: &mut BackwardBitReader<'_>,
        count: usize,
        out: &mut Vec<u8>,
    ) -> Result<(), Error> {
        let start = out.len();
        out.resize(start + count, 0);
        self.decode_stream_into(reader, &mut out[start..])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equality_ignores_lazy_x2_and_unused_tail_entries() {
        let mut t1 = build_table_from_weights(&[4, 3, 2, 0, 1]).expect("構築できるはず");
        let t2 = build_table_from_weights(&[4, 3, 2, 0, 1]).expect("構築できるはず");
        let _ = t1.ensure_x2();
        assert_eq!(t1, t2);

        let mut reused = build_table_from_weights(&[4, 3, 2, 0, 1]).expect("構築できるはず");
        fill_table_from_weights(&[1], &mut reused).expect("再構築できるはず");
        let fresh = build_table_from_weights(&[1]).expect("構築できるはず");
        assert_eq!(reused, fresh);
    }

    #[test]
    fn decode_four_streams_x2_guards_short_chunks() {
        let mut table = build_table_from_weights(&[4, 3, 2, 0, 1]).expect("構築できるはず");
        let stream = [0x10u8, 0x0D];
        let mut r1 = BackwardBitReader::new(&stream).expect("生成できるはず");
        let mut r2 = BackwardBitReader::new(&stream).expect("生成できるはず");
        let mut r3 = BackwardBitReader::new(&stream).expect("生成できるはず");
        let mut r4 = BackwardBitReader::new(&stream).expect("生成できるはず");
        let mut out = [0u8; 16];
        table
            .decode_four_streams_x2(&mut r1, &mut r2, &mut r3, &mut r4, &mut out, 4)
            .expect("短いチャンクでも安全に復号できるはず");
        assert_eq!(&out[..4], &[0, 1, 5, 4]);
        assert_eq!(&out[12..16], &[0, 1, 5, 4]);
    }
}
