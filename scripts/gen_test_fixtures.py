#!/usr/bin/env python3
"""tests/fixtures/ のテストベクタを生成するスクリプト。

zstd CLI (v1.6.0 で生成を確認) を使って、デコーダのテストに使う
圧縮データを生成する。乱数はシード固定で、実行するたびに同じ
データが生成される。

使い方::

    python3 scripts/gen_test_fixtures.py

生成物:
    tests/fixtures/*.zst  圧縮データ (リポジトリにコミットする)

オリジナルデータは検証用ハッシュとしてテストコード内に記録するため、
ファイルとしては残さない。
"""

import os
import random
import subprocess

FIXTURES_DIR = os.path.join(os.path.dirname(__file__), "..", "tests", "fixtures")

# 検証用ハッシュ (xxh64) は tests/test_decoder.rs 側に記録する
LOREM_BASE = (
    "Lorem ipsum dolor sit amet, consectetur adipiscing elit, sed do "
    "eiusmod tempor incididunt ut labore et dolore magna aliqua. "
)


def write_originals():
    rng = random.Random(20261201)
    # hello (5 バイト)
    yield "hello.txt", b"hello"
    # 空データ
    yield "empty.bin", b""
    # lorem ipsum 風テキスト (~10KB)
    text = (LOREM_BASE * 160)[:10240]
    yield "lorem.txt", text.encode()
    # 乱数 4KB (圧縮不可能 → raw ブロック)
    yield "random.bin", bytes(rng.randrange(256) for _ in range(4096))
    # 繰り返しパターン 300KB (マルチブロック + RLE 的ブロック)
    pattern = b"The quick brown fox jumps over the lazy dog. " * 16
    data = bytearray()
    while len(data) < 300 * 1024:
        data += pattern
    yield "repeat.bin", bytes(data)
    # 混合データ 300KB (テキスト + 乱数 + 長いラン + 長距離参照)
    parts = []
    for _ in range(40):
        r = rng.randrange(4)
        if r == 0:
            parts.append(bytes(rng.randrange(256) for _ in range(4096)))
        elif r == 1:
            parts.append(b"A" * 8192)
        elif r == 2:
            parts.append(b"0123456789abcdef" * 512)
        else:
            parts.append(LOREM_BASE.encode())
    data = b"".join(parts)
    # 同じ 32KB を 2 回出現させて長距離参照を作る
    data = data[:131072] + data[:131072] + data[131072:]
    yield "mixed.bin", data
    # RLE シーケンステーブルを誘発しやすいデータ: 単純反復 + 1 バイトの前置き
    yield "runs.bin", b"Z" + b"ab" * 65535
    # 遠距離参照 (約 512KB 先とのマッチを含む)
    part1 = b"The quick brown fox jumps over the lazy dog. " * 16
    random_part = bytes(rng.randrange(256) for _ in range(512 * 1024))
    far = part1 + random_part + part1 + bytes(rng.randrange(256) for _ in range(1024))
    yield "far.bin", far
    # RLE ブロックを誘発する単一バイトのラン
    yield "all_a.bin", b"A" * 200000
    # 均一なシーケンス構造のデータ
    yield "uniform.bin", (b"x" * 300 + b"abcdefghij") * 420


def main():
    os.makedirs(FIXTURES_DIR, exist_ok=True)
    for name, data in write_originals():
        path = os.path.join(FIXTURES_DIR, name)
        with open(path, "wb") as f:
            f.write(data)
    # 圧縮データ生成 (zstd CLI)
    commands = [
        ["zstd", "-f", "-q", "-3", "hello.txt", "-o", "hello_l3.zst"],
        ["zstd", "-f", "-q", "-3", "empty.bin", "-o", "empty_l3.zst"],
        ["zstd", "-f", "-q", "-3", "lorem.txt", "-o", "lorem_l3.zst"],
        ["zstd", "-f", "-q", "-9", "lorem.txt", "-o", "lorem_l9.zst"],
        ["zstd", "-f", "-q", "-19", "lorem.txt", "-o", "lorem_l19.zst"],
        ["zstd", "-f", "-q", "-3", "--no-check", "lorem.txt", "-o", "lorem_l3_nocksum.zst"],
        # パイプ入力は Frame_Content_Size 無しのフレームになる
        "cat lorem.txt | zstd -f -q -3 -o lorem_stream_l3.zst",
        ["zstd", "-f", "-q", "-3", "random.bin", "-o", "random_l3.zst"],
        ["zstd", "-f", "-q", "-3", "repeat.bin", "-o", "repeat_l3.zst"],
        ["zstd", "-f", "-q", "-19", "repeat.bin", "-o", "repeat_l19.zst"],
        ["zstd", "-f", "-q", "-3", "mixed.bin", "-o", "mixed_l3.zst"],
        ["zstd", "-f", "-q", "-12", "mixed.bin", "-o", "mixed_l12.zst"],
        ["zstd", "-f", "-q", "-19", "--long=20", "mixed.bin", "-o", "mixed_l19_long20.zst"],
        ["zstd", "-f", "-q", "-1", "mixed.bin", "-o", "mixed_l1.zst"],
        ["zstd", "-f", "-q", "-22", "--ultra", "mixed.bin", "-o", "mixed_l22.zst"],
        ["zstd", "-f", "-q", "-3", "--no-check", "repeat.bin", "-o", "repeat_l3_nocksum.zst"],
        ["zstd", "-f", "-q", "-3", "runs.bin", "-o", "runs_l3.zst"],
        ["zstd", "-f", "-q", "-19", "runs.bin", "-o", "runs_l19.zst"],
        ["zstd", "-f", "-q", "-3", "far.bin", "-o", "far_l3.zst"],
        ["zstd", "-f", "-q", "-19", "--long=25", "far.bin", "-o", "far_l19_long25.zst"],
        ["zstd", "-f", "-q", "-3", "all_a.bin", "-o", "all_a_l3.zst"],
        ["zstd", "-f", "-q", "-3", "uniform.bin", "-o", "uniform_l3.zst"],
        ["zstd", "-f", "-q", "-19", "uniform.bin", "-o", "uniform_l19.zst"],
        ["sh", "-c", "cat hello_l3.zst hello_l3.zst hello_l3.zst > multi_hello.zst"],
    ]
    for command in commands:
        if isinstance(command, str):
            subprocess.run(command, shell=True, check=True, cwd=FIXTURES_DIR)
        else:
            subprocess.run(command, check=True, cwd=FIXTURES_DIR)
    # zstd CLI が作れない構成は scripts/craft_test_frames.py で手作りする
    craft = os.path.join(os.path.dirname(__file__), "craft_test_frames.py")
    subprocess.run(["python3", craft], check=True, cwd=FIXTURES_DIR)
    # オリジナルは残さない (ハッシュで検証する)
    for name, _ in write_originals():
        path = os.path.join(FIXTURES_DIR, name)
        if os.path.exists(path):
            os.remove(path)
    print("generated:", sorted(f for f in os.listdir(FIXTURES_DIR) if f.endswith(".zst")))


if __name__ == "__main__":
    main()
