# YNDenc

「つんでれんこ」の思想を継承したモダンなエンコーダーツール。
複雑なエンコード知識や投稿サイトの仕様を隠蔽し、ドラッグ＆ドロップと最小限の選択だけで「ラクして綺麗に」ニコニコ動画へ投稿できる動画を作る。

- 外部ツールは `ffprobe`（入力解析）＋ `ffmpeg`（前処理・エンコード・MUX）の2バイナリのみ
- GUI（Tauri: Rust + 軽量Webフロントエンド）と CLI が同じ Rust コアを共有
- 仕様書: [docs/spec.md](docs/spec.md)（公式仕様との照合メモ: [docs/niconico-spec-notes.md](docs/niconico-spec-notes.md)）

## できること（MVP）

- 動画のドラッグ＆ドロップ、映像＋音声の同時ドロップによる**音声差し替え**
- 質問レベル切替: おまかせ（すこし）／こだわり（ふつう）／詳細（おおい）
- ニコニコ公式推奨準拠の自動判定: H.264 High / yuv420p / BT.709 / CABAC、元のfpsを維持してCFR化（60fps超は整数で割る）、推奨解像度1920x1080（縦長1080x1920）以下へ自動縮小、Closed GOP 5秒、AAC-LC 2ch 192kbps、48kHz超はダウンサンプル
- **投稿区分の判定表示**: 作った動画がショート投稿できるか通常投稿になるかを理由付きで表示し、サーバーで生成される画質・音質も予測。9:16パディングでのショート化にも対応
- 長尺で6GBを超える場合の映像ビットレート自動キャップ
- VFR入力の自動CFR化、HDR入力のBT.709 SDRトーンマップ（zscale入りffmpegが必要）
- 進捗バー・残り時間・速度表示、ログ、キャンセル（不完全な出力は自動削除）
- 日本語・スペース・絵文字を含むパス対応（シェルを介さず引数配列で起動）
- CLI: `yandenc-cli input.mp4 [audio.wav]`、`user_setting.toml` で質問スキップ

## 構成

```
crates/yndenc-core/   解析・プリセット解決・コマンド生成・進捗パース（GUI/CLI共通）
crates/yndenc-cli/    CLI（yandenc-cli）
src-tauri/            Tauri バックエンド
src/                  フロントエンド（バニラ HTML/CSS/JS、ビルド不要）
docs/spec.md          プロジェクト仕様書 v0.1
```

## 開発

前提: Rust、Node.js、`ffmpeg` / `ffprobe`（PATH上、または実行ファイルと同じフォルダ。
`FFMPEG_PATH` / `FFPROBE_PATH` 環境変数でも指定可）。

```sh
# コア＋CLIのテスト（WebViewライブラリ不要）
cargo test --workspace

# CLIを試す
cargo run -p yndenc-cli -- input.mp4
cargo run -p yndenc-cli -- input.mp4 voice.wav --preset quality --height 720

# GUI（初回のみアイコン生成と依存取得）
npm install
npm run tauri icon src-tauri/icons/icon.png   # 各OS用アイコン生成
npm run dev
npm run build
```

CLI設定は [user_setting.toml.example](user_setting.toml.example) を `user_setting.toml` にコピーして編集する。

## クレジット・ライセンス

- 思想の元ネタ: [つんでれんこ（窓屋）](https://tdenc.com/tdenc/) へのリスペクトを込めて
- エンコードには [FFmpeg](https://ffmpeg.org/) を使用します。配布時は同梱するffmpegビルドのライセンス表記に従ってください
- 本体は MIT License
