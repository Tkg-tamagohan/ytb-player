# mpv 互換マトリクス初版

この文書は、yt-browser が現在使用している mpv の起動引数、コマンド、プロパティ、イベントの互換範囲を固定する。
互換対象は mpv 全体ではなく、yt-browser の観測可能な使用面に限定する。

## 起動引数

| ID | 引数 | 互換方針 | Phase 0 |
| --- | --- | --- | --- |
| P0-ARG-001 | `--idle=yes` | 終了後も待機状態を維持する。 | 受理のみ |
| P0-ARG-002 | `--input-ipc-server=<path>` | Unix socket または Windows 名前付きパイプを開く。 | 受理のみ |
| P0-ARG-003 | `--ytdl=yes` | 内部で yt-dlp を呼ぶ互換挙動へ写像する。 | Phase 3 で実装 |
| P0-ARG-004 | `--ytdl-format=<expr>` | format expression を保持し後続解決へ渡す。 | Phase 3 で実装 |
| P0-ARG-005 | `--hr-seek=yes` | 高精度 seek を有効化する。 | 受理のみ |
| P0-ARG-006 | `--cache=yes` | パケットキャッシュを有効化する。 | 受理のみ |
| P0-ARG-007 | `--hwdec=<mode>` | 値を保持する。ハードウェア decode は後続 Phase。 | 受理のみ |
| P0-ARG-008 | `--keep-open=yes` | EOF で停止せず最終フレームを保持する。 | 受理のみ |
| P0-ARG-009 | `--auto-window-resize=no` | 映像サイズでウィンドウを自動変更しない。 | 受理のみ |
| P0-ARG-010 | `--force-window=yes` | 再生前でも映像ウィンドウを保持する。 | Phase 2 で実装 |
| P0-ARG-011 | `--speed=<value>` `--volume=<value>` `--title=<value>` | 初期状態へ反映する。 | volume は Phase 1、title は Phase 2 で実装 |
| P0-ARG-012 | `--stream-lavf-o-append=timeout=<us>` | yt-dlp が返す HTTP URL へ引き継ぐ。 | Phase 3 で実装 |
| P0-ARG-013 | `--log-file=<path>` | ログファイル出力へ反映する。 | 受理のみ |
| P0-ARG-014 | `--script-opts=<opts>` `--ytdl-raw-options=<opts>` | yt-dlp 呼び出しに必要な値を保持する。 | Phase 3 で実装 |
| P0-ARG-015 | `--screen` `--ontop` `--border` `--geometry` | ウィンドウ状態へ反映する。 | 受理のみ |
| P0-ARG-016 | `--audio-device=help` | 音声デバイス一覧を返す。 | Phase 1 で実装 |
| P0-ARG-017 | `--script=<wheel.lua>` | Lua 実装は持たないが、ホイール操作をネイティブ実装へ移すため受理して無視する。 | 警告対象 |
| P0-ARG-018 | HDR 関連引数 | Phase 7 では `--tone-mapping=<clip|hable|bt.2390>` と `--hdr-compute-peak=<yes|no>` を色変換状態へ反映する。 | Phase 7 で実装 |
| P0-ARG-019 | 不明な追加引数 | 起動失敗にせず警告する。実験的な暫定措置として統合前に開示する。 | 警告対象 |

## コマンド

| ID | コマンド | 互換方針 | 備考 |
| --- | --- | --- | --- |
| P0-CMD-001 | `loadfile url replace -1 options` | URL と per-file options を受理する。 | 新形式 |
| P0-CMD-002 | `loadfile url replace options` | 新形式が `invalid parameter` になった場合の旧形式を受理する。 | yt-browser フォールバック |
| P0-CMD-003 | `get_property` | 対応プロパティを返す。 | `error` は mpv の語彙を使う |
| P0-CMD-004 | `set_property` | 対応プロパティを更新し property-change event を出す。 | Phase 1 以降 |
| P0-CMD-005 | `observe_property` | 登録 ID ごとの property-change event を出す。 | Phase 1 以降 |
| P0-CMD-006 | `seek seconds absolute` | 秒数を映像時刻として解釈する。 | Phase 2 で実装 |
| P0-CMD-007 | `frame-step` `frame-back-step` | 表示コマへ進退する。 | Phase 2 以降 |
| P0-CMD-008 | `script-message yb_frame_step` `script-message yb_frame_back_step` | wheel.lua 相当の操作をネイティブ実装へ写像する。 | Phase 2 以降 |
| P0-CMD-009 | `screenshot-to-file <path>` | 現在フレームを PNG 出力する。Phase 5 では `subtitles` モードで選択字幕を PNG へ合成する。再生ウィンドウへの字幕オーバーレイは Phase 5 の対象外。 | Phase 5 で実装 |
| P0-CMD-010 | `show-text` `print-text` `expand-text` | ログ互換として受理する。 | Phase 1 以降 |
| P0-CMD-011 | `change-list ytdl-raw-options append verbose=` | yt-dlp へ verbose を追加する。 | Phase 3 で実装 |
| P0-CMD-012 | `quit` | ワーカーを終了する。 | Phase 1 以降 |

## プロパティ

| ID | プロパティ | 互換方針 |
| --- | --- | --- |
| P0-PROP-001 | `mpv-version` | `ytb-player` の互換実装名とバージョンを返す。 |
| P0-PROP-002 | `time-pos` | 現在表示位置を秒で返す。 |
| P0-PROP-003 | `duration` | 入力の長さを秒で返す。 |
| P0-PROP-004 | `pause` | 一時停止状態を返す。 |
| P0-PROP-005 | `eof-reached` | `--keep-open=yes` 下の終端到達を示す終端シグナルとする。 |
| P0-PROP-006 | `paused-for-cache` | キャッシュ待ちの一時停止を返す。 |
| P0-PROP-007 | `media-title` | 入力タイトルまたはファイル名を返す。 |
| P0-PROP-008 | `video-params` | 映像幅、高さ、pixelformat 等を返す。Phase 2 では描画入力へ統一した `yuv420p` を返し、非正方ピクセルの SAR 反映は後続 Phase とする。 |
| P0-PROP-009 | `volume` `speed` `audio-device` | 音声と再生速度の状態を返す。 |
| P0-PROP-010 | `track-list` `sid` | 字幕トラック一覧と選択状態を返す。`sid` は字幕なしが `"no"`、自動選択が `"auto"`、個別選択がトラック ID の数値とする。 |
| P0-PROP-011 | `fullscreen` `window-maximized` `window-id` | ウィンドウ状態と HWND を返す。 |
| P0-PROP-012 | `ytdl-format` `ab-loop-a` `ab-loop-b` | format expression とループ範囲を返す。`ytdl-format` は Phase 3 で実装し、ループ範囲は後続 Phase とする。 |
| P0-PROP-013 | `geometry` `ontop` `border` | ウィンドウ配置と装飾状態を返す。 |
| P0-PROP-014 | `tone-mapping` `hdr-compute-peak` | HDR→SDR トーンマッピング方式とピーク輝度実測の有効状態を返し、実行時更新できる。`video-params` には色行列、原色、伝達関数、輝度メタデータ、実測ピークを併せて返す。 |

## IPC 応答と EOF

成功時の `error` は `success` とする。
失敗時は少なくとも `invalid parameter` と `property unavailable` を mpv と同じ語彙で返す。
`--keep-open=yes` 下では `eof-reached=true` を主な終端シグナルとする。
`end-file` は EOF 以外に停止またはアンロードでも発生し得るため、yt-browser の連続再生判定へそのまま使わない。

Windows では yt-browser がパイプ存在確認のため一度接続してすぐ切断する。
サーバーは接続済みインスタンスを受け取った後も次の listening instance を先に作り、逐次接続を受け続ける必要がある。

## Phase 0 の検証 ID

- `P0-CI-001`: Ubuntu CI が緑である。
- `P0-CI-002`: Windows CI が緑である。
- `P0-FF-001`: FFmpeg 9.1 系 `lgpl-shared` の URL と SHA-256 が固定されている。
- `P0-FF-002`: configure 文字列に `--enable-gpl` と `--enable-nonfree` がない。
- `P0-PIPE-001`: Windows 名前付きパイプで probe 接続と実接続を逐次処理できる。
- `P0-PIPE-002`: MSVC toolchain でビルドできる。
- `P0-REN-001`: 生成したカラーパターン MP4 を decode し、wgpu 変換後の代表ピクセルが許容誤差内である。

## Phase 1 の検証 ID

- `P1-DEC-001`: 単一ファイルの PCM WAV と AAC/M4A を demux/decode し、インターリーブ f32 PCM へ変換できる。
- `P1-ARG-001`: `--audio-device=help` が先頭空白付きの `'name' (description)` 行を出力する。
- `P1-IPC-001`: Unix socket または Windows 名前付きパイプで `mpv-version`、`observe_property`、`loadfile`、`duration`、`time-pos`、`pause`、`volume`、`eof-reached`、`quit` を往復できる。
- `P1-EOF-001`: `--keep-open=yes` 下で EOF 到達時に `eof-reached=true` を通知し、`end-file` の `reason` が `eof` となり、再生状態は `pause=true` へ残る。

## Phase 2 の検証 ID

- `P2-DEC-001`: ローカル MP4 の映像を PTS 付き YUV420P へ decode し、wgpu オフスクリーン描画で非黒フレームを得られる。
- `P2-DEC-002`: ローカル WebM の映像を PTS 付き YUV420P へ decode できる。
- `P2-SEEK-001`: 映像 decode スレッドを再開し、絶対シーク後に目標時刻以降のフレームを decode できる。
- `P2-SEEK-002`: 並列シークと停止が競合しても decode スレッドを二重起動または再起動しない。
- `P2-SEEK-003`: 終端を超える絶対シークでも最終映像フレームを保持し、シーク前の古いフレームを残さない。
- `P2-SYNC-001`: 音声マスタークロックより遅れた未表示フレームだけを落とし、音声パケットの破棄に依存しない。
- `P2-SYNC-002`: 映像-only 入力で pause 中はフォールバッククロックを止め、再開後は停止位置から進める。
- `P2-IPC-001`: IPC で `video-params`、`duration`、`seek seconds absolute`、`time-pos` を往復でき、映像-only 入力でも `time-pos` を返せる。duration 超過シークはクランプされ、映像-only の `time-pos` observer 通知も継続する。
- `P2-EOF-001`: 音声付き入力で初回 EOF 後に終端直前へシークして再開した場合も、`eof-reached=true` と `end-file reason=eof` を再通知する。
- `P2-EOF-002`: 映像-only 入力でも再生時間が duration へ達した時点で `eof-reached=true`、`pause=true`、`end-file reason=eof` を通知する。
- `P2-WIN-001`: Windows 実ウィンドウでローカル MP4 の映像が連続表示される。
- `P2-WIN-002`: Windows 実ウィンドウで基本シーク後の映像表示が更新される。
- `P2-WIN-003`: 再生前待機・音声-only 再生・停止後に黒画面を present し、前動画のフレームを残さない。

## Phase 3 の検証 ID

- `P3-YTD-001`: `--ytdl-raw-options=extractor-args=youtube:po_token=<値>` を yt-dlp の `--extractor-args` へ展開し、`verbose=` をフラグとして扱える。
- `P3-YTD-002`: yt-dlp `--dump-single-json` の `requested_formats` を映像・音声の分離 `StreamManifest` へ正規化し、トラック別ヘッダ、ルート共通ヘッダ、字幕、期限情報を保持できる。
- `P3-YTD-003`: yt-browser が渡す `--ytdl`、`--ytdl-format`、`ytdl_hook-ytdl_path`、PO Token 用 raw options、`stream-lavf-o-append` を起動状態へ保持できる。
- `P3-DEMUX-001`: 分離音声入力を全量メモリ展開せず、有界 PCM キューとバックプレッシャ付きで逐次 decode できる。
- `P3-HTTP-001`: yt-dlp JSON の HTTP ヘッダを FFmpeg `headers` オプションの CRLF 形式へ変換し、lavf オプションと併用できる。
- `P3-HTTP-002`: ローカル HTTP サーバーへの逐次音声 decode で `User-Agent` とカスタムヘッダが実際の HTTP リクエストへ届く。
- `P3-HTTP-003`: CR/LF を含むヘッダ名・値は FFmpeg へ転送せず、ヘッダインジェクションを防ぐ。
- `P3-SYNC-001`: 分離入力それぞれの `start_time` で映像 PTS を正規化し、音声フレームも target seek 位置未満を除去して仮想音声クロックと同一時間軸でドリフトなく比較できる。
- `P3-RETRY-001`: 解決済み URL のオープンが HTTP 403 相当で失敗したとき、yt-dlp 解決を 1 回だけやり直す。
- `P3-RETRY-002`: HTTP 403 以外の失敗では再解決しない。
- `P3-RETRY-003`: FFmpeg が返す `HTTP error 403 Forbidden` を再解決トリガとして識別できる。
- `P3-RETRY-004`: 再生中 403 の再解決では再読込前の pause 状態を保持する。
- `P3-ERROR-001`: HTTP 403 以外または再解決後のストリームエラーでは再生を停止し、`end-file` の `reason=error` を 1 回送出する。
- `P3-SEEK-001`: シーク完了前は音声シンクが PCM とマスタークロックを消費しない。
- `P3-SEEK-002`: FFmpeg `avformat_seek` の目標へ `start_time` オフセットを加算する。
- `P3-SEEK-003`: シーク中はエラー回収と位置通知を保留し、完了後の目標位置で再解決判定する。
- `P3-SEC-001`: yt-dlp 呼び出しでは `--` でオプション終端を明示し、URL を引数として解釈させない。
- `P3-SEC-002`: yt-dlp 解決結果の映像・音声 URL は HTTP(S) 以外を拒否する。
- `P3-SEC-003`: YouTube URL 判定はホスト境界と `/watch`、`/shorts/`、youtu.be パスを厳密に照合する。
- `P3-CANCEL-001`: 旧世代の `spawn_load` は新世代のキャンセル登録を上書きしない。
- `P3-CANCEL-002`: シャットダウン後の `spawn_load` はキャンセル登録とロード起動を行わない。
- `P3-LOAD-001`: `source_url` と `stream_retry_used` はロード世代更新と同じロック区間で初期化する。
- `P3-FMT-001`: `ytdl-format` を実行時に `set_property` で更新でき、`change-list ytdl-raw-options append verbose=` を次回解決へ反映できる。
- `P3-IPC-001`: YouTube watch URL と `youtu.be` URL の `loadfile` を ytb-player 内部の yt-dlp 解決経路へ振り分け、ローカルファイルや直接メディア URL は従来経路へ残す。
- `P3-YOUTUBE-001`: 実 YouTube 動画で `loadfile` 後に `file-loaded`、duration、time-pos 進行、video-params を確認できる。cookie や PO Token はコマンド実行時の環境だけに留め、リポジトリへ書かない。
- `P3-YOUTUBE-002`: 実 YouTube 動画で `set_property ytdl-format`、現在位置取得、`loadfile <同一 watch URL> ... {"start": <位置>}` の順で画質変更し、現在位置が保持される。
- `P3-YOUTUBE-003`: 実 YouTube の分離映像・音声で PTS 正規化と音声マスタークロックの同期が成立し、再生開始後の time-pos が単調進行する。

## Phase 4 の検証 ID

- `P4-SEEK-001`: 精密シーク後に表示する最初のフレーム誤差が 1 フレーム期間以内である。
- `P4-SPEED-001`: 等速 2 倍の音声出力は入力フレームを 2 倍速で消費し、マスタークロックは入力フレーム単位で進む。
- `P4-SPEED-002`: 0.5 倍速では出力フレーム当たり 0.5 入力フレームだけ消費する。
- `P4-SPEED-003`: 小数の消費位置はコールバック間で持ち越され、長時間再生でドリフトしない。
- `P4-SPEED-004`: `speed` プロパティは 0.1〜16 へクランプされ、起動引数と実行時変更の双方へ適用される。
- `P4-STEP-001`: 一時停止中の `frame-step` / `frame-back-step` は音声を鳴らさず 1 フレーム分だけ前後へ移動し、pause 状態を維持する。
- `P4-STEP-002`: `script-message yb_frame_step` / `yb_frame_back_step` がネイティブのコマ送りへ写像される。
- `P4-STEP-003`: 再生中の `frame-step` は一時停止へ移行してから 1 フレーム進む。
- `P4-BSTEP-001`: decode 済みフレームはフレームキャッシュへ蓄積され、逆コマ送りではキャッシュ命中時にそのフレームを初提示へ使う。
- `P4-BSTEP-002`: キャッシュに無い位置への逆コマ送りはキーフレームへの遡及シークと再デコードで正解フレームを供給し、表示フレーム誤差は 1 フレーム期間以内である。
- `P4-BSTEP-003`: シーク時にフレームキャッシュをクリアし、シーク前の古いフレームを表示しない。
- `P4-CACHE-001`: フレームキャッシュは総バイト数上限を超えるとき最古フレームから eviction し、上限を超えない。
- `P4-CACHE-002`: 単体で上限を超えるフレームはキャッシュしない。
- `P4-CACHE-003`: ルックアップは目標時刻以前で最も近いフレームを返す。
- `P4-LOOP-001`: `ab-loop-a` / `ab-loop-b` を秒数で設定でき、`no` で解除できる。
- `P4-LOOP-002`: A-B ループ区間では B 到達後に A へシークして再生を繰り返す。
- `P4-LOOP-003`: A-B ループ設定は `loadfile` による動画切替で引き継がれず、両端が `no` へ戻る。


## Phase 5 の検証 ID

- `P5-VTT-001`: WebVTT の timestamp、cue 本文、inline tag 除去、HTML entity 復号を仕様どおり解釈できる。
- `P5-VTT-002`: WebVTT ヘッダを欠く入力と表示キューを持たない入力を字幕トラックとして受理しない。
- `P5-VTT-005`: キャンセル済みトークンを持つ字幕読み込みを途中で停止する。
- `P5-PNG-001`: システムフォントで字幕グリフを RGBA フレームへ合成できる。
- `P5-IPC-001`: `track-list` へ WebVTT 字幕だけを載せ、`sid` の `auto` / `no` / 数値切替を IPC から行える。`sid` 切替で `track-list` の選択状態通知も行い、シーク直後 1 回の `screenshot-to-file` が成功し、PNG で字幕あり・切替後・`sid=no` の差分を確認できる。非文字列の描画モードは `invalid parameter` とする。
- `P5-IPC-002`: `quit` 応答を読まず IPC を切断してもプレイヤーが終了する。
- `P5-SHOT-001`: フレームキャッシュ eviction 後も最後に提示した現在フレームを screenshot 用へ引ける。
- `P5-SHOT-002`: 終端保持と長尺フレーム間隔の中間時刻でも screenshot 用フレームを引ける。
- `P5-SID-001`: 同一 URL の再読込では `sid` を維持し、別 URL では `auto` へ戻す。
- `P5-YTD-001`: yt-dlp が同じ言語へ WebVTT と SRV3 を返したとき、Phase 5 では WebVTT だけを選択対象とし、SRV3 を `track-list` へ出さない。

## Phase 6 の検証 ID

- `P6-GEO-001`: mpv geometry 形式 `WxH` と `WxH±x±y` を受理し、空文字を既定配置（640x360 の中央）への解除、不正文字列を `invalid parameter` とする。
- `P6-GEO-002`: 起動引数 `--screen`、`--ontop`、`--border`、`--geometry` を PiP 起動へ使える。
- `P6-IPC-001`: `fullscreen`、`window-maximized`、`geometry`、`ontop`、`border` を `get_property` / `set_property` / `observe_property` で扱える。
- `P6-WIN-001`: Windows 実ウィンドウで PiP 相当の最前面・枠なし・小窓配置と、格子整列で使う右下基準の負座標 geometry が反映される。
- `P6-WIN-002`: Windows 実ウィンドウで最大化・全画面・通常窓の遷移後も映像表示と IPC 制御が継続する。
- `P6-WIN-003`: 映像アスペクトへ合わせて本体が算出した実行時 geometry を、最大化と全画面の解除後に適用できる。
- `P6-WIN-004`: Windows 実ウィンドウで `window-id` が 0 以外の HWND として取得できる。
- `P6-WIN-005`: `window-id` は初期化時に observer 通知へ載る。
- `P6-WIN-006`: IPC 反映待ちでない間に OS / ユーザー操作で変わった最大化・全画面状態を `window-maximized` / `fullscreen` へ同期し、observer へ通知する。
- `P6-WIN-007`: IPC による最大化・全画面更新は未配信の古い OS 状態通知を破棄する。
- `P6-WIN-008`: OS 状態同期は IPC 更新前の古い窓制御 revision では状態を上書きしない。
- `P6-AUD-001`: `audio-device` 実行時変更で出力ストリームだけを再構築し、`AudioClock` の再生位置が巻き戻らない。
- `P6-AUD-002`: `--audio-device=help` の列挙が本体 UI の `'name' (description)` パーサで利用できる。
- `P6-AUD-003`: Windows/WASAPI のデバイス名を mpv 互換の `wasapi/{guid}` 形で列挙し、同じ値で出力先を解釈できる。
- `P6-AUD-004`: 出力デバイスの sample rate が入力と異なるときは線形補間で変換し、`AudioClock` は入力フレーム基準の連続性を保つ。
- `P6-AUD-005`: 出力デバイスが 1 ch のときは複数 ch 入力を平均してダウンミックスする。
- `P6-AUD-006`: 出力デバイスが複数 ch で入力が 1 ch のときは同じ信号を各 ch へ複製する。
- `P6-AUD-007`: 読み込み開始時に設定済み出力デバイスを開けないときは `auto` へ退避し、再生を成立させる。
- `P6-AUD-008`: 実行時切替と元デバイス復帰の双方に失敗したときは `auto` へ退避し、`audio-device` と observer 通知を実状態へ合わせる。
- `P6-AUD-009`: 非 WASAPI デバイスは `<host>/<device-id>` を正規化名とし、引用符と改行を本体 UI の行形式へ使える形へ正規化する。

## Phase 7 の検証 ID

- `P7-HDR-001`: BT.2020 / PQ のメタデータを probe 段階で解釈できる。
- `P7-HDR-002`: BT.2020 / HLG のメタデータを probe 段階で解釈できる。
- `P7-HDR-003`: 同じ HDR 入力について `clip`、`hable`、`bt.2390` のオフスクリーン PNG が方式ごとに異なり、同一方式の再描画では PNG とピクセル列が一致する。
- `P7-HDR-004`: BT.2100 PQ/HLG の HDR surface を format ごとの capabilities から選択し、利用できない環境では Extended sRGB Linear または SDR 変換へ退避する。
- `P7-HDR-005`: HDR 実機での発色・輝度の見た目は自動化できないため未検証とする。
- `P7-HDR-006`: `tone-mapping` と `hdr-compute-peak` を実行時プロパティとして更新でき、未対応方式は `invalid parameter` とする。
- `P7-HDR-007`: Extended sRGB Linear 出力は source peak 正規化を介さず絶対輝度から scRGB 線形値へ変換し、暗部を白飛びさせず高輝度を乗算後にクランプする。
- `P7-HDR-008`: `hdr-compute-peak=no` では静的輝度メタデータまたは 1000nit 既定を使い、実測ピークを使わない。
- `P7-HDR-009`: 実測ピーク輝度は表示フレームごとに保持され、先読みフレームやシーク前フレームの値で現在フレームをトーンマッピングしない。

## Phase 8 の検証 ID

- `P8-HW-001`: `*-copy` 相当の CPU 読み戻し経路では 10bit YUV420 入力を 8bit へ丸めず、16bit 左詰め平面として decode・cache・HDR 測定・GPU upload へ引き渡す。
- `P8-HW-002`: `--hwdec=auto-copy` または個別 `*-copy` 指定で HW device / hwaccel 初期化に失敗したときは、起動失敗とせずソフトウェア decode で再生を継続する。
- `P8-HW-003`: decode thread がドライバ内停止を疑う応答不能に陥っても、停止処理は bounded wait の後に worker thread だけを detach し、seek / 終了処理を indefinite join で塞がない。
- `P8-HW-004`: D3D11VA、NVDEC、Vulkan の実 GPU での初期化成功、ハードウェアフレーム生成、および `av_hwframe_transfer_data` の実転送は、GPU の無い CI / Devin VM では未検証とする。
- `P8-HW-005`: D3D11VA、NVDEC、Vulkan のゼロコピー相互運用は Phase 8 の保証対象外の別実験とし、ゼロコピー系指定は現時点ではソフトウェア decode へ退避する。
- `P8-HW-006`: HW pixel format 候補へ目的のハードウェア形式が含まれない再交渉では decode を失敗させず、FFmpeg の既定選択でソフトウェア形式へ退避する。
- `P8-HW-007`: `libdav1d` のようなソフトウェア実装が先頭にあっても、同じ codec ID の decoder 列挙から HW config を持つ実装を選択する。
- `P8-HW-008`: `TEXTURE_FORMAT_16BIT_NORM` 非対応アダプタでは 9bit 超フレームを上位バイト抽出の 8bit 平面へ退避し、validation error や panic で描画を失敗させない。
- `P8-HW-009`: bounded wait 後に遅延復帰した旧 decode thread は新しいシーク世代の cache、queue、色メタデータを更新しない。join 補助 thread を永久待機させず、ソフトウェア decoder 初期化失敗は panic ではなくエラーとして通知する。
- `P8-HW-010`: 9bit 超 limited range の HDR 実測ピークと GPU 色変換では、8bit 固定ではなく入力 bit 深度の量子化黒点・白点・中心値を使う。16bit 非対応アダプタで 8bit へ退避した場合は退避後の 8bit 量子化として扱う。
- `P8-HW-011`: `zero-copy-experimental` は内部正規名として get/set を往復できる。実行時の `hwdec` 変更は再生中 decoder の即時再オープンではなく次回 `loadfile` から適用する。

