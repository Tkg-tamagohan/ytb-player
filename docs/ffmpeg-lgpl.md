# FFmpeg LGPL shared 構成

ytb-player は FFmpeg を static link せず、LGPL shared build を動的に利用する方針で検証する。
Phase 0 では FFmpeg 9.1 系の公開ビルドを固定 URL と SHA-256 で取得する。

## 固定成果物

| OS | asset | SHA-256 |
| --- | --- | --- |
| Windows | `ffmpeg-n9.1-7-gb19b76de55-win64-lgpl-shared-9.1.zip` | `22d3dc1b72e6c9c4f84034450dd98fb9c138583739d4dc5dd4c8aff19054bd52` |
| Linux | `ffmpeg-n9.1-7-gb19b76de55-linux64-lgpl-shared-9.1.tar.xz` | `73aedeaaa68e6e745ce9e1b1425166a7f4c8c8a9be48c5fb81a23e2306340c3a` |

取得スクリプトは `scripts/download_ffmpeg.py` である。
スクリプトはアーカイブの SHA-256 を検証し、`ffmpeg -version` の configure 文字列を検査する。
`--enable-gpl` または `--enable-nonfree` があれば失敗とする。
`--enable-shared` と shared library の実在も確認する。

## 更新手順

1. FFmpeg-Builds の release から `n9.1-*` の `lgpl-shared` asset を選ぶ。
2. 対応する checksums から SHA-256 を取得する。
3. `scripts/download_ffmpeg.py` とこの文書の URL、asset 名、SHA-256 を同時に更新する。
4. Ubuntu と Windows の CI で LGPL 構成検査と decode テストを通す。

## 配布時に必要な物

配布版では FFmpeg の LGPL 条文、ytb-player のライセンス、主要 crate のライセンス、FFmpeg ソースコード入手先を同梱または提示する。
Phase 0 は取得と構成検査までを対象とし、配布物の同梱実装は後続 Phase とする。
