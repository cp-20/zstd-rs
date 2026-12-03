# wasm-bench

Chromium 上で WebAssembly 版の Zstandard 実装を比較する。圧縮速度、圧縮率、復号速度、線形メモリ、`.wasm` のサイズを計測する。
実測値は [GitHub Actions の計測記録](MEASUREMENTS.md#github-actions-の計測) に掲載する。

## GitHub Actions で計測する

ベンチマーク専用の [ワークフロー](../.github/workflows/bench.yml) を手動で実行する。
計測には GitHub ホストの Ubuntu 26.04 x86_64 ランナー (`ubuntu-26.04`) を使う。通常の [CI](../.github/workflows/ci.yml) では計測しない。

1. ワークフローが既定ブランチにある状態で、リポジトリの **Actions** から **WebAssembly Benchmark** を開く
2. **Run workflow** で計測対象のブランチを選んで実行する
3. 実行結果の **Summary** で、対象コミット、OS、CPU、Chromium のバージョンと、速度、圧縮率、メモリ、バイナリサイズを確認する

ワークフローは Chromium の準備、コーパスの取得、WebAssembly のビルド、Playwright による計測までを実行する。
ランナーの CPU は実行ごとに異なる場合がある。実装の速度を比較するときは、同じ実行の結果を使う。

## 比較条件

| 実装                                                        | 圧縮設定       | ブラウザーで使うビルド                                                |
| ----------------------------------------------------------- | -------------- | --------------------------------------------------------------------- |
| `shiguredo/zstd-rs`                                         | 圧縮レベルなし | wasm-bindgen で呼び出す。速度計測用のモジュールには ruzstd も同梱する |
| [`bokuweb/zstd-wasm`](https://github.com/bokuweb/zstd-wasm) | レベル 1       | Emscripten でビルドされた `@bokuweb/zstd-wasm` 0.0.27 の配布版        |
| [`ruzstd`](https://crates.io/crates/ruzstd) 0.9.1           | `Fastest`      | zstd-rs と同じモジュールから呼び出す純 Rust 実装                      |

速度と圧縮率は、辞書を使わずに計測する。bokuweb の配布版は `emcc -Oz -flto` によるサイズ優先のビルドである。
パッケージから同梱の zstd の正確なバージョンは取得できないため、公式 zstd の特定バージョンや `-O3` ビルドの性能を示す値ではない。

## 入力データ

[Silesia コーパス](https://sun.aei.polsl.pl/~sdeor/index.php?page=silesia) から次の 6 ファイルを使う。
[取得スクリプト](scripts/download-corpus.sh) は ZIP の SHA-256 を検証し、各ファイルを表のサイズに揃えて `public/corpus/` に配置する。

| ファイル  | 使用範囲   | サイズ (バイト) |
| --------- | ---------- | --------------: |
| `dickens` | 全体       |      10,192,446 |
| `xml`     | 全体       |       5,345,280 |
| `ooffice` | 全体       |       6,152,192 |
| `nci`     | 先頭 8 MiB |       8,388,608 |
| `mozilla` | 先頭 8 MiB |       8,388,608 |
| `samba`   | 先頭 8 MiB |       8,388,608 |
| 合計      |            |      46,855,742 |

## 計測方法

### 圧縮と復号

- 圧縮は、各ファイルを 3 実装で個別に圧縮する
- 復号は、Emscripten 版のレベル 1 で作った同じフレームを 3 実装に渡す。ファイルごとのフレームと、6 ファイルを連結して圧縮した 1 フレームを使う
- 各実装で 2 回ウォームアップしてから、実装の順番を変えながら 10 回計測する。時間を短い順に並べた 6 番目を代表値とする
- 速度は 3 実装が同じページの 1 つの WebAssembly インスタンスで計測する。線形メモリは縮まないため、先に実行した実装が確保した領域の影響を受け得る。実装間の比較では線形メモリの値も参照する

集約値は次のように求める。

- 圧縮速度 (MiB/s): 6 ファイルの入力サイズの合計 ÷ 各ファイルの代表時間の合計。ファイル別の速度の算術平均ではない
- 圧縮率: 6 ファイルを別々に圧縮した出力サイズの合計 ÷ 入力サイズの合計。値が小さいほど圧縮後のデータが小さい
- 復号速度 (MiB/s): 集約フレームの復号後のサイズ ÷ 復号の代表時間
- 速度比: zstd-rs の速度 ÷ 比較対象の速度。1 より大きければ zstd-rs の方が速い

照合と線形メモリの観測は計測時間に含めない。WebAssembly モジュールの読み込みと初期化にかかった時間は、ブラウザー画面に別の値として表示する。

圧縮結果を各実装で復号し、元の入力と全バイトを照合する。ただし、bokuweb/zstd-wasm で ruzstd の圧縮結果を復号する組み合わせは、`ZSTD_error -70` で拒否されるため照合から外す。公式 Zstd はこの圧縮結果を復号できる。
速度や圧縮率に合格基準は設けない。

### 線形メモリ

処理の順序の影響を区別するため、次の条件で測る。

| 条件       | 観測するモジュール                                   | 観測のタイミング                                                      |
| ---------- | ---------------------------------------------------- | --------------------------------------------------------------------- |
| 共有ページ | zstd-rs と ruzstd が共有するモジュール               | 6 ファイルの速度計測後、集約復号の各ウォームアップ後、計測終了時      |
| 単独ページ | 実装ごとに新しいページを開き、対象のモジュールを観測 | 共通フレーム作成直後、6 ファイルの圧縮後、集約復号後                  |
| 初手復号   | 新しいページの zstd-rs                               | zstd-rs で圧縮を挟まずに集約フレームを 1 回だけ復号し、その前後を観測 |

単独ページでは対象実装で 6 ファイルを順に圧縮し、出力をファイルごとに破棄してから集約フレームを復号する。
集約フレームは Emscripten 版で作るため、Emscripten 版の最初の値にはフレーム作成時のメモリ使用も含まれる。

線形メモリの値は、観測時点で WebAssembly インスタンスに確保されているバイト数である。
zstd-rs と ruzstd は `memory.buffer.byteLength`、Emscripten 版は `Module.HEAPU8.buffer.byteLength` を読む。
使い終わって再利用できる領域を含み、処理が終わっても確保済みの領域は縮まない。
使用中のオブジェクトだけの合計、ブラウザープロセスの RSS、任意の入力に対する上限のいずれでもない。
共有ページの値には zstd-rs と ruzstd の両方の操作が影響する。実装ごとの処理を比べるときは、単独ページの同じ段階の値を見る。

## WebAssembly バイナリサイズ

速度計測用の zstd-rs の `.wasm` は ruzstd も含む。ログの `zstd-rs+ruzstd` のサイズを、zstd-rs 単独のサイズとして扱わない。

単体ビルドと npm 配布版では公開する API やビルド条件が異なるため、以下のサイズは参考値として記録する。JavaScript や転送時の圧縮は含めない。

| 実装                | サイズを記録するファイル                                |
| ------------------- | ------------------------------------------------------- |
| `shiguredo/zstd-rs` | ruzstd を含まない `pkg/standalone/zstd_rs_wasm_bg.wasm` |
| `bokuweb/zstd-wasm` | 配布パッケージに同梱の `dist/web/zstd.wasm`             |

## WebAssembly のビルド

出力ファイルだけを確認する場合は、Rust 1.95 と `wasm32-unknown-unknown` ターゲット、`wasm-bindgen` CLI 0.2.130、Binaryen 133 の `wasm-opt` を用意する。
`wasm-bindgen` のクレートと CLI は同じバージョンに揃える。

```bash
cargo install wasm-bindgen-cli --version 0.2.130 --locked

cd wasm-bench
bash scripts/build-wasm.sh              # 速度計測用: pkg/zstd_rs_wasm_bg.wasm
bash scripts/build-wasm.sh --standalone # 単体サイズの確認用: pkg/standalone/zstd_rs_wasm_bg.wasm
```

どちらも `thin` LTO、`codegen-units = 1` を使ってリリースビルドし、`wasm-bindgen --target web` の出力を `wasm-opt -O3` で最適化する。
計測記録のバイナリサイズを再現するときは、ツールのバージョンを揃える。
bokuweb の配布ファイルを取得するには、Node.js 26 と Vite+ を使い、`wasm-bench/` で `vp install --frozen-lockfile` を実行する。
