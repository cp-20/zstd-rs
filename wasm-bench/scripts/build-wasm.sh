#!/usr/bin/env bash

set -euo pipefail

cd "$(dirname "$0")/.."

# 速度計測用と、比較対象を同梱しない単体サイズ計測用を別々に出力する。
cargo_features=()
target_dir=wasm/target
out_dir=pkg
if (( $# == 1 )) && [[ "$1" == --standalone ]]; then
  cargo_features=(--no-default-features)
  target_dir=wasm/target/standalone
  out_dir=pkg/standalone
elif (( $# != 0 )); then
  echo "usage: $0 [--standalone]" >&2
  exit 2
fi

expected_wasm_bindgen_version="0.2.130"
if ! command -v wasm-bindgen >/dev/null 2>&1; then
  echo "wasm-bindgen ${expected_wasm_bindgen_version} is required" >&2
  echo "install it with: cargo install wasm-bindgen-cli --version ${expected_wasm_bindgen_version} --locked" >&2
  exit 1
fi

actual_wasm_bindgen_version="$(wasm-bindgen --version | awk '{print $2}')"
if [ "${actual_wasm_bindgen_version}" != "${expected_wasm_bindgen_version}" ]; then
  echo "wasm-bindgen ${expected_wasm_bindgen_version} is required, but ${actual_wasm_bindgen_version} is installed" >&2
  echo "install it with: cargo install wasm-bindgen-cli --version ${expected_wasm_bindgen_version} --locked --force" >&2
  exit 1
fi

expected_wasm_opt_version="133"
if ! command -v wasm-opt >/dev/null 2>&1; then
  echo "wasm-opt (Binaryen) is required" >&2
  echo "install Binaryen from https://github.com/WebAssembly/binaryen/releases" >&2
  exit 1
fi

actual_wasm_opt_version="$(wasm-opt --version | awk '{print $3}')"
if [ "${actual_wasm_opt_version}" != "${expected_wasm_opt_version}" ]; then
  echo "wasm-opt ${expected_wasm_opt_version} is required, but ${actual_wasm_opt_version} is installed" >&2
  echo "install Binaryen version 133 from https://github.com/WebAssembly/binaryen/releases" >&2
  exit 1
fi

rustup target add wasm32-unknown-unknown
cargo build --release --locked --target wasm32-unknown-unknown --manifest-path wasm/Cargo.toml \
  --target-dir "$target_dir" "${cargo_features[@]}"

wasm-bindgen \
  --target web \
  --out-dir "$out_dir" \
  "$target_dir/wasm32-unknown-unknown/release/zstd_rs_wasm.wasm"

# wasm-bindgen の出力を Binaryen で最適化する
wasm="$out_dir/zstd_rs_wasm_bg.wasm"
wasm-opt -O3 "$wasm" -o "$wasm"
