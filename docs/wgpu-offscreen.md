# wgpu オフスクリーン描画の所有方針

Phase 0 では wgpu の device と queue をオフスクリーン変換パイプラインの内部で所有する。
surface は作らず、YUV420P の 3 平面テクスチャを入力にして RGBA8 テクスチャへ描画する。
描画結果は 256 バイト境界に揃えた staging buffer へコピーし、CPU 側で padding を除去する。

## Phase 0 の構成

1. Y 平面、U 平面、V 平面をそれぞれ `R8Unorm` テクスチャへ書き込む。
2. fragment shader で BT.601 limited range の YUV から RGB へ変換する。
3. fullscreen triangle で出力テクスチャへ描画する。
4. `copy_texture_to_buffer` で CPU readback する。
5. 代表ピクセルをテストで比較する。

device/queue 所有の起点は render ドメインである。
IPC、decode、将来の winit ウィンドウ管理は device/queue を直接作らない。

## Phase 2 で比較する surface 所有方針

| 論点 | オフスクリーン中心案 | surface 中心案 |
| --- | --- | --- |
| device/queue の寿命 | renderer オブジェクトが保持し、surface 有無と独立する。 | window が renderer へ surface 作成要求を出し、renderer が device/queue を共有する。 |
| オフスクリーン描画 | 常時利用でき、スクリーンショット実装と一致する。 | surface がなくても使えるよう別経路が必要になる。 |
| ウィンドウ再構成 | surface だけ作り直せばよい。 | device/queue の利用中参照を整理し直す必要がある。 |
| 所有境界 | render が device/queue、window が surface を持つ。 | window lifecycle が render 初期化へ侵入しやすい。 |
| HDR 対応 | output texture だけでなく surface format 交渉が必要になる。 | surface 交渉を最初に通るため検証しやすい。 |

Phase 2 の比較では surface の所有を window 側へ置く場合でも device/queue の所有を render 側へ残せるかを最初に確認する。
winit の再作成イベント、Windows のウィンドウ破棄、HDR 出力 format 交渉が所有境界を壊す主な候補である。

## CI におけるソフトウェア描画

Ubuntu CI は headless 環境を前提にし、wgpu fallback adapter と Lavapipe を使う。
Windows CI は Direct3D 12 または利用可能なソフトウェア fallback を使う。
GPU 機種差を Phase 0 の正確な色評価へ混入させないため、許容誤差を設けて代表ピクセルを比較する。


## Phase 2 の採用構成

Phase 2 では **オフスクリーン中心案** を採用する。
device/queue は `render` ドメインの `GpuYuvRenderer` が所有し、surface の有無や再構成から独立させる。
winit イベントループ側の `window` ドメインは `Window` と `Surface` を所有し、present だけをイベントループ上で行う。
`GpuYuvRenderer::new_for_surface` は device/queue を surface 互換性の確認に使うが、surface 自体の所有権は受け取らない。

この構成を採用した理由は、Phase 0 のオフスクリーン readback 検証と同じ renderer を headless CI と実ウィンドウの双方で使えること、surface の `Outdated`/`Lost` を window 側で再 configure しても device/queue の寿命を維持できることである。

## 却下した構成

**surface 中心案**は却下する。
この案では window lifecycle が renderer 初期化へ侵入し、Windows のウィンドウ破棄や再作成時に surface 参照と device/queue 共有の順序を結び直す必要がある。
Phase 2 の実装では surface を `Arc<Window>` から安全に作成できるため、window が surface を所有し続けても render が device/queue を所有できる。
したがって、HDR format 交渉がしやすいという利点より、オフスクリーン検証との共有と再構成時の所有境界の単純さを優先する。
