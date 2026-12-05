---
name: ytb-player-workflow
description: ytb-player でフェーズ実装・PR作成・スタックPR運用・push前検証を行う手順。
---

# ytb-player 検証ゲートとスタック PR 手順

## 環境準備

1. `python scripts/download_ffmpeg.py` で固定 FFmpeg を取得し、LGPL shared 構成を検査する。
2. `FFMPEG_DIR` に `.ffmpeg-cache/<windows|linux>/ffmpeg` を設定する。
3. Windows では Visual Studio Build Tools の MSVC 環境を有効化し、`libclang.dll` のある LLVM bin ディレクトリを `LIBCLANG_PATH` に設定し、FFmpeg の `bin` を `PATH` へ追加する。
4. Linux では `libclang-dev`、`libvulkan1`、`mesa-vulkan-drivers` を導入し、FFmpeg の `lib` を `LD_LIBRARY_PATH` に設定する。

## ローカル検証ゲート（push 前に必ず全通過させること）

1. `python3 -m py_compile scripts/*.py` または Windows での同等コマンド
2. `python3 scripts/check_consistency.py` または `python scripts/check_consistency.py`
3. `python3 scripts/test_check_consistency.py` または `python scripts/test_check_consistency.py`
4. `python scripts/download_ffmpeg.py`
5. `cargo fmt --check`
6. `cargo clippy --locked --all-targets -- -D warnings`
7. `cargo test --locked --all-targets`

編集や一時ファイルの削除はすべて検証ゲート実行前に済ませ、ゲート通過後は一切ファイルを触らずに commit / push する。

## スタック PR の注意

- 先行フェーズが未マージの場合は先行ブランチから `git checkout -b` し、PR の `--base` を先行ブランチに設定する。
- 親 PR をマージする前には、必ず直後の子 PR のベースを `gh pr edit <子PR番号> --base main` で付け替えてからマージし、ブランチ自動削除による連鎖クローズを防ぐ。
