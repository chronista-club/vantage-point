# 機材ごとの MIDI 使用権

> **Status**: Superseded by [92-midi-luau-surface.md](92-midi-luau-surface.md)（lnx-server 一本化・#1301 / #1324）
> **Updated**: 2026-12-08

旧 Midistage 前提の使用権設計は後継文書へ統合した。旧本文は git 履歴で参照できる。
現行の使用権と物理ポート所有は lnx-server が正本で、VP は lease 専用仮想ポートを使う。
Luau 入力処理・LED 投影・nanoKONTROL2 の設定は後継設計と
[MIDI Luau ガイド](../guide/midi-luau-scripts.md) を参照する。

実装入口は [devices.rs](../../crates/vantage-point/src/devices.rs)、
[commands/midi.rs](../../crates/vantage-point/src/commands/midi.rs)、
[vp-midi-script](../../crates/vp-midi-script/)。
