//! FSE (Finite State Entropy) の復号。
//!
//! FSE はアキュミュレータベースのエントロピー符号化で、zstd では
//! シーケンスのコード (リテラル長・一致長・オフセット) と
//! Huffman 重みの圧縮に使われる (RFC 8878 Section 4.1)。
//! Section 4.1.1 のテーブル記述から復号テーブルを構築する。

use alloc::{vec, vec::Vec};

use crate::bit_reader::{BackwardBitReader, ForwardBitReader};
use crate::error::Error;

/// accuracy log の下限 (テーブル記述は 5 を下回らない)。
/// RFC 8878 Section 4.1.1 (Accuracy_Log = 下位 4 ビット + 5)
pub const MIN_ACCURACY_LOG: u8 = 5;
/// accuracy log の絶対上限 (仕様上の上限)。
pub const MAX_ACCURACY_LOG: u8 = 9;

/// FSE 復号テーブルの 1 エントリ。
#[derive(Debug, Clone, Copy)]
pub struct FseEntry {
    /// この state が表すシンボル
    pub symbol: u8,
    /// 次 state を得るために読むビット数
    pub nb_bits: u8,
    /// 次 state の基底値 (読み出したビット値を加算する)
    pub baseline: u32,
}

/// FSE 復号テーブル。
#[derive(Debug, Clone)]
pub struct FseTable {
    /// accuracy log (テーブルサイズは 2^accuracy_log)
    pub accuracy_log: u8,
    /// テーブル実体 (長さ 2^accuracy_log)
    pub entries: Vec<FseEntry>,
}

impl FseTable {
    /// 単一シンボルのテーブル (RLE モード用) を作る。
    ///
    /// 全 state が同じシンボルを返し、state 更新は 0 ビット読みで自身に戻る。
    /// その結果、常時同じシンボルが復号される (RFC 8878 Section 3.1.1.3.2.1)。
    pub fn new_rle(symbol: u8) -> Self {
        Self {
            accuracy_log: 0,
            entries: vec![FseEntry {
                symbol,
                nb_bits: 0,
                baseline: 0,
            }],
        }
    }

    /// 現在の state のシンボルを復号する。
    ///
    /// `state` はテーブルの範囲内でなければならない (範囲外は panic する)。
    #[inline]
    pub fn symbol(&self, state: usize) -> u8 {
        debug_assert!(state < self.entries.len());
        self.entries[state].symbol
    }

    /// 現在の state から次の state へ遷移する。
    /// `reader` から `nb_bits` ビットをリトルエンディアン値として読み、
    /// baseline に加算する。
    ///
    /// `state` はテーブルの範囲内でなければならない (範囲外は panic する)。
    #[inline]
    pub fn update(&self, state: usize, reader: &mut BackwardBitReader<'_>) -> usize {
        debug_assert!(state < self.entries.len());
        let entry = &self.entries[state];
        let bits = reader.read_bits(u32::from(entry.nb_bits));
        (entry.baseline + bits as u32) as usize
    }

    /// state のシンボルを復号してから次 state へ遷移する (FSE_GETSYMBOL 相当)。
    ///
    /// `state` はテーブルの範囲内でなければならない (範囲外は panic する)。
    pub fn decode_symbol_and_update(
        &self,
        state: &mut usize,
        reader: &mut BackwardBitReader<'_>,
    ) -> u8 {
        debug_assert!(*state < self.entries.len());
        let symbol = self.entries[*state].symbol;
        *state = self.update(*state, reader);
        symbol
    }
}

/// 正規化された確率分布から FSE 復号テーブルを構築する。
///
/// `probabilities` はシンボル 0 から順の確率 (0 または 1..=table_size、
/// -1 は「1 未満」を表す特殊値)。
///
/// アルゴリズム:
/// 1. 確率 -1 のシンボルをテーブル末尾から順に 1 マスずつ割り当てる
///    (state リセット: 全 accuracy log ビットを読む)。
/// 2. 残りのシンボルを確率に応じてスプレッド配置する。
/// 3. 各シンボルの state を自然順に並べ、上位側からビット数を割り当てる。
///
/// (RFC 8878 Section 4.1.1 の手順に忠実)
pub fn build_decode_table(probabilities: &[i16], accuracy_log: u8) -> Result<FseTable, Error> {
    if !(MIN_ACCURACY_LOG..=MAX_ACCURACY_LOG).contains(&accuracy_log) {
        return Err(Error::BadFseTable);
    }
    let table_size = 1usize << accuracy_log;

    // 確率の合計がテーブルサイズと一致することを確認する
    let mut total: i32 = 0;
    let mut nonzero = 0usize;
    for &p in probabilities {
        if p == -1 {
            total += 1;
            nonzero += 1;
        } else if p > 0 {
            total += i32::from(p);
            nonzero += 1;
        } else if p < -1 {
            // -2 以下は不正
            return Err(Error::BadFseTable);
        }
    }
    // RFC 8878 Section 4.1.1: 分布は 1 << Accuracy_Log と一致し、
    // 非ゼロ確率のシンボルが 2 つ以上必要
    if total != table_size as i32 || nonzero < 2 {
        return Err(Error::BadFseTable);
    }

    let mut symbols_at = vec![0u8; table_size];
    // シンボルごとの「次に割り当てる state の序数」カウンタ
    let mut symbol_next = vec![0u32; probabilities.len()];

    // 「1 未満」確率のシンボルをテーブル末尾から逆順に割り当てる。
    // reserved 領域は [boundary, table_size) で、スプレッド配置はこの領域を避ける
    let lowprob_count = probabilities.iter().filter(|&&p| p == -1).count();
    let boundary = table_size - lowprob_count;
    let mut next_reserved = table_size;
    for (symbol, &p) in probabilities.iter().enumerate() {
        if p == -1 {
            next_reserved -= 1;
            symbols_at[next_reserved] = symbol as u8;
            symbol_next[symbol] = 1;
        } else if p > 0 {
            symbol_next[symbol] = u32::from(p as u16);
        }
    }

    // スプレッド配置
    let step = (table_size >> 1) + (table_size >> 3) + 3;
    let mut position = 0usize;
    for (symbol, &p) in probabilities.iter().enumerate() {
        for _ in 0..p.max(0) {
            symbols_at[position] = symbol as u8;
            loop {
                position = (position + step) & (table_size - 1);
                if position < boundary {
                    break;
                }
            }
        }
    }

    // 各 state について nb_bits / baseline を確定させる
    let mut entries = Vec::new();
    for &symbol in symbols_at.iter() {
        let next = symbol_next[usize::from(symbol)];
        symbol_next[usize::from(symbol)] += 1;
        // next の最上位ビット位置 (next >= 1 が保証される)
        let highbit = 31 - next.leading_zeros();
        let nb_bits = u32::from(accuracy_log) - highbit;
        let baseline = (next << nb_bits) - table_size as u32;
        entries.push(FseEntry {
            symbol,
            nb_bits: nb_bits as u8,
            baseline,
        });
    }

    Ok(FseTable {
        accuracy_log,
        entries,
    })
}

/// 正規化確率分布のパース結果。
#[derive(Debug, Clone)]
pub struct NormalizedCounts {
    /// シンボル 0 から順の確率 (-1 は「1 未満」)
    pub probabilities: Vec<i16>,
    /// accuracy log
    pub accuracy_log: u8,
}

/// 生の頻度を正規化された確率分布に変換する。
///
/// 出現するシンボルの確率はすべて 1 以上になるように調整する
/// (「1 未満」の -1 は使わない。参照実装の HUF_compressWeights も
/// useLowProbCount = 0 で同じ選択をしている)。
///
/// 合計がちょうど `1 << accuracy_log` になるよう、大きい頻度のシンボルから
/// 加減算で調整する。
pub fn normalize_counts(
    counts: &[u32],
    max_symbol: usize,
    accuracy_log: u8,
) -> Result<Vec<i16>, Error> {
    if !(MIN_ACCURACY_LOG..=MAX_ACCURACY_LOG).contains(&accuracy_log) {
        return Err(Error::BadFseTable);
    }
    let scale = 1u32 << accuracy_log;
    let total: u64 = counts.iter().map(|&c| u64::from(c)).sum();
    if total == 0 {
        return Err(Error::BadFseTable);
    }

    let mut normalized: Vec<i16> = vec![0; max_symbol + 1];
    let mut present: Vec<usize> = Vec::new();
    let mut distributed: u32 = 0;
    for (symbol, &count) in counts.iter().enumerate().take(max_symbol + 1) {
        if count == 0 {
            continue;
        }
        present.push(symbol);
        // 四捨五入でスケールに合わせ、出現シンボルは最低 1 を保証する
        let mut probability = ((u64::from(count) * u64::from(scale) + total / 2) / total) as u32;
        if probability == 0 {
            probability = 1;
        }
        normalized[symbol] = probability as i16;
        distributed += probability;
    }
    if present.len() < 2 {
        // 非ゼロ確率のシンボルが 2 つ未満の分布はテーブルにできない
        // (RFC 8878 Section 4.1.1)
        return Err(Error::BadFseTable);
    }
    if present.len() > scale as usize {
        // スケールがシンボル数より小さいと全シンボルに 1 を割り当てられない
        return Err(Error::BadFseTable);
    }

    // 合計をスケールに合わせる。大きい頻度のシンボルから調整する
    // (present は必ず 2 つ以上あるので、減らしても 1 未満にはしない)
    if distributed > scale {
        // 頻度の降順に並べて大きいものから減らす
        let mut order = present.clone();
        for i in 1..order.len() {
            let sym = order[i];
            let c = counts[sym];
            let mut j = i;
            while j > 0 && counts[order[j - 1]] < c {
                order[j] = order[j - 1];
                j -= 1;
            }
            order[j] = sym;
        }
        let mut excess = distributed - scale;
        for &symbol in &order {
            if excess == 0 {
                break;
            }
            let reduce = excess.min(normalized[symbol] as u32 - 1);
            normalized[symbol] -= reduce as i16;
            excess -= reduce;
        }
        debug_assert_eq!(
            excess, 0,
            "failed to reduce the distribution to the table size"
        );
    } else if distributed < scale {
        let mut best = present[0];
        let mut best_count = counts[best];
        for &symbol in &present[1..] {
            let c = counts[symbol];
            if c > best_count {
                best = symbol;
                best_count = c;
            }
        }
        normalized[best] += (scale - distributed) as i16;
    }

    Ok(normalized)
}

/// 正規化された確率分布を FSE テーブル記述のバイト列に書き出す。
///
/// [`parse_normalized_counts`] の逆操作で、分布と accuracy log から
/// 自己完結する記述を生成する (RFC 8878 Section 4.1.1)。
pub fn write_normalized_counts(probabilities: &[i16], accuracy_log: u8) -> Result<Vec<u8>, Error> {
    if !(MIN_ACCURACY_LOG..=MAX_ACCURACY_LOG).contains(&accuracy_log) {
        return Err(Error::BadFseTable);
    }
    let mut total: i32 = 0;
    for &p in probabilities {
        if p == -1 {
            total += 1;
        } else if p > 0 {
            total += i32::from(p);
        } else if p < -1 {
            return Err(Error::BadFseTable);
        }
    }
    if total != 1 << accuracy_log {
        return Err(Error::BadFseTable);
    }

    let mut out: Vec<u8> = Vec::with_capacity(probabilities.len() + 4);
    // 先頭 4 ビットに accuracy log - 5 を書く
    let mut bit_buf: u64 = u64::from(accuracy_log - MIN_ACCURACY_LOG);
    let mut bit_count: u32 = 4;

    let table_size: u32 = 1 << accuracy_log;
    let mut remaining: i32 = i32::try_from(table_size + 1).expect("table size fits in i32");
    let mut threshold: u32 = table_size;
    let mut nb_bits: u32 = u32::from(accuracy_log) + 1;
    let mut previous_zero = false;
    let mut symbol = 0usize;
    // 最後に非ゼロ確率が現れたシンボルの次まで書く (後続のゼロは省略できる)
    let alphabet_size = probabilities
        .iter()
        .rposition(|&p| p != 0)
        .map_or(0, |last| last + 1);

    while symbol < alphabet_size && remaining > 1 {
        if previous_zero {
            // 連続するゼロを 2 ビットのリピートフラグで表す
            // (3 であれば「さらに 3 個のゼロ + 次のフラグ」)
            let start = symbol;
            while symbol < alphabet_size && probabilities[symbol] == 0 {
                symbol += 1;
            }
            let mut rest = symbol - start;
            while rest >= 3 {
                // 3 を書く
                bit_buf |= 3u64 << bit_count;
                bit_count += 2;
                if bit_count >= 32 {
                    out.extend_from_slice(&(bit_buf as u32).to_le_bytes());
                    bit_buf >>= 32;
                    bit_count -= 32;
                }
                rest -= 3;
            }
            // 残り (0-2) を書く
            bit_buf |= (rest as u64) << bit_count;
            bit_count += 2;
            if bit_count >= 32 {
                out.extend_from_slice(&(bit_buf as u32).to_le_bytes());
                bit_buf >>= 32;
                bit_count -= 32;
            }
            if symbol >= alphabet_size {
                // 末尾のゼロで分布が完成した場合はループを抜ける
                break;
            }
        }
        let probability = i32::from(probabilities[symbol]);
        symbol += 1;
        let max = (2 * threshold - 1) - u32::try_from(remaining).expect("remaining is positive");
        remaining -= if probability < 0 { 1 } else { probability };
        // P + 1 を書く。threshold 以上なら max を足して
        // 上位側の値にマップする (デコーダの復元と対になる)
        let mut value = probability + 1;
        if value >= threshold as i32 {
            value += max as i32;
        }
        // 値が max 未満なら下位ビットだけで済む (デコーダが 1 ビット少なく読む)
        let write_bits = if (value as u32) < max {
            nb_bits - 1
        } else {
            nb_bits
        };
        let mask = (1u64 << write_bits) - 1;
        bit_buf |= (u64::from(value as u32) & mask) << bit_count;
        bit_count += write_bits;
        if bit_count >= 32 {
            out.extend_from_slice(&(bit_buf as u32).to_le_bytes());
            bit_buf >>= 32;
            bit_count -= 32;
        }
        previous_zero = probability == 0;
        if remaining < i32::try_from(threshold).expect("threshold fits in i32") {
            if remaining <= 1 {
                break;
            }
            nb_bits = (31
                - u32::try_from(remaining)
                    .expect("remaining is positive")
                    .leading_zeros())
                + 1;
            threshold = 1 << (nb_bits - 1);
        }
    }

    // バイト境界に切り上げる
    while bit_count >= 8 {
        out.push(bit_buf as u8);
        bit_buf >>= 8;
        bit_count -= 8;
    }
    if bit_count > 0 {
        out.push(bit_buf as u8);
    }
    Ok(out)
}

/// 2 つの state が 1 つの分布テーブルを共有する FSE ビットストリームを
/// エンコードする (Huffman 重みの圧縮に使う。RFC 8878 Section 4.2.1.2)。
///
/// [`decode_two_state_symbols`] の逆操作である。シンボルはデコード順で渡す。
///
/// ビットストリームの構成 (デコード順):
/// State1 の初期 state、State2 の初期 state、その後は
/// 「シンボル 2 個ごとに State1 と State2 の遷移ビット」が続く。
/// 最後の 2 シンボルは state 更新のビットを持たない (デコーダが
/// ビットを使い切った時点で終端を検出するため)。
pub fn encode_two_state_symbols(
    encode_table: &FseEncodeTable,
    symbols: &[u8],
) -> Result<Vec<u8>, Error> {
    let log_bits = u32::from(encode_table.accuracy_log);
    if symbols.len() < 2 {
        // 2 シンボル未満はこの形式で表せない (呼び出し側で除外する)
        return Err(Error::BadFseTable);
    }

    // 各シンボルを復号するときの state を後ろから確定させる
    let mut states = vec![0usize; symbols.len()];
    // 最終 state: 最後のシンボルの属する state の最小のものを選ぶ
    // (偶数番目は State1、奇数番目は State2 が担当する)
    let last = symbols.len() - 1;
    states[last] = encode_table
        .first_state(symbols[last])
        .expect("symbol must have at least one state");
    states[last - 1] = encode_table
        .first_state(symbols[last - 1])
        .expect("symbol must have at least one state");
    // 遷移ビットの逆算: シンボル k の後に読まれる更新は
    // シンボル k+2 を復号する state を作る
    let mut transitions: Vec<(u32, u8)> = vec![(0, 0); symbols.len()];
    for (k, transition) in transitions
        .iter_mut()
        .take(symbols.len() - 2)
        .enumerate()
        .rev()
    {
        let (bits, nb, previous) = encode_table
            .encode_transition(symbols[k], states[k + 2])
            .expect("failed to invert the state transition");
        states[k] = previous;
        *transition = (bits, nb);
    }

    // フィールドをデコード順に並べて逆順に書き出す
    let mut out: Vec<u8> = Vec::with_capacity(symbols.len() + 4);
    let mut bit_buf: u64 = 0;
    let mut bit_count: u32 = 0;

    for &(bits, nb) in transitions[..symbols.len() - 2].iter().rev() {
        if nb == 0 {
            // 0 ビットの遷移はビットストリームに何も書かない
            continue;
        }
        let nb_u = u32::from(nb);
        let mask = (1u64 << nb_u) - 1;
        bit_buf |= (u64::from(bits) & mask) << bit_count;
        bit_count += nb_u;
        if bit_count >= 32 {
            out.extend_from_slice(&(bit_buf as u32).to_le_bytes());
            bit_buf >>= 32;
            bit_count -= 32;
        }
    }
    let state_mask = (1u64 << log_bits) - 1;
    bit_buf |= ((states[1] as u64) & state_mask) << bit_count;
    bit_count += log_bits;
    bit_buf |= ((states[0] as u64) & state_mask) << bit_count;
    bit_count += log_bits;
    bit_buf |= 1u64 << bit_count;
    bit_count += 1;
    while bit_count >= 8 {
        out.push(bit_buf as u8);
        bit_buf >>= 8;
        bit_count -= 8;
    }
    if bit_count > 0 {
        out.push(bit_buf as u8);
    }
    Ok(out)
}

/// FSE テーブル記述 (正規化確率分布) をパースする。
///
/// `data` はテーブル記述全体 (先頭バイトの低 4 ビットに accuracy log を含む)。
/// `max_symbol` は文脈ごとの最大シンボル番号 (LL: 35, ML: 52, OF: 31,
/// Huffman 重み: 11) で、記述がこれを超えるシンボルを含む場合はエラーにする。
/// `max_accuracy_log` は文脈ごとの上限 (LL/ML: 9, OF: 8, Huffman 重み: 6)。
///
/// 戻り値は分布と、消費したバイト数 (次のフィールドの開始位置を得るため)。
///
/// (RFC 8878 Section 4.1.1)
pub fn parse_normalized_counts(
    data: &[u8],
    max_symbol: usize,
    max_accuracy_log: u8,
) -> Result<(NormalizedCounts, usize), Error> {
    if max_symbol < 256 {
        let mut buf = [0i16; 256];
        let (len, accuracy_log, consumed) =
            parse_normalized_counts_into(data, max_symbol, max_accuracy_log, &mut buf)?;
        return Ok((
            NormalizedCounts {
                probabilities: buf[..len].to_vec(),
                accuracy_log,
            },
            consumed,
        ));
    }
    let cap = max_symbol.saturating_add(1).min(4096);
    let mut buf = alloc::vec![0i16; cap];
    let (len, accuracy_log, consumed) =
        parse_normalized_counts_into(data, max_symbol, max_accuracy_log, &mut buf)?;
    buf.truncate(len);
    Ok((
        NormalizedCounts {
            probabilities: buf,
            accuracy_log,
        },
        consumed,
    ))
}

pub(crate) fn parse_normalized_counts_into(
    data: &[u8],
    max_symbol: usize,
    max_accuracy_log: u8,
    out: &mut [i16],
) -> Result<(usize, u8, usize), Error> {
    if data.is_empty() {
        return Err(Error::BadFseTable);
    }
    let accuracy_log = (data[0] & 0xF) + 5;
    if accuracy_log > max_accuracy_log {
        return Err(Error::BadFseTable);
    }
    let mut reader = ForwardBitReader::new(data, 4);

    let log_bits = u32::from(accuracy_log);
    // 残り確率ポイント (+1 は「-1 (=1 未満)」の符号化ぶん)
    let mut remaining: i32 = (1 << log_bits) + 1;
    // 読み出しフィールド幅の閾値 (2^nb_bits の半分)
    let mut threshold: u32 = 1 << log_bits;
    // フィールド幅 (bits)。threshold の log2 + 1
    let mut nb_bits: u32 = log_bits + 1;
    // 直前の確率が 0 だったか (連続ゼロのリピートフラグ読みに影響)
    let mut previous_zero = false;
    let limit = (max_symbol + 1).min(out.len());
    let mut len = 0usize;

    loop {
        if previous_zero {
            // 直前が確率 0 なら 2 ビットのリピートフラグ列を読む。
            // 値 3 は「さらに 3 個のゼロ + 次のフラグ」を意味する
            // (RFC 8878 Section 4.1.1)。
            loop {
                let flag = reader.peek_bits(2);
                reader.skip_bits(2)?;
                let zeros = flag as usize;
                if len + zeros > limit {
                    return Err(Error::BadFseTable);
                }
                for slot in &mut out[len..len + zeros] {
                    *slot = 0;
                }
                len += zeros;
                if flag < 3 {
                    break;
                }
            }
        }

        // 確率 1 個分を読む。
        // remaining+1 通りの値がありうるため、必要ビット数は
        // 上位側の閾値で可変になる (RFC 8878 Section 4.1.1 Table 20)。
        let remaining_u32 = u32::try_from(remaining).expect("remaining is positive");
        let max = (2 * threshold - 1) - remaining_u32;
        let peek = reader.peek_bits(nb_bits);
        let low = (peek & u64::from(threshold - 1)) as u32;
        let (count, consumed_bits): (i32, u32) = if low < max {
            (low as i32, nb_bits - 1)
        } else {
            let wide = (peek & u64::from(2 * threshold - 1)) as u32;
            let mut count = wide as i32;
            if wide >= threshold {
                count -= max as i32;
            }
            (count, nb_bits)
        };
        reader.skip_bits(consumed_bits)?;

        // P = 値 - 1。値 0 は「1 未満」(-1) を意味する
        let probability = count - 1;
        if probability >= 0 {
            remaining -= probability;
        } else {
            // -1 は合計計算上 1 ポイントとして扱う
            remaining -= 1;
        }
        if len >= limit {
            return Err(Error::BadFseTable);
        }
        out[len] = probability as i16;
        len += 1;
        previous_zero = probability == 0;

        if remaining < i32::try_from(threshold).expect("threshold is small") {
            if remaining <= 1 {
                break;
            }
            // 残りポイントに合わせてフィールド幅を縮める
            nb_bits = (31
                - u32::try_from(remaining)
                    .expect("remaining is positive")
                    .leading_zeros())
                + 1;
            threshold = 1 << (nb_bits - 1);
        }
    }

    // 分布が 1 << accuracy_log に一致しない場合は不正
    if remaining != 1 {
        return Err(Error::BadFseTable);
    }

    let consumed = reader.consumed_bytes();
    Ok((len, accuracy_log, consumed))
}

/// 2 つの state が 1 つの分布テーブルを共有する FSE ビットストリームを復号する
/// (Huffman 重みの圧縮に使う。RFC 8878 Section 4.2.1.2)。
///
/// State1 が偶数番目、State2 が奇数番目のシンボルを担当する。
/// シンボル数は「state 更新に必要なビットが残っていない時点」で確定する。
/// 不足ビットは 0 として扱い、最後に両 state のシンボルを出力して終わる。
///
/// `max_symbols` を超えるシンボルが出たら不正データとしてエラーにする
/// (出力サイズ上限がないと暴発するため。C 実装も出力上限で打ち切る)。
pub fn decode_two_state_symbols(
    reader: &mut BackwardBitReader<'_>,
    table: &FseTable,
    max_symbols: usize,
) -> Result<Vec<u8>, Error> {
    let log_bits = u32::from(table.accuracy_log);
    // State1 を先に初期化する
    let mut state1 = reader.read_bits(log_bits) as usize;
    let mut state2 = reader.read_bits(log_bits) as usize;
    if reader.overflowed() {
        // 初期 state はゼロ埋めで補えない (RFC 8878 Section 4.2.1.2)
        return Err(Error::BadFseTable);
    }
    if state1 >= table.entries.len() || state2 >= table.entries.len() {
        return Err(Error::BadFseTable);
    }

    let mut symbols: Vec<u8> = Vec::new();
    loop {
        symbols.push(table.decode_symbol_and_update(&mut state1, reader));
        if reader.overflowed() {
            symbols.push(table.decode_symbol_and_update(&mut state2, reader));
            break;
        }
        symbols.push(table.decode_symbol_and_update(&mut state2, reader));
        if reader.overflowed() {
            symbols.push(table.decode_symbol_and_update(&mut state1, reader));
            break;
        }
        if symbols.len() > max_symbols {
            return Err(Error::BadFseTable);
        }
    }
    if symbols.len() > max_symbols {
        return Err(Error::BadFseTable);
    }
    Ok(symbols)
}

/// リテラル長コードの既定分布 (RFC 8878 Section 3.1.1.3.2.2.1)。
/// accuracy log は 6。
pub const LITERALS_LENGTH_DEFAULT_DISTRIBUTION: [i16; 36] = [
    4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, //
    2, 2, 2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1, //
    -1, -1, -1, -1,
];

/// 一致長コードの既定分布 (RFC 8878 Section 3.1.1.3.2.2.2)。
/// accuracy log は 6。
pub const MATCH_LENGTH_DEFAULT_DISTRIBUTION: [i16; 53] = [
    1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, //
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, //
    1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, //
    -1, -1, -1, -1, -1,
];

/// オフセットコードの既定分布 (RFC 8878 Section 3.1.1.3.2.2.3)。
/// accuracy log は 5。
pub const OFFSET_CODES_DEFAULT_DISTRIBUTION: [i16; 29] = [
    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, //
    1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
];

/// 既定分布から復号テーブルを構築する (Predefined モード用)。
pub fn predefined_table(distribution: &[i16], accuracy_log: u8) -> Result<FseTable, Error> {
    build_decode_table(distribution, accuracy_log)
}

/// FSE エンコード用に、シンボルごとの遷移情報をまとめたテーブル。
///
/// 復号テーブルと同じ分布から構築する。エンコーダは
/// 「次 state (デコーダ視点の遷移先)」から「書くべきビット列と前 state」を
/// 逆算するために使う。
#[derive(Debug, Clone)]
pub struct FseEncodeTable {
    /// accuracy log (テーブルサイズは 2^accuracy_log)
    pub accuracy_log: u8,
    /// シンボルごとの (state, nb_bits, baseline) リスト (state 昇順)
    transitions: Vec<Vec<(usize, u8, u32)>>,
}

impl FseEncodeTable {
    /// 復号テーブルからエンコードテーブルを組み立てる。
    pub fn from_decode_table(table: &FseTable, max_symbol: usize) -> Self {
        let mut transitions: Vec<Vec<(usize, u8, u32)>> = vec![Vec::new(); max_symbol + 1];
        for (state, entry) in table.entries.iter().enumerate() {
            let symbol = usize::from(entry.symbol);
            if symbol < transitions.len() {
                transitions[symbol].push((state, entry.nb_bits, entry.baseline));
            }
        }
        // state 昇順に並んでいる (走査順が自然順のため)
        Self {
            accuracy_log: table.accuracy_log,
            transitions,
        }
    }

    /// シンボルを担当しうる state のうち最小のものを返す
    /// (最終シーケンスの初期 state 選択用)。
    pub fn first_state(&self, symbol: u8) -> Option<usize> {
        self.transitions[usize::from(symbol)]
            .first()
            .map(|&(state, _, _)| state)
    }

    /// `symbol` の遷移を `next_state` で直接引ける表を作る。
    ///
    /// 戻り値の各要素は (書くビット値, ビット数, 遷移元 state)。
    pub fn transition_lookup(&self, symbol: u8) -> Option<Vec<(u32, u8, usize)>> {
        let entries = self.transitions.get(usize::from(symbol))?;
        if entries.is_empty() {
            return None;
        }
        let size = 1usize << self.accuracy_log;
        let total: usize = entries
            .iter()
            .map(|&(_, nb_bits, _)| 1usize << nb_bits)
            .sum();
        if total != size {
            return None;
        }
        let mut lookup = vec![(0u32, 0u8, 0usize); size];
        for &(state, nb_bits, baseline) in entries {
            let start = baseline as usize;
            let count = 1usize << nb_bits;
            if start + count > size {
                return None;
            }
            for (offset, slot) in lookup[start..start + count].iter_mut().enumerate() {
                *slot = (offset as u32, nb_bits, state);
            }
        }
        Some(lookup)
    }

    /// 「シンボル `symbol` を復号する state の直前」から
    /// 遷移先 `next_state` を作るために書くべきビット列を逆算する。
    ///
    /// 戻り値は (書くビット値, ビット数, 遷移元 state)。
    /// `next_state` を含む範囲のエントリが存在しない場合は `None`
    /// (シンボルと next_state の組み合わせが矛盾している = 呼び出しバグ)。
    pub fn encode_transition(&self, symbol: u8, next_state: usize) -> Option<(u32, u8, usize)> {
        let entries = &self.transitions[usize::from(symbol)];
        for &(state, nb_bits, baseline) in entries {
            let range = 1u32 << nb_bits;
            if (next_state as u32) >= baseline && (next_state as u32) < baseline + range {
                return Some((next_state as u32 - baseline, nb_bits, state));
            }
        }
        None
    }
}
