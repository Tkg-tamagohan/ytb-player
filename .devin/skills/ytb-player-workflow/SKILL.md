---
name: ytb-player-workflow
description: ytb-player でフェーズ実装・PR作成・スタックPR運用・push前検証を行う手順。
---

# ytb-player 検証ゲートとスタック PR 手順

## ローカル検証ゲート（push 前に必ず全通過させること）

1. `python3 -m py_compile scripts/*.py` または Windows での同等コマンド
2. `python3 scripts/check_consistency.py` または `python scripts/check_consistency.py`
3. `cargo fmt --check`
4. `cargo clippy --locked --all-targets -- -D warnings`
5. `cargo test --locked --all-targets`

編集や一時ファイルの削除はすべて検証ゲート実行前に済ませ、ゲート通過後は一切ファイルを触らずに commit / push する。

## スタック PR の注意

- 先行フェーズが未マージの場合は先行ブランチから `git checkout -b` し、PR の `--base` を先行ブランチに設定する。
- 親 PR をマージする前には、必ず直後の子 PR のベースを `gh pr edit <子PR番号> --base main` で付け替えてからマージし、ブランチ自動削除による連鎖クローズを防ぐ。
