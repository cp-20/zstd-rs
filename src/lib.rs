//! # shiguredo_zstd
//!
//! 依存なしの Zstandard (RFC 8878) ライブラリ。
//!
//! 性能より軽量さと堅牢性を優先した実装である。
//! エラー型は `core::error::Error` を実装する。
//! 現時点の対応範囲は以下のとおり。
//!
//! - 復号: Zstandard フレーム / skippable フレーム / 辞書
//! - 圧縮: 生 / Huffman リテラルと RLE ブロック、既定分布と独自分布の
//!   FSE シーケンス、リピートオフセット、辞書の内容を過去として参照する圧縮
//!
//! ## 使い方
//!
//! ```rust
//! use shiguredo_zstd::decoder;
//!
//! // zstd CLI v1.6.0 で再現できる "hello" の圧縮データ
//! let compressed: &[u8] = &[
//!     0x28, 0xB5, 0x2F, 0xFD, 0x24, 0x05, 0x29, 0x00, 0x00, 0x68, 0x65, 0x6C,
//!     0x6C, 0x6F, 0xA3, 0x6D, 0x9F, 0x88,
//! ];
//! let decoded = decoder::decode(compressed).expect("復号できる");
//! assert_eq!(decoded, b"hello");
//! ```

#![no_std]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod bit_reader;
pub mod decoder;
pub mod dictionary;
pub mod encoder;
pub mod error;
pub mod fse;
pub mod huffman;
pub mod xxhash;
