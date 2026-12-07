# Gate 0 Day 1: Google Colab（CPU）＋ Google Drive 1 TB 1県ビルド＆実測

専用の全国ビルド用 Linux 機（[02 §3.3](../../docs/specs/02-architecture-and-stack.md#33-日本全国一括リリース生成専用-linux--windows-wsl2-環境)）を用意する前に、Google Colab の CPU ランタイム上で **小さい 1 県（既定: 香川県）** の Valhalla タイル生成と経路 1 本引出しを通し、工程ごとの **所要時間・ピーク RSS・ローカル一時領域ピーク・Google Drive 退避量** を実測するための Notebook と再現スクリプトです（参照: [02 §3.4](../../docs/specs/02-architecture-and-stack.md#34-google-colab-と-google-drive-の使い方暫定)、[07 §3.1](../../docs/specs/07-parameters-and-poc-gates.md#31-poc-着手順序統合日程表14-日間)）。

## スコープ（含めるもの／含めないもの）

- **含めるもの**:
  - 公開の固定版 PBF 取得（既定: Geofabrik 永久アーカイブ `shikoku-260101.osm.pbf` から香川県を固定 BBOX で切り出し）と SHA-256 記録
  - 固定版 Valhalla（`Rallista/valhalla-mobile 0.6.2` 固定 commit `e2f017b16080f49203de245a211b09efab09cf72` = tag `3.6.3`）の 1 スクリプト導入
  - `/content` ローカル SSD でのタイル生成、固定 OD（高松駅 → 丸亀城）での経路 1 本引出し
  - 各工程の所要時間・ピーク RSS（`/usr/bin/time -v`）・ローカル一時領域ピーク・Drive 退避量の分離計測と JSON / Markdown レポート出力
  - Google Drive 1 TB への入力 PBF・工程別 `.tar` 成果物・ログ退避（Drive 未マウント時は自動スキップ）
- **含めないもの**:
  - 日本全国 47 都道府県の一括リリース生成（専用 Linux + 固定 Docker で実施）
  - Gate 2 の「同一入力からの SHA-256 再現性」判定（Colab は Docker 非対応・ランタイム構成非保証のため）
  - 課金ランタイム（GPU/TPU）を必須とする設定
  - 生成したタイルや PBF 等の大容量成果物の GitHub コミット・公開

## ファイル一覧

| ファイル | 役割 |
|---|---|
| [gate0_one_prefecture.ipynb](gate0_one_prefecture.ipynb) | Colab 上で「すべて実行」するだけで完結する 1 県実測 Notebook |
| [setup_valhalla.sh](setup_valhalla.sh) | Colab 切断後も同一手順で再構築できる 1 本のセットアップスクリプト |
| [run_prefecture_bench.py](run_prefecture_bench.py) | 取得 → 導入 → タイル生成 → 経路 1 本 → Drive 退避 → 集計を行う実行 CLI |
| [bench_metrics.py](bench_metrics.py) | `/usr/bin/time -v` 解析、ローカル一時ディスク監視、SHA-256、tar 退避、レポート生成 |
| [test_colab_bench.py](test_colab_bench.py) | macOS / Ubuntu CI で実行できる標準ライブラリ単体テスト |

## クイックスタート（Google Colab）

1. Google Colab で [gate0_one_prefecture.ipynb](gate0_one_prefecture.ipynb) を開き、ランタイムを **CPU** に設定します。
2. 必要に応じてセル 1 の `DRIVE_ROOT`（退避先パス）や `VALHALLA_INSTALL_MODE` を確認します。
3. メニューから **「ランタイム → すべて実行」** を押します。
   - Drive マウント許可ダイアログが出ない／キャンセルした場合でも、Drive 退避セルを自動スキップして `/content` ローカルのみで完走します。

CLI で直接実行する場合（Colab ターミナルまたは Linux ホスト）：

```sh
python3 pipeline/colab/run_prefecture_bench.py \
  --preset kagawa \
  --work-dir /content/slmorllm-gate0 \
  --drive-root /content/drive/MyDrive/SLMorLLM/gate0-colab \
  --cleanup-local
```

## 入力データと Valhalla 固定版

- **入力 PBF 出典**: OpenStreetMap / Geofabrik 永久スナップショット
  - URL: `https://download.geofabrik.de/asia/japan/shikoku/shikoku-260101.osm.pbf`（日次スナップショットと異なり年次 1 月 1 日版は恒久保持）
  - ライセンス: ODbL 1.0（© OpenStreetMap contributors）
  - 既定プリセット `kagawa` は `osmium extract --bbox 133.44,34.00,134.45,34.57` で香川県を切り出し、元 PBF と作業 PBF の両方の SHA-256 を記録します（`--preset shikoku` で四国 4 県そのままも指定可）。
- **Valhalla 固定版**:
  - 基準 commit: `e2f017b16080f49203de245a211b09efab09cf72`（Valhalla tag `3.6.3`、`Rallista/valhalla-mobile 0.6.2` と一致）
  - `VALHALLA_INSTALL_MODE=auto`（既定）: まず同一タグの公式バイナリ wheel `pyvalhalla==3.6.3`（`manylinux_2_28_x86_64`）を導入し、利用できない環境では同 commit から CMake/Ninja でソースビルドします。
  - `VALHALLA_INSTALL_MODE=source`: 明示的に commit `e2f017b16080f49203de245a211b09efab09cf72` をソースビルドします。Drive がマウントされていればコンパイル済みバイナリ `.tar.gz` を `<DRIVE_ROOT>/cache/` に保存し、切断後の再実行時に再利用します。
- **固定経路 1 本テスト（`route_smoke`）**:
  - 出発地: 高松駅 (`34.350781, 134.046472`)
  - 到着地: 丸亀城 (`34.286280, 133.800020`)
  - 条件: `costing=auto`, `units=kilometers`

## 無料版 Colab vs Colab Pro（High-RAM）での注意点

| 観点 | 無料版 Colab（CPU 既定） | Colab Pro（High-RAM CPU） |
|---|---|---|
| **RAM 目安** | 約 12.7 GiB | 約 51 GiB |
| **ローカル `/content` 空き** | 約 70〜100 GiB（変動あり） | 約 100〜225 GiB（変動あり） |
| **Valhalla 導入の推奨** | `auto`（`pyvalhalla==3.6.3` wheel）推奨。`source` ビルド時は OOM 防止のため `setup_valhalla.sh` が並列数を自動 `-j1` に制限するため時間がかかります | `auto` / `source` どちらも安定。`source` 時も最大 `-j4` で短縮可能 |
| **セッション切断対策** | アイドル切断・最大稼働時間に注意。工程完了ごとに `.tar` を Drive へ退避し、次回は `inputs/`・`cache/` を再利用 | 同様（ランタイム破棄時に `/content` は消えるため必ず Drive 退避を確認） |
| **対象地域の上限目安** | 1 県（香川など小〜中規模県）〜四国規模 | 中〜大規模県や複数県の試験まで拡張可（全国一括は不可） |

## Google Drive 1 TB の退避先構成

ビルド中の中間ファイルは必ず `/content` ローカル SSD（`WORK_DIR`）に置きます。`run_prefecture_bench.py` と `setup_valhalla.sh` は、誤って `/content/drive/...` を作業領域に指定した場合にエラーで停止します。

Drive 側（`DRIVE_ROOT`、既定 `/content/drive/MyDrive/SLMorLLM/gate0-colab`）は以下の 3 役割（＋任意キャッシュ）に分離します：

```text
<DRIVE_ROOT>/
├── inputs/                    # (1) 入力 PBF の置き場（再実行時はここから /content へコピーして再利用）
│   ├── shikoku-260101.osm.pbf
│   └── kagawa-260101.osm.pbf
├── artifacts/<RUN_ID>/        # (2) 工程ごとの区切り成果物（大量の小ファイルを 1 本の .tar にまとめて退避）
│   ├── valhalla_tiles.tar     #     Valhalla タイル + valhalla.json
│   └── route_smoke.tar        #     固定 OD リクエスト + 応答 + サマリー
├── logs/<RUN_ID>/             # (3) ログ・レポートの退避先
│   ├── benchmark_report.json  #     機械可読な完全実測レポート
│   ├── benchmark_report.md    #     Markdown 表レポート
│   └── logs.tar               #     各工程の stdout / stderr / `/usr/bin/time -v` 生ログ一式
└── cache/                     # (任意) source ビルド時のコンパイル済み Valhalla バイナリキャッシュ
```

`--cleanup-local`（Notebook 既定 ON）を有効にすると、Drive 退避完了後に `/content` 側の中間ディレクトリ（展開タイル・PBF 作業コピー・ソースビルド中間物）を整理し、レポートのみをローカルに残します。

## 出力レポートの見方

実行完了後、`benchmark_report.json` と `benchmark_report.md` が生成されます。全国ビルド機（[02 §3.3](../../docs/specs/02-architecture-and-stack.md#33-日本全国一括リリース生成専用-linux--windows-wsl2-環境)）のスペック見積もりでは、特に以下の分離指標を確認します：

- **`environment`**: OS・CPU・RAM・`/content` 空き容量・Docker 可否・ツール版（Valhalla commit/version・`osmium`・主要 dpkg）。Docker を使えない Colab の再現証跡になります。
- **`stages[].peak_rss_bytes`**: `/usr/bin/time -v` 由来の工程ピーク RSS。全国 PBF（約 2.57 GB）へ外挿した際の必要 RAM（32 GB vs 64 GB）の判断材料になります。
- **`stages[].local_temp_peak_bytes`**: 工程実行中にローカル `/content` が膨らんだ一時ディスク使用量のピーク。専用機の NVMe scratch 空き容量（150 GB vs 300 GB）の見積もり材料になります。
- **`stages[].drive_archived_bytes`**: 工程完了後に Drive へ `.tar` / PBF として退避した確定容量。長期保管・転送量・R2 配布規模の見積もり材料になります。
- **`input_pbf` / `artifacts`**: 入力 PBF および出力 `.tar` の全 SHA-256。
- **`post_hooks`**: 既定は `skipped` 記録。`--planetiler-jar` を渡すと PMTiles 生成も同一形式で計測できます（属性 sidecar のバイナリ仕様正本は [sidecar-format.md](../packs/sidecar-format.md)）。

## ローカル検証（macOS / CI Ubuntu）

```sh
python3 -m unittest discover -s pipeline/colab -p 'test_*.py' -v
python3 -m py_compile pipeline/colab/bench_metrics.py pipeline/colab/run_prefecture_bench.py pipeline/colab/test_colab_bench.py
bash -n pipeline/colab/setup_valhalla.sh
make verify
```
