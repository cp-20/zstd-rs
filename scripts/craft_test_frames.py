"""デコーダテスト用手作りフレームの作成スクリプト。

zstd CLI が生成しない構成 (treeless リテラル、4 ストリーム Huffman、
RLE リテラル) を RFC 8878 に沿って手で組み立て、zstd -d での復号を
セルフチェックしてから tests/fixtures/ に置く。
tests/fixtures/ を作業ディレクトリとして実行する想定。
"""

import struct


def write_bits_backward(fields):
    """後方読みビットストリームを組み立てる。

    fields は (値, ビット数) の列で、デコード順に並んでいること。
    エンコーダは逆順に、各フィールドを LSB から書き込む
    (RFC 8878 Section 4.1 の逆方向性)。
    """
    bits = []
    for value, nb in reversed(fields):
        for i in range(nb):
            bits.append((value >> i) & 1)
    bits.append(1)  # 終端 1 ビット
    while len(bits) % 8:
        bits.append(0)
    out = bytearray(len(bits) // 8)
    for i, b in enumerate(bits):
        if b:
            out[i // 8] |= 1 << (i % 8)
    return bytes(out)


def canonical_codes(weights, max_bits):
    """重みから canonical コード (シンボル → (code, nb_bits)) を計算する。

    C 実装 HUF_buildCTableFromTree と同じ手順:
    ランクごとの開始値を上のランクから決めていく。
    weights はシンボル 0..N-1 の重み (最後のシンボルの重みは推定済みで
    含めておくこと)。
    """
    nb_per_rank = [0] * (max_bits + 1)
    for w in weights:
        if w > 0:
            nb = max_bits + 1 - w
            nb_per_rank[nb] += 1
    val_per_rank = [0] * (max_bits + 1)
    min_val = 0
    for nb in range(max_bits, 0, -1):
        val_per_rank[nb] = min_val
        min_val += nb_per_rank[nb]
        min_val >>= 1
    codes = {}
    # 同一重み内はシンボル昇順で割り当てる (デコーダの並びと一致させる)
    order = sorted(
        (s for s, w in enumerate(weights) if w > 0),
        key=lambda s: (max_bits + 1 - weights[s], s),
    )
    for s in order:
        nb = max_bits + 1 - weights[s]
        codes[s] = (val_per_rank[nb], nb)
        val_per_rank[nb] += 1
    return codes


def huffman_stream(symbols, codes, max_bits):
    """リテラル列を 1 本の Huffman ビットストリームにする。"""
    fields = [(codes[s][0], codes[s][1]) for s in symbols]
    return write_bits_backward(fields)


def frame(blocks, content_size=None, checksum=False, windowed=True):
    """Zstandard フレームを組み立てる。

    windowed=True の場合は Window_Descriptor 付き (FCS 無し) で、
    小さなブロックでも Block_Maximum_Size 制約 (min(window, 128KB)) を
    満たせる (single segment だと Window_Size = FCS になるため)。
    """
    out = bytearray()
    out += struct.pack('<I', 0xFD2FB528)
    if windowed:
        descriptor = 0x00  # single segment 無し、FCS 無し
        if checksum:
            descriptor |= 0x04
        out.append(descriptor)
        out.append(0x00)  # Window_Descriptor: exponent=0, mantissa=0 → 1KB
    else:
        descriptor = 0x20  # Single_Segment_Flag
        if checksum:
            descriptor |= 0x04
        fcs = content_size
        if fcs < 256:
            descriptor |= 0 << 6
            fcs_bytes = struct.pack('<B', fcs)
        else:
            descriptor |= 2 << 6
            fcs_bytes = struct.pack('<I', fcs)
        out.append(descriptor)
        out += fcs_bytes
    for block_type, content, is_last in blocks:
        if block_type == 0:  # raw
            size = len(content)
        elif block_type == 1:  # rle
            size = content[0]
        else:  # compressed
            size = len(content)
        header = (size << 3) | (block_type << 1) | (1 if is_last else 0)
        out += struct.pack('<I', header)[:3]
        out += content
    return bytes(out)


def literals_header(block_type, regenerated, compressed, four_streams):
    """リテラルセクションヘッダを組み立てる。"""
    if block_type in (0, 1):  # raw / rle
        if regenerated < 32:
            return struct.pack('<B', (regenerated << 3) | block_type)
        if regenerated < 4096:
            v = (regenerated << 4) | block_type | (1 << 2)
            return struct.pack('<H', v)
        v = (regenerated << 4) | block_type | (3 << 2)
        return struct.pack('<I', v)[:3]
    # compressed / treeless
    size_format = 0 if not four_streams else 1
    if regenerated < 1024 and compressed < 1024:
        v = (compressed << 14) | (regenerated << 4) | (size_format << 2) | block_type
        return struct.pack('<I', v)[:3]
    raise NotImplementedError


# ---------------------------------------------------------------- RLE リテラル
def craft_rle_literals():
    # RLE リテラル 1000 バイト + シーケンス無し
    regen = 1000
    header = literals_header(1, regen, 1, False)  # compressed_size は使わない
    block = header + b'A' + struct.pack('<B', 0)  # nbseq = 0
    return frame([(2, block, True)])


# ---------------------------------------------------------------- treeless
def make_abc_tree():
    """A(65)=2, B(66)=1 を明示し、C(67)=1 を推定するテーブル構成を返す。"""
    weights = [0] * 67  # 0..66 を明示
    weights[65] = 2
    weights[66] = 1
    total = sum(1 << (w - 1) for w in weights if w > 0)
    max_bits = total.bit_length()
    rest = (1 << max_bits) - total
    last_weight = rest.bit_length()  # C(67) の重み
    all_weights = weights + [last_weight]
    codes = canonical_codes(all_weights, max_bits)
    # 4 ビット直接表現: 67 個の重みを 34 バイトに詰める (末尾ニブルは無視)
    packed = bytearray((len(weights) + 1) // 2)
    for i, w in enumerate(weights):
        if i % 2 == 0:
            packed[i // 2] |= w << 4
        else:
            packed[i // 2] |= w
    tree_desc = bytes([127 + len(weights)]) + bytes(packed)
    return all_weights, codes, max_bits, tree_desc


def craft_treeless():
    all_weights, codes, max_bits, tree_desc = make_abc_tree()
    literals = b'AAB'
    stream = huffman_stream(literals, codes, max_bits)

    # ブロック 1: Compressed_Literals (テーブル記述あり)
    comp1 = len(tree_desc) + len(stream)
    header1 = literals_header(2, len(literals), comp1, False)
    block1 = header1 + tree_desc + stream + b'\x00'  # nbseq = 0

    # ブロック 2: Treeless_Literals (同じテーブルを再利用)
    comp2 = len(stream)
    header2 = literals_header(3, len(literals), comp2, False)
    block2 = header2 + stream + b'\x00'

    return frame([(2, block1, False), (2, block2, True)])


# ---------------------------------------------------------------- 4 ストリーム
def craft_four_streams():
    all_weights, codes, max_bits, tree_desc = make_abc_tree()

    # 4 ストリーム: 各ストリーム 2 リテラル
    chunks = [b'AA', b'AB', b'BB', b'CC']
    streams = [huffman_stream(c, codes, max_bits) for c in chunks]
    jump = struct.pack('<HHH', len(streams[0]), len(streams[1]), len(streams[2]))
    streams_region = jump + b''.join(streams)
    regen = sum(len(c) for c in chunks)
    comp = len(tree_desc) + len(streams_region)
    header = literals_header(2, regen, comp, True)
    block = header + tree_desc + streams_region + b'\x00'
    return frame([(2, block, True)])


if __name__ == '__main__':
    import subprocess

    # 期待する復号結果も一緒に持つ。zstd で復号して照合したものだけを書き出す
    cases = {
        'craft_rle_lits.zst': (craft_rle_literals(), b'A' * 1000),
        'craft_treeless.zst': (craft_treeless(), b'AABAAB'),
        'craft_4stream.zst': (craft_four_streams(), b'AAABBBCC'),
    }
    for name, (data, expected) in cases.items():
        # 書き出す前に、C デコーダが期待どおり復号できることを確かめる
        result = subprocess.run(
            ['zstd', '-d', '-q', '-c'],
            input=data,
            capture_output=True,
            check=False,
        )
        if result.returncode != 0:
            raise SystemExit(f'{name}: zstd failed with status {result.returncode}')
        if result.stdout != expected:
            raise SystemExit(f'{name}: decoded bytes do not match the expected output')
        with open(name, 'wb') as fixture:
            fixture.write(data)
        print(name, '->', len(expected), 'bytes verified')
