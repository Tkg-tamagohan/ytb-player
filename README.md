# ytb-player

`ytb-player` は、mpv のプロセスモデルと JSON IPC を外側の互換面として残しながら、デコード、同期、描画、音声出力、窓制御を Rust 側へ移せるかを検証する実験用メディアワーカーです。

このリポジトリは実験プロジェクトです。完成したプレイヤーや mpv の完全互換実装を約束するものではありません。

## 方針

- 1 動画 1 プロセスのメディアワーカーとして実装する。
- mpv 互換が必要な IPC 面は、現行 `yt-browser` が実際に使う範囲へ限定する。
- FFmpeg は LGPL 版の共有ライブラリを使い、GPL または nonfree 構成をリンクしない。
- クラウド CI では物理 GPU と物理スピーカーへ依存せず、wgpu のオフスクリーン描画とモック音声出力で検証する。
- Windows では MSVC ビルドと名前付きパイプを検証対象に含める。

## 開発状況

Phase 0 では mpv 互換マトリクス初版、FFmpeg 9.1 系 `lgpl-shared` の固定取得、LGPL 構成検査、wgpu オフスクリーン描画、Ubuntu と Windows の CI を整えました。
Phase 1 では単一ファイルの音声 demux/decode、cpal 出力、NullAudioSink、AudioClock、最小 JSON IPC を実装しています。

## ローカル検証

FFmpeg の固定成果物は次のコマンドで取得して検査できます。

```bash
python scripts/download_ffmpeg.py
```

Windows で Rust ビルドを行う場合は Visual Studio Build Tools の MSVC 環境を有効化し、`FFMPEG_DIR` に `.ffmpeg-cache/windows/ffmpeg` を設定してください。
bindgen が参照する `libclang.dll` も必要です。
Linux では `FFMPEG_DIR` と `LD_LIBRARY_PATH` に `.ffmpeg-cache/linux/ffmpeg` 配下のパスを設定してください。

検証は次のコマンドで行います。

```bash
python scripts/check_consistency.py
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

## ライセンス

MIT License です。著作権者は `Tkg-tamagohan` です。
