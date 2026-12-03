import Std.Tactic

/-!
`feature/update-performance` の復号・圧縮ホットパスを含む部分モデル。
自然数の算術、履歴の遷移、ビットの組み立て、固定幅コピーの範囲を対象とし、
Rust のソースやポインターの生存期間を直接検証するものではない。
-/

namespace ZstdRs

section RepeatOffsets

/-- RFC 8878 §3.1.1.5 のリピート距離。最も新しいものを先頭に置く。 -/
structure History where
  first : Nat
  second : Nat
  third : Nat

def History.positive (history : History) : Prop :=
  0 < history.first ∧ 0 < history.second ∧ 0 < history.third

def History.push (history : History) (distance : Nat) : History :=
  ⟨distance, history.first, history.second⟩

private def rotate (history : History) (index : Nat) : Option (Nat × History) :=
  match index with
  | 0 => some (history.first, history)
  | 1 => some (history.second, ⟨history.second, history.first, history.third⟩)
  | 2 => some (history.third, ⟨history.third, history.first, history.second⟩)
  | _ => none

/-- `Decoder::resolve_offset` の分岐。呼び出し側で符号値が正であることを前提とする。 -/
def resolveOffset (history : History) (code : Nat) (zeroLiterals : Bool) :
    Option (Nat × History) :=
  if 3 < code then
    some (code - 3, history.push (code - 3))
  else if zeroLiterals && code == 3 then
    if history.first - 1 = 0 then none
    else some (history.first - 1, history.push (history.first - 1))
  else
    rotate history (code + (if zeroLiterals then 1 else 0) - 1)

/-- インデックス式を使わず、RFC の距離と履歴更新を各符号について列挙した仕様。 -/
def repeatOffsetSpec (history : History) (code : Nat) (zeroLiterals : Bool) :
    Option (Nat × History) :=
  if code = 1 then
    if zeroLiterals then some (history.second, ⟨history.second, history.first, history.third⟩)
    else some (history.first, history)
  else if code = 2 then
    if zeroLiterals then some (history.third, ⟨history.third, history.first, history.second⟩)
    else some (history.second, ⟨history.second, history.first, history.third⟩)
  else if code = 3 then
    if zeroLiterals then
      if history.first ≤ 1 then none
      else some (history.first - 1, ⟨history.first - 1, history.first, history.second⟩)
    else some (history.third, ⟨history.third, history.first, history.second⟩)
  else if 3 < code then some (code - 3, ⟨code - 3, history.first, history.second⟩)
  else none

theorem resolveOffset_eq_spec (history : History) {code : Nat} (zeroLiterals : Bool)
    (positiveCode : 0 < code) :
    resolveOffset history code zeroLiterals = repeatOffsetSpec history code zeroLiterals := by
  have codeCases : code = 1 ∨ code = 2 ∨ code = 3 ∨ 3 < code := by omega
  have special : history.first - 1 = 0 ↔ history.first ≤ 1 := by omega
  rcases codeCases with rfl | rfl | rfl | large
  · cases zeroLiterals <;> simp [resolveOffset, repeatOffsetSpec, rotate]
  · cases zeroLiterals <;> simp [resolveOffset, repeatOffsetSpec, rotate]
  · cases zeroLiterals <;> simp [resolveOffset, repeatOffsetSpec, rotate, History.push, special]
  · simp [resolveOffset, repeatOffsetSpec, History.push, large, show code ≠ 1 by omega,
      show code ≠ 2 by omega, show code ≠ 3 by omega]

/-- エンコーダーの `resolve_repeat`。同じ距離が履歴に複数ある場合も判定順を保つ。 -/
def encodeOffset (history : History) (distance : Nat) (zeroLiterals : Bool) : Nat × History :=
  if zeroLiterals then
    if distance = history.second then (1, ⟨distance, history.first, history.third⟩)
    else if distance = history.third then (2, ⟨distance, history.first, history.second⟩)
    else if 2 ≤ history.first ∧ distance = history.first - 1 then (3, history.push distance)
    else (distance + 3, history.push distance)
  else
    if distance = history.first then (1, history)
    else if distance = history.second then (2, ⟨distance, history.first, history.third⟩)
    else if distance = history.third then (3, ⟨distance, history.first, history.second⟩)
    else (distance + 3, history.push distance)

theorem encodeOffset_roundTrip (history : History) {distance : Nat} (zeroLiterals : Bool)
    (positiveDistance : 0 < distance) :
    resolveOffset history (encodeOffset history distance zeroLiterals).1 zeroLiterals =
      some (distance, (encodeOffset history distance zeroLiterals).2) := by
  have wide : 3 < distance + 3 := by omega
  cases zeroLiterals
  · by_cases first : distance = history.first
    · simp [encodeOffset, resolveOffset, rotate, first]
    · by_cases second : distance = history.second
      · subst distance
        simp [encodeOffset, resolveOffset, rotate, first]
      · by_cases third : distance = history.third
        · subst distance
          simp [encodeOffset, resolveOffset, rotate, first, second]
        · simp [encodeOffset, resolveOffset, first, second, third, wide]
  · by_cases second : distance = history.second
    · simp [encodeOffset, resolveOffset, rotate, second]
    · by_cases third : distance = history.third
      · subst distance
        simp [encodeOffset, resolveOffset, rotate, second]
      · by_cases special : 2 ≤ history.first ∧ distance = history.first - 1
        · have nonzero : history.first - 1 ≠ 0 := by omega
          have enough := special.1
          have equal := special.2
          subst distance
          simp [encodeOffset, resolveOffset, second, third, enough, nonzero]
        · simp [encodeOffset, resolveOffset, second, third, special, wide]

theorem resolveOffset_positive (history : History) {code distance : Nat}
    {zeroLiterals : Bool} {next : History} (positiveCode : 0 < code)
    (positiveHistory : history.positive)
    (success : resolveOffset history code zeroLiterals = some (distance, next)) :
    0 < distance ∧ next.positive ∧ next.first = distance := by
  rw [resolveOffset_eq_spec history zeroLiterals positiveCode] at success
  rcases history with ⟨first, second, third⟩
  have codeCases : code = 1 ∨ code = 2 ∨ code = 3 ∨ 3 < code := by omega
  rcases codeCases with rfl | rfl | rfl | large
  · cases zeroLiterals <;> simp [repeatOffsetSpec] at success <;>
      obtain ⟨rfl, rfl⟩ := success <;> simp_all [History.positive]
  · cases zeroLiterals <;> simp [repeatOffsetSpec] at success <;>
      obtain ⟨rfl, rfl⟩ := success <;> simp_all [History.positive]
  · cases zeroLiterals
    · simp [repeatOffsetSpec] at success
      obtain ⟨rfl, rfl⟩ := success
      simp_all [History.positive]
    · by_cases small : first ≤ 1
      · simp [repeatOffsetSpec, small] at success
      · simp [repeatOffsetSpec, small] at success
        obtain ⟨rfl, rfl⟩ := success
        simp [History.positive] at positiveHistory ⊢
        omega
  · simp [repeatOffsetSpec, large, show code ≠ 1 by omega, show code ≠ 2 by omega,
      show code ≠ 3 by omega] at success
    obtain ⟨rfl, rfl⟩ := success
    simp [History.positive] at positiveHistory ⊢
    omega

/-- 呼び出し側は `2^width + extra` で符号値を作る。符号 0 にはならない。 -/
theorem offsetCode_positive (width extra : Nat) : 0 < 2 ^ width + extra := by
  have positivePower : 0 < (2 : Nat) ^ width := Nat.pow_pos (by decide)
  omega

end RepeatOffsets

section CopyBounds

/-- `copy_match` の出力内コピー。既予約の容量と距離の検査から、範囲と非重複が従う。 -/
theorem copyChunk_bounds {frameStart frameLength distance chunk capacity : Nat}
    (positiveDistance : 0 < distance) (distanceInsideFrame : distance ≤ frameLength)
    (nonoverlap : chunk ≤ distance) (reserved : frameStart + frameLength + chunk ≤ capacity) :
    frameStart ≤ frameStart + frameLength - distance ∧
      frameStart + frameLength - distance < frameStart + frameLength ∧
      frameStart + frameLength - distance + chunk ≤ frameStart + frameLength ∧
      frameStart + frameLength + chunk ≤ capacity := by omega

/-- オーバーラップ時は距離以下のサイズでコピーし、残量を必ず減らす。 -/
theorem overlapChunk_progress {distance remaining : Nat}
    (positiveDistance : 0 < distance) (positiveRemaining : 0 < remaining) :
    0 < min distance remaining ∧ min distance remaining ≤ distance ∧
      remaining - min distance remaining < remaining := by omega

/-- 辞書側の 1 バイトを読む位置。距離と現在位置の差が辞書長を超えないことを前提にする。 -/
theorem dictionaryIndex_in_bounds {frameLength distance dictionaryLength : Nat}
    (startsInDictionary : frameLength < distance)
    (enoughDictionary : distance - frameLength ≤ dictionaryLength) :
    dictionaryLength - (distance - frameLength) < dictionaryLength := by omega

/-- オーバーラップコピーで出る値のモデル。距離分の既存データを周期的に読む。 -/
def repeatByte {α : Type} (original : Nat → α) (start distance index : Nat) : α :=
  original (start - distance + index % distance)

theorem repeatByte_initial {α : Type} (original : Nat → α) (start : Nat)
    {distance index : Nat} (firstChunk : index < distance) :
    repeatByte original start distance index = original (start - distance + index) := by
  simp [repeatByte, Nat.mod_eq_of_lt firstChunk]

theorem repeatByte_periodic {α : Type} (original : Nat → α) (start distance index : Nat) :
    repeatByte original start distance (index + distance) =
      repeatByte original start distance index := by
  simp [repeatByte, Nat.add_mod_right]

/-- 以後の 1 バイトは距離分だけ前から読むため、バイト単位の実装も同じ周期列になる。 -/
theorem repeatByte_unique {α : Type} (original generated : Nat → α) {start distance : Nat}
    (positiveDistance : 0 < distance)
    (initial : ∀ index, index < distance → generated index = original (start - distance + index))
    (step : ∀ index, distance ≤ index → generated index = generated (index - distance))
    (index : Nat) : generated index = repeatByte original start distance index := by
  induction index using Nat.strongRecOn with
  | ind index smaller =>
    by_cases early : index < distance
    · rw [initial index early, repeatByte_initial original start early]
    · have later : distance ≤ index := by omega
      have prev : index - distance < index := by omega
      rw [step index later, smaller (index - distance) prev]
      have periodic := repeatByte_periodic original start distance (index - distance)
      rw [Nat.sub_add_cancel later] at periodic
      exact periodic.symm

/-- Rust の各チャンクは距離以下。チャンク内の位置で見ても、読み出しは追記前に収まる。 -/
theorem overlapChunk_reads_existing {outputLength distance chunk index : Nat}
    (distanceInOutput : distance ≤ outputLength) (nonoverlap : chunk ≤ distance)
    (withinChunk : index < chunk) :
    outputLength - distance + index < outputLength := by omega

/-- 最後の部分コピーを含む各チャンクも、既存データの同じ接頭部を複製する。 -/
theorem overlapChunk_eq_repeat {α : Type} (original : Nat → α) (start fullChunks : Nat)
    {distance index : Nat} (withinChunk : index < distance) :
    repeatByte original start distance (index + fullChunks * distance) =
      original (start - distance + index) := by
  simp [repeatByte, Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt withinChunk]

end CopyBounds

section BitCursor

/-- `BackwardBitReader::skip_bits` が残量とバイト／ビット座標の関係を保つ。 -/
theorem skipBits_cursor {byte bit remaining count : Nat}
    (bitRange : bit < 8) (position : byte * 8 + bit + 1 = remaining) (notExhausted : count < remaining) :
    let next := byte * 8 + bit - count
    (next / 8) * 8 + next % 8 + 1 = remaining - count ∧
      next / 8 ≤ byte ∧ next % 8 < 8 := by
  dsimp
  omega

/-- 8 バイト先読みが読む半開区間と、追加の 1 バイトの位置。 -/
theorem peekBounds {byte length : Nat} (position : byte < length) (fullWord : 7 ≤ byte) :
    byte - 7 + 8 ≤ length ∧ (8 ≤ byte → byte - 8 < length) := by omega

/-- 追加バイトが必要なら、要求幅は 57 ビットを超え、シフト幅は正である。 -/
theorem ninthByte_guard {bit count : Nat} (bitRange : bit < 8) (maxCount : count ≤ 64)
    (needsNinthByte : 64 - (7 - bit) < count) :
    57 < count ∧ 0 < 7 - bit ∧ 8 - (7 - bit) < 8 := by omega

/-- 9 バイト連結を直接シフトした上位 64 ビットと、Rust の 8+1 バイト計算が一致する。 -/
theorem peekWindow_split (word : BitVec 64) (tail : BitVec 8) (shift : Fin 8) :
    (((word ++ tail) <<< shift.val).extractLsb' 8 64) =
      (word <<< shift.val) ||| (tail.zeroExtend 64 >>> (8 - shift.val)) := by
  apply BitVec.eq_of_getLsbD_eq
  intro index validIndex
  have shiftLimit := shift.isLt
  have inWide : 8 + index < 64 + 8 := by omega
  have afterShift : ¬ 8 + index < shift.val := by omega
  have tailIndex : 8 + index - shift.val = 8 - shift.val + index := by omega
  simp only [BitVec.getLsbD_extractLsb', BitVec.getLsbD_shiftLeft, BitVec.getLsbD_append,
    BitVec.getLsbD_or, BitVec.getLsbD_ushiftRight, BitVec.zeroExtend, BitVec.getLsbD_setWidth,
    validIndex, inWide, afterShift, tailIndex, decide_true, decide_false,
    Bool.not_false, Bool.true_and]
  by_cases carried : index < shift.val
  · have inTail : 8 - shift.val + index < 8 := by omega
    simp [carried, inTail, show 8 - shift.val + index < 64 by omega]
  · have outsideTail : 8 ≤ 8 - shift.val + index := by omega
    have wordIndex : 8 - shift.val + index - 8 = index - shift.val := by omega
    simp [carried, show ¬ 8 - shift.val + index < 8 by omega, wordIndex,
      BitVec.getLsbD_of_ge tail (8 - shift.val + index) outsideTail]

/-- 要求幅が最初の 8 バイトに収まるとき、9 バイト目を省いても上位の要求部分は同じ。 -/
theorem peekWindow_omitTail (word : BitVec 64) (tail : BitVec 8) (shift : Fin 8) {count : Nat}
    (wordEnough : count ≤ 64 - shift.val) :
    ((((word ++ tail) <<< shift.val).extractLsb' 8 64) >>> (64 - count)) =
      ((word <<< shift.val) >>> (64 - count)) := by
  rw [peekWindow_split]
  apply BitVec.eq_of_getLsbD_eq
  intro index _
  have shiftLimit := shift.isLt
  have outsideTail : 8 ≤ 8 - shift.val + (64 - count + index) := by omega
  simp only [BitVec.getLsbD_ushiftRight, BitVec.getLsbD_or, BitVec.zeroExtend,
    BitVec.getLsbD_setWidth, BitVec.getLsbD_of_ge tail _ outsideTail,
    Bool.and_false, Bool.or_false]

/-- 復号テーブルの長さが `2^width` なら、上位 `width` ビットは添字として範囲内に収まる。 -/
theorem topBits_lookup_in_bounds (word : BitVec 64) {width entries : Nat}
    (validWidth : width ≤ 64) (tableSize : entries = 2 ^ width) :
    (word >>> (64 - width)).toNat < entries := by
  rw [tableSize, BitVec.toNat_ushiftRight, Nat.shiftRight_eq_div_pow]
  apply (Nat.div_lt_iff_lt_mul (Nat.pow_pos (by decide))).2
  rw [← Nat.pow_add, Nat.add_sub_of_le validWidth]
  exact word.isLt

end BitCursor

section HuffmanStreams

/-- RFC 8878 §3.1.1.3.1.6 の 4 区間が全体を覆う。長さ 6 の下限は仕様訂正に従う。 -/
theorem fourStreams_partition {regenerated : Nat} (enoughLiterals : 6 ≤ regenerated) :
    let chunk := (regenerated + 3) / 4
    let last := regenerated - 3 * chunk
    0 < chunk ∧ 3 * chunk ≤ regenerated ∧ 3 * chunk + last = regenerated := by
  dsimp
  omega

/-- 既に書いた分と今回書く分の合計が区間内なら、次のストリームには書き込まない。 -/
theorem streamWrite_in_range {base length position written index outputLength : Nat}
    (streamFits : base + length ≤ outputLength) (writeFits : position + written ≤ length)
    (withinWrite : index < written) :
    base ≤ base + position + index ∧ base + position + index < base + length ∧
      base + position + index < outputLength := by omega

end HuffmanStreams

section FseSpread

/-- RFC 8878 §4.1.1 の FSE テーブルで次の位置に進める歩幅。 -/
def fseSpreadStep (accuracyLog : Nat) : Nat :=
  2 ^ accuracyLog / 2 + 2 ^ accuracyLog / 8 + 3

/-- 予約済みの位置を飛ばす前の、先頭位置から数えた走査で訪れる添字。 -/
def fseSpreadPosition (accuracyLog visit : Nat) : Nat :=
  (visit * fseSpreadStep accuracyLog) % 2 ^ accuracyLog

theorem fseSpread_next (accuracyLog visit : Nat) :
    fseSpreadPosition accuracyLog (visit + 1) =
      (fseSpreadPosition accuracyLog visit + fseSpreadStep accuracyLog) &&& (2 ^ accuracyLog - 1) := by
  simp [fseSpreadPosition, Nat.add_mul]

theorem fseSpread_in_bounds (accuracyLog visit : Nat) :
    fseSpreadPosition accuracyLog visit < 2 ^ accuracyLog :=
  Nat.mod_lt _ (Nat.pow_pos (by decide))

private theorem fseSpreadStep_odd {accuracyLog : Nat} (logRange : 4 ≤ accuracyLog) :
    fseSpreadStep accuracyLog % 2 = 1 := by
  have splitLog : accuracyLog = accuracyLog - 4 + 4 := by omega
  unfold fseSpreadStep
  conv in (2 ^ accuracyLog : Nat) => rw [splitLog, Nat.pow_add]
  conv in (2 ^ accuracyLog : Nat) => rw [splitLog, Nat.pow_add]
  omega

/-- 1 周の途中で同じ位置を再訪しない。符号表の歩幅が奇数であることを使う。 -/
theorem fseSpread_no_collision {accuracyLog first second : Nat} (logRange : 4 ≤ accuracyLog)
    (ordered : first ≤ second) (withinCycle : second - first < 2 ^ accuracyLog)
    (samePosition : fseSpreadPosition accuracyLog first = fseSpreadPosition accuracyLog second) :
    first = second := by
  have coprime : (fseSpreadStep accuracyLog).Coprime 2 := by
    rw [Nat.coprime_iff_gcd_eq_one, Nat.gcd_comm, Nat.gcd_rec 2 (fseSpreadStep accuracyLog),
      fseSpreadStep_odd logRange, Nat.gcd_one_left]
  have divisible : 2 ^ accuracyLog ∣ fseSpreadStep accuracyLog * (second - first) := by
    apply Nat.dvd_of_mod_eq_zero
    rw [Nat.mul_comm (fseSpreadStep accuracyLog) (second - first), Nat.sub_mul]
    exact Nat.sub_mod_eq_zero_of_mod_eq samePosition.symm
  have distanceZero := Nat.eq_zero_of_dvd_of_lt
    ((coprime.pow_right accuracyLog).symm.dvd_of_dvd_mul_left divisible) withinCycle
  omega

private theorem fseSpread_returns (accuracyLog visit : Nat) :
    fseSpreadPosition accuracyLog (visit + 2 ^ accuracyLog) = fseSpreadPosition accuracyLog visit := by
  simp [fseSpreadPosition, Nat.add_mul, Nat.add_mul_mod_self_left]

/-- 予約されていない位置から次を探すとき、遅くとも 1 周以内に候補が見つかる。 -/
theorem fseSpread_findsUnreserved {accuracyLog visit boundary : Nat}
    (currentUnreserved : fseSpreadPosition accuracyLog visit < boundary) :
    ∃ steps, 0 < steps ∧ steps ≤ 2 ^ accuracyLog ∧
      fseSpreadPosition accuracyLog (visit + steps) < boundary :=
  ⟨2 ^ accuracyLog, Nat.pow_pos (by decide), Nat.le_refl _,
    fseSpread_returns accuracyLog visit ▸ currentUnreserved⟩

end FseSpread

section SkippableFrame

/-- 足す前に分割可能な長さを検査する場合の安全条件。現行 Rust への適用は未実施。 -/
theorem checkedSkippableFrame {length payload usizeMax : Nat}
    (hasHeader : 8 ≤ length) (hasPayload : payload ≤ length - 8) (representable : length ≤ usizeMax) :
    0 < 8 + payload ∧ 8 + payload ≤ length ∧ 8 + payload ≤ usizeMax := by omega

/-- 検査後の加算は 32 ビットに収まり、固定幅の加算でも自然数と同じ値を返す。 -/
theorem checkedSkippableFrame_no_wrap {length payload : Nat}
    (hasHeader : 8 ≤ length) (hasPayload : payload ≤ length - 8)
    (representable : length < 2 ^ 32) :
    ((8 : BitVec 32) + BitVec.ofNat 32 payload).toNat = 8 + payload := by
  have payloadFits : payload < 2 ^ 32 := by omega
  have totalFits : 8 + payload < 2 ^ 32 := by omega
  simp [BitVec.toNat_add, BitVec.toNat_ofNat, Nat.mod_eq_of_lt payloadFits,
    Nat.mod_eq_of_lt totalFits]

end SkippableFrame


section HotPathModels

/-! 安全版ブランチ (`feature/update-safe-performance`) で追加したホットパスの
算術モデル。Rust のポインターやアロケーターはモデル化せず、
添字と範囲の性質だけを確認する。 -/

/-- 追記上限を min で合成した判定は、元の 2 つの判定の両方と等価。 -/
theorem appendLimit_iff {start blockStart maxOutput blockMax len append : Nat}
    (afterStart : start ≤ len) (afterBlock : blockStart ≤ len) :
    (len + append ≤ min (start + maxOutput) (blockStart + blockMax)) ↔
      (len - start + append ≤ maxOutput ∧ len - blockStart + append ≤ blockMax) := by
  constructor <;> intro h <;> omega

/-- 合成した判定に失敗したときは、元の 2 つの判定の少なくとも一方が失敗する。 -/
theorem appendLimit_error {start blockStart maxOutput blockMax len append : Nat}
    (afterStart : start ≤ len) (afterBlock : blockStart ≤ len)
    (failed : min (start + maxOutput) (blockStart + blockMax) < len + append) :
    maxOutput < len - start + append ∨ blockMax < len - blockStart + append := by
  by_cases first : len + append ≤ start + maxOutput
  · right
    have second : ¬ len + append ≤ blockStart + blockMax := by
      intro second
      have both : len + append ≤ min (start + maxOutput) (blockStart + blockMax) := by
        omega
      omega
    omega
  · left
    omega

/-- 4 シンボル分のコード長の合計は 44 ビット以下。 -/
theorem huffmanFour_total {n1 n2 n3 n4 : Nat}
    (h1 : n1 ≤ 11) (h2 : n2 ≤ 11) (h3 : n3 ≤ 11) (h4 : n4 ≤ 11) :
    n1 + n2 + n3 + n4 ≤ 44 := by omega

/-- 4 シンボルを読む途中のシフト量は 64 未満に収まる。 -/
theorem huffmanFour_shift {n1 n2 n3 : Nat}
    (h1 : n1 ≤ 11) (h2 : n2 ≤ 11) (h3 : n3 ≤ 11) :
    n1 + n2 + n3 < 64 := by omega

/-- 先読みしたビットから作る 4 個の添字は、いずれもテーブルサイズ未満。 -/
theorem huffmanFour_index_in_bounds (bits : BitVec 64) (used : Nat) {maxBits entries : Nat}
    (validWidth : maxBits ≤ 64) (tableSize : entries = 2 ^ maxBits) :
    (((bits <<< used) >>> (64 - maxBits)).toNat) < entries :=
  topBits_lookup_in_bounds (bits <<< used) validWidth tableSize

/-- 4 個のシンボルは、呼び出し側が確保した count バイト以内に収まる。 -/
theorem huffmanFour_writes_fit {count position index : Nat}
    (enough : 4 ≤ count) (within : index < 4) :
    position + index < position + count := by omega

/-- 4 ストリームが担当分をすべて書けば、合計は Regenerated_Size に一致する。 -/
theorem fourStreams_total {regenerated chunk last : Nat}
    (partition : 3 * chunk ≤ regenerated) (lastDef : last = regenerated - 3 * chunk) :
    chunk + chunk + chunk + last = regenerated := by omega

/-- 4 ストリームの書き込み範囲は重複せず、Regenerated_Size 全体を覆う。 -/
theorem fourStreams_cover {regenerated chunk last index : Nat}
    (partition : 3 * chunk ≤ regenerated) (lastDef : last = regenerated - 3 * chunk)
    (within : index < regenerated) :
    index < chunk ∨ (chunk ≤ index ∧ index < 2 * chunk) ∨
      (2 * chunk ≤ index ∧ index < 3 * chunk) ∨
        (3 * chunk ≤ index ∧ index < 3 * chunk + last) := by omega

/-- push 後もバッファは 64 ビットに収まり、書き出すバイト数は 7 以下。 -/
theorem bitWriter_push_fits {buffered nbBits : Nat}
    (bufferedBound : buffered < 8) (bitsBound : nbBits ≤ 56) :
    buffered + nbBits < 64 ∧ (buffered + nbBits) / 8 ≤ 7 ∧
      (buffered + nbBits) - ((buffered + nbBits) / 8) * 8 < 8 := by omega

/-- 終端 1 ビットを足した後の書き出しは 1 バイト以下。 -/
theorem bitWriter_finish_fits {buffered : Nat} (bufferedBound : buffered < 8) :
    (buffered + 1 + 7) / 8 ≤ 1 := by omega

/-- まとめ書きは、バッファの下位 8 * bytes ビットを書き、残りを次のバッファに残す。 -/
theorem bitWriter_split (buffer bytes : Nat) :
    buffer = (buffer / 2 ^ (8 * bytes)) * 2 ^ (8 * bytes) + buffer % 2 ^ (8 * bytes) := by
  simpa [Nat.mul_comm] using (Nat.div_add_mod buffer (2 ^ (8 * bytes))).symm

/-- 探索位置から 8 バイト読む条件は、探索範囲の定義から導ける。 -/
theorem historySearch_reads {pos blockEnd inputLength searchEnd : Nat}
    (searchEndDef : searchEnd = min blockEnd (inputLength - 4))
    (within : pos + 4 ≤ searchEnd) (longEnough : 4 ≤ inputLength) :
    pos + 8 ≤ inputLength := by omega

/-- ハッシュ表の候補位置は現在位置より前なので、8 バイト読み出しは入力内に収まる。 -/
theorem historyCandidate_reads {candidate pos inputLength : Nat}
    (before : candidate < pos) (current : pos + 8 ≤ inputLength) :
    candidate + 8 ≤ inputLength := by omega

/-- エンコーダが要求するウィンドウは RFC 8878 の推奨上限 8 MiB 以下。 -/
theorem encoderWindow_within_recommended {windowLog : Nat} (bound : windowLog ≤ 23) :
    2 ^ windowLog ≤ 2 ^ 23 := Nat.pow_le_pow_right (by decide : 0 < 2) bound

/-- 8 MiB は既定分布のオフセットコードで表せる。 -/
theorem window8MiB_fits_offset_code : 2 ^ 23 ≤ 2 ^ 29 - 4 := by decide

end HotPathModels

end ZstdRs
