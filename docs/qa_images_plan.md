# QA画像（写真）対応 計画

作成: 2026-08-31 / 前提: `q_and_a_data.json` 264件, `img/ai-icon.svg` のみ既存, `physq` v0.1.9
**本ドキュメントは計画のみ。実装はまだ行わない。**

---

## 0. 要望の整理

1. **写真とASCIIアートの併用** — ASCIIアートは `answer` 内のコードブロックで既に機能。写真は追加対応が必要。
2. **HTMLは埋め込み表示 / physqは選択で外部ビューア起動** — ターミナル内描画（Sixel等）は採用しない。
3. **同一回答に複数枚** — 1レコードに0..N枚。
4. **ライセンスはデフォ同梱（Apache-2.0）、必要に応じ個別指定** — `LICENSE`/`NOTICE` がデフォ、例外のみ上書き。
5. **専用フォルダ** — `img/` はサイト運営用（`img/ai-icon.svg`）。QA由来の写真は別フォルダ。
6. **ローカルでファイル名がごちゃつく→UUIDに正規化、GitHub Actionsで直接push** — 手元は雑な名前で置けばCIがUUIDに直してcommit。

---

## 1. 非スコープ

* 端末内画像描画（Sixel / Kitty / iTerm2 Inline）、CLIP等による画像セマンティック検索、OCRは今回やらない。需要が顕在化してから再計画。
* `electromagnetism.typ` / `phy.typ` の `cetz` 図の自動書き出し連携は別計画（ベクターは本計画の写真とは別系統）。

---

## 2. フォルダ・ファイル構成（提案）

```
physics_notes/
  img/                      # 既存・変更なし（サイトchrome）
    ai-icon.svg
  qa_images/                # 新設 — QA写真専用
    .gitkeep
    licenses.json           # 個別ライセンス上書き（任意）
    <uuid>.jpg              # 実体はUUIDファイル名のみ
    <uuid>.png
    ...
  q_and_a_data.json         # answer内で qa_images/<uuid>.jpg を参照
  scripts/
    build.js                # search_text 生成を拡張
    normalize-images.js     # 新設 — UUID正規化
  docs/
    qa_images_plan.md       # 本ドキュメント
```

**なぜ `qa_images/` か**: `q_and_a_img` / `photos` でも機能は同じだが、`q_and_a_data.json` と同階層で「QAコーパス由来」と即判別できる短い名前を推奨。`img/photos/` に混ぜると `img/` が「UI用なのかQA用なのか」曖昧になり、将来的にQA画像だけを別オリジン（R2等）へ移す際のprefix置換も煩雑になる。`qa_images/licenses.json` と並ぶことでライセンス管理も同所完結。

`.gitignore:38 docs/` は現行で `docs/` 全体をignoreしているが、本計画の生成物はリポジトリ管理対象（`qa_images/`）とローカル計画（`docs/`）を分離するため、`qa_images/` はignoreせず `docs/` はignoreのまま運用する。CIは `qa_images/` のみを監視する。

---

## 3. 記法

`answer` は既に `marked` + `KaTeX` + `DOMPurify` で `mdToSafeHtml` されている（`search.html:2267`, `qa_editor.html:1179`, `search.html:2261 sanitizeHtml`）。**Markdown標準の画像記法をそのまま使う。専用フィールドは作らない。**

```markdown
![回路図: 電池と抵抗](qa_images/3f9a8c1e-...-a1b2.jpg)
本文の続き…

![波形の観測結果](qa_images/7e2d...-c3d4.png)
```

* `alt` は `search_text` に残し、`src` は除去（後述 §5）。
* 1レコードに複数行書けば複数枚（縦積み）。横並びが必要な場合のみ素のHTMLを許容:
  ```html
  <div class="img-row">![](qa_images/a.jpg) ![](qa_images/b.jpg)</div>
  ```
  `DOMPurify` の `USE_PROFILES:{html,svg,svgFilters,mathMl}`（`search.html:2262`）は `div` を許可するためそのまま通る。CSSは `.prose .img-row{display:flex;gap:12px}` を追記すれば対応可（任意）。
* パスは常に `qa_images/<uuid>.<ext>` の相対パスで統一。絶対URLや `../` は使わない。HTMLはPages相対、physqは `Config::file_url`（`physq/src/config.rs:273`）で `DATA_BASE_URL`（`physq/src/config.rs:9`）を前置して `https://raw.githubusercontent.com/.../qa_images/<uuid>.jpg` に解決。

---

## 4. ライセンス

| ケース | ライセンス | 管理場所 |
|--------|-----------|---------|
| デフォルト | `LICENSE` の Apache-2.0（`LICENSE:1`, `NOTICE:1`）が `qa_images/` 配下にも適用 | リポジトリ `LICENSE` |
| 個別例外 | `qa_images/licenses.json` に上書きを記載。未記載はデフォ | `qa_images/licenses.json` |

`qa_images/licenses.json` 例:

```json
{
  "_default": {"license": "Apache-2.0"},
  "3f9a8c1e-1a2b-4c3d-9e8f-a1b2c3d4e5f6.jpg": {"license": "CC BY-SA 4.0", "attribution": "出典: 教科書p42", "url": "https://example.com"},
  "7e2d...-c3d4.png": {"license": "CC BY 4.0", "attribution": "撮影: Igarin"}
}
```

* キーは拡張子込みのUUIDファイル名、値は任意。`_default` は省略可（省略時はApache-2.0）。
* `NOTICE` への追記は不要（Apache-2.0のNOTICEはソース改変時の義務。画像の第三者CCライセンスは `licenses.json` に集約）。
* Web表示時は `licenses.json` をfetchして `<figcaption>` を自動付与するか、最小は `answer` 内で `*出典: ...*` と手書きでも可。physqはDetailペインの画像行にライセンスを灰色で併記する。

`version.json`（`version.json:1`, `scripts/build.js:201 fileManifest`）のハッシュ対象には `qa_images/` を **含める**（2026-08-31 決定 §12-7。画像差し替えを `physq` / Web の `version.json` フェッチで確実に検知するため）。`files` とは分離し `qa_images: {hash,count,total_bytes,avg_bytes,buckets}` として combined hash を持つ（`physq/src/data` が `files` を走査して fetch する設計のため、画像を `files` に混ぜるとバイナリを誤取得する）。

---

## 5. 検索インデックスへの影響

`scripts/build.js:112 buildSearchText` は `questions+answer+description+keywords+synonyms+category` を `stripLatex`（`scripts/build.js:87`）後にkuromojiトークン化している。画像記法をそのまま通すと `![](qa_images/...)` の記号がノイズになるため、**`alt` のみを残す** 堅牢な除去を追加（2026-08-31 決定 §12-3 で強化）:

```js
function stripCodeFences(s){ return s.replace(/```[\s\S]*?```/g,' ').replace(/`[^`]*`/g,' '); }
function stripMarkdownImages(s){ return s.replace(/!\[([^\]]*)\]\(\s*([^\s)]+)(?:\s+"[^"]*")?\s*\)/g, ' $1 '); }
function stripHtmlImages(s){ return s.replace(/<img\b[^>]*>/gi, m => { const alt=(m.match(/alt\s*=\s*(['"])(.*?)\1/i)||[])[2]||''; return ' '+alt+' '; }); }
function stripHtmlImageRows(s){ return s.replace(/<div class="img-row">/g,' ').replace(/<\/div>/g,' '); }
```

適用順: `stripCodeFences` → `stripMarkdownImages` / `stripHtmlImages` → `stripHtmlImageRows` を `cleaned` 生成前に適用。コードブロック内の `![](...)` は無視、`title` 付き `![](url "title")` や `<img alt="...">` の alt も回収する。`src`（UUIDや外部URL）は語彙にしない。`alt` に「回路図」「波形」等の語が入ればBM25/e5のテキスト検索でヒットする。`alt` は任意（空でも可）、`src` は `qa_images/` 相対でも `https://` 外部URLでも許容する（将来の R2 移行を見越し §12-4）。

セマンティック埋め込み（`scripts/build.js:173 passage: ${questions[0]} ${description}`）は `answer` を見ていないため画像の有無で再計算不要。将来「画像内容で検索」が必要になればCLIP等の第三キーを `embeddings.json` に追加する別計画とする。

---

## 6. UUID正規化

### 6.1 正規形

```
^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.[a-z0-9]+$
```

* 小文字UUID + 小文字拡張子。判定は `scripts/q&a_text_importer.gs:90 _isUUID` と同一正規表現を拡張子付きで流用。
* 拡張子は `path.extname` を小文字化して保持（`.JPG→.jpg`）。無拡張はエラー。
* `crypto.randomUUID()`（Node 19+）で生成、衝突時は再生成。

### 6.2 ローカルスクリプト `scripts/normalize-images.js`（新設, Node stdlibのみ）

`scripts/build.js:37 --data` と同様に `__dirname` 基準でCWD非依存。`npm run normalize:images` で実行。

```
0. コードフェンス/インラインコードを一時置換（```...``` / `...` 内の ![]() を誤検出しない）
1. scan qa_images/*.{jpg,jpeg,png,webp,svg,gif}
   - 外部URL（https://, data:, //）は対象外（§12-4 で許容するためリネームしない）
2. oldName -> newUuidName を構築（非UUIDのみ対象、basename が UUID正規形に不一致のもののみ）
   - path.extname を小文字化（.JPG→.jpg）、無拡張は警告
   - fs.renameSync(old, new) 失敗時は renameMap に記録せず後段の JSON 書き換えをスキップ（不整合コミットを作らない）
   - crypto.randomUUID() で生成、衝突時（existsSync）は再生成
   - renameMapに記録
3. load q_and_a_data.json
   for each record.answer:
     - コードフェンス除去後に markdown /!\[([^\]]*)\]\(\s*([^\s)]+)(?:\s+"[^"]*")?\s*\)/g と html /<img\b[^>]*>/gi の両方を走査
     - src が qa_images/ で始まる相対パスのみ対象（https:// 等はスキップ）
     - basename = path.basename(src)
     - if basename in renameMap: src = "qa_images/" + renameMap[basename]
     - 大文字拡張子の正規化もここで（.JPG→.jpg）
4. if qa_images/licenses.json exists: キーも同様にリネーム（外部URLキーは対象外）
5. 変更があれば q_and_a_data.json / licenses.json を書き戻し（JSON.stringify 4-space、事前に JSON.parse 検証）
6. レポート: renamed X files, updated Y refs, orphan files（参照無し）, broken refs（参照先無し）
```

* `--check`（dry-run）フラグでCI検証用に非0終了。
* `q&a_text_importer.gs:82 _generateUUID` / `scripts/build.js:80 normalizeId` と同型の「保存形式に依存しない正規化」を画像にも適用。
* 失敗時の堅牢性: rename 失敗時は警告を出して JSON 書き換えをスキップし、CI はコミットをスキップして次回 push で再試行する。

### 6.3 GitHub Actions — 直接push（要望通り）

`.github/workflows/build.yml`（現行: `q_and_a_data.json`/`scripts/build.js`/`package.json` 変更時に `node scripts/build.js --embed` → `git commit [skip ci]`）に **画像正規化ステップを統合し、直接pushする**。

```yaml
# .github/workflows/build.yml への追記イメージ
on:
  push:
    branches: [master]
    paths:
      - 'q_and_a_data.json'
      - 'qa_images/**'
      - 'qa_images/licenses.json'
      - 'scripts/build.js'
      - 'scripts/normalize-images.js'
      - 'package.json'
  workflow_dispatch:

jobs:
  build:
    runs-on: ubuntu-latest
    permissions: { contents: write }
    steps:
      - uses: actions/checkout@v7
        with: { fetch-depth: 0 } # rebase 用に全履歴取得（shallow だと pull --rebase が失敗）
      - uses: actions/setup-node@v6
        with: { node-version: '24', cache: 'npm' }
      - run: mkdir -p ~/.cache/huggingface/transformers-js
      - uses: actions/cache@v5
        with:
          path: ~/.cache/huggingface/transformers-js
          key: hf-models-${{runner.os}}-e5
      - run: npm ci
      # 1) 画像ファイル名の正規化（存在すれば）。失敗しても後段の統計は継続
      - name: Normalize qa_images filenames
        run: node scripts/normalize-images.js || { echo "::warning::normalize failed, skipping commit"; exit 0; }
      # 1.5) 画像統計（5MB超は警告のみ、reject しない — §12-2）
      - name: Image stats
        run: |
          node -e "
          const fs=require('fs'),p=require('path'),MB=1024*1024,dir='qa_images';
          if(!fs.existsSync(dir)) { console.log('No qa_images dir'); process.exit(0); }
          const files=fs.readdirSync(dir).filter(f=>/\.(jpe?g|png|webp|svg|gif)$/i.test(f));
          let lt3=0,btw=0,gte5=0,total=0;
          files.forEach(f=>{const s=fs.statSync(p.join(dir,f)).size; total+=s; if(s<3*MB)lt3++; else if(s<5*MB)btw++; else gte5++; if(s>=5*MB) console.log('::warning::'+f+' is '+(s/MB).toFixed(1)+'MB (>=5MB)');});
          console.log('Images: '+files.length+' files, avg '+((total/(files.length||1))/MB).toFixed(2)+'MB, <3MB:'+lt3+' 3-5MB:'+btw+' >=5MB:'+gte5+', total '+(total/MB).toFixed(1)+'MB');
          "
      # 2) 既存のsearch_text/embeddings生成（qa_images の combined hash も version.json に含む）
      - run: node scripts/build.js --embed
      - run: ./node_modules/.bin/dirlens -G > dirlens.txt
      - name: Commit and push directly
        run: |
          git config user.name 'github-actions[bot]'
          git config user.email 'github-actions[bot]@users.noreply.github.com'
          git add qa_images q_and_a_data.json qa_images/licenses.json embeddings.json version.json dirlens.txt || true
          git diff --staged --quiet && echo "no changes" && exit 0
          git commit -m 'chore: normalize qa_images and regenerate embeddings [skip ci]'
          git push || { git pull --rebase && git push; }
```

* `permissions: contents: write` は現行 `build.yml:17` と同一。
* `[skip ci]` で再帰トリガを防止（現行と同じ）。
* `fetch-depth: 0` は `pull --rebase` を shallow で失敗させないため。
* `qa_images/**` を `paths` に含めることで、画像だけ追加したpushでも正規化が走る。
* 統計ステップは `0<=x<3 / 3<=x<5 / 5<=x (MB)` の枚数と平均を出力し、5MB超は `::warning::` のみで reject しない（§12-2）。
* `version.json` の `qa_images` は `files` と分離した combined hash（§12-7）で、LFSは使わない（§12-7）。
* 競合対策: `git push` 失敗時は `git pull --rebase && git push` を1回リトライ（同時push時のみ）。
* ローカル編集フロー: 手元では `photo_001.jpg` のような雑な名前で `qa_images/` に置き、`answer` に `![](qa_images/photo_001.jpg)` と書いてpushするだけで、CIが `qa_images/<uuid>.jpg` にリネームし `q_and_a_data.json` 内参照も書き換えて再pushする。次回 `git pull` で手元もUUIDに追従。
* UUID化失敗時は `normalize-images.js` が JSON を書き換えず、CI はコミットをスキップして次回 push で再試行する（§12-3）。

> **PRを挟まない理由**: 要望通り「直接push」。画像リネームは機械的でレビュー不要、かつ `q_and_a_data.json` 内参照の同時書き換えが必須のため、PRに分けると `answer` と実体の不整合期間が生じる。

---

## 7. Web表示（`search.html` / `qa_editor.html` / `debug_search.html`）

* `mdToSafeHtml`（`search.html:2267`, `qa_editor.html:1179`）は変更不要。`marked` が `![](...)` を `<img>` にし、`DOMPurify.sanitize`（`search.html:2261`, `qa_editor.html:1174`）の `USE_PROFILES:{html,svg,svgFilters,mathMl}` が `img[src,alt]` を許可する。
* 検証として `scripts/tests/html_stress.js` にケース追加: `![](javascript:alert(1))` / `![](data:text/html,...)` が無害化されること、`$` を含むaltでも `formatMath`（`search.html:2272`）が壊れないこと。
* 軽微な改善（任意）:
  * `marked` の `renderer.image` をオーバーライドして `loading="lazy"` を付与（`DOMPurify` 側で `ADD_ATTR:['loading']` が必要か要検証）。
  * `.prose img`（`search.html:800`, `qa_editor.html:848`）は既に `max-width:100%; display:block; margin:1em auto`。複数枚の横並び用に `.prose .img-row{display:flex;gap:12px;flex-wrap:wrap}` を追記。
  * `onerror` でプレースホルダ表示（任意）。
* `qa_editor.html` のプレビューは `mdToSafeHtml` を通すため追加コード不要。編集補助の「画像挿入」ボタンは低優先（§12-8）。置く場合はカーソル位置に `![](qa_images/)` テンプレを挿入するのみで、ファイル書き込みはしない（`textarea.setRangeText`）。

---

## 8. physq（Rust TUI）

### 8.1 依存

`physq/Cargo.toml:8` に `open = "5"` を追加（`open`/`xdg-open`/`cmd /c start` をラップ、Windows対応で `ratatui+crossterm` 方針と一致）。

### 8.2 パース

新 `physq/src/image.rs` または `physq/src/model.rs:106` 近傍に:

```rust
pub fn extract_images(answer: &str) -> Vec<(String,String)> // (alt, src)
```

コードフェンス除去後に markdown `!\[([^\]]*)\]\(\s*([^\s)]+)(?:\s+"[^"]*")?\s*\)` と html `<img ...>` の両方を抽出。`alt` は任意、外部URL（`https://`）も許容しそのまま保持（§12-4）。`qa_images/` 相対のみ UUID 正規化の対象。

### 8.3 表示

`physq/src/tui/mod.rs:2129 detail_lines` を拡張:

* `LineBuilder` に `image_rows: Vec<usize>` と `image_targets: Vec<String>` を追加（`related_rows` と同型、`physq/src/tui/mod.rs:2276` 参照）。
* `record.answer.lines()` を走査し、画像行は:
  ```
  Line::from(vec![Span::styled("🖼 ", dim), Span::styled(alt, cyan_underlined), Span::raw(format!("  ({})", src))])
  ```
  として `push_image`、それ以外は既存通り `Line::raw`。
* `draw_detail`（`physq/src/tui/mod.rs:2307`）で `image_row_targets` を `row_targets` と同様に構築し `app.image_row_targets` に保持。

### 8.4 操作

* `PaneFocus` を `Results | Related | Image` に拡張（§12-6）。`toggle_related_focus` を `Detail 内 Tab 循環` に変更: `Results → Related (count>0) → Image (count>0) → Results`。
* `handle_mouse`（`physq/src/tui/mod.rs:1423`）と `handle_related_focus_key` と同型の `handle_image_focus_key` を追加。`related` / `image` は別ベクタ（`detail_row_targets` と分離）で管理し誤ジャンプを防止。
* `Enter` はフォーカスで分岐: `Related` なら `jump_to_related`（既存）、`Image` なら `open_url`。
* ショートカット `o` を「画像を開く」に割当（`Image` フォーカス時、マウス無しでも到達可能）。
* `fn open_url(url: &str)` は `open::that(url).or_else(|_| warnings.push(...))`。URLは相対なら `config.file_url(src)`（`physq/src/config.rs:273`）で解決、絶対httpならそのまま（§12-4）。失敗時は `warnings` に `⚠ 画像を開けませんでした: {url}`。

### 8.5 非TUI

`physq/src/cli.rs` の `--plain` 出力では `alt | url` を1行ずつ追記。

---

## 9. 検証計画

* **HTML**: `npm run test:html` + 新ケース（正常画像が `<img src="qa_images/...">` で描画、`javascript:`/`data:` が除去、`$$` と `![]()` 共存）。
* **データ**: `npm run test:data` + `node scripts/build.js` 後に `search_text` が `alt` を含みURLを含まないこと。`node scripts/normalize-images.js --check` が非UUIDを検出。
* **画像正規化**: `qa_images/` に `IMG_1234.JPG` を置いて `node scripts/normalize-images.js` を実行し、ファイル名がUUIDに変わり `q_and_a_data.json` 内参照も追従すること。orphan/brokenのレポートが出ること。
* **CI**: `qa_images/photo_001.jpg` を雑な名前でpush → ActionsがUUIDにリネームして `[skip ci]` で再push → 次回pullで手元が追従すること。
* **physq**: `cargo test` + `extract_images` 単体テスト（複数画像、空alt、相対/絶対URL）+ 手動TUIで `o`/`Enter` が外部ビューアを起動すること。

---

## 10. リスクと対策

* **リポジトリ肥大化**: 現行 `q_and_a_data.json` 894KB / `embeddings.json` 8.2MB に対し写真数十枚で数十MBになる。WebP推奨を `qa_images/README.md` で規約化するが強制しない（§12-2）。CIで `0<=x<3 / 3<=x<5 / 5<=x (MB)` の統計と平均を出力し、5MB超は `::warning::` のみ。
* **競合push**: 同時pushでCIの `git push` が失敗する → `fetch-depth: 0` で `git pull --rebase && git push` を1回リトライ（shallow だと失敗するため）。
* **XSS**: `src` に `"` や `)` を含む不正入力 → `html_stress.js` のストレステストで担保。`DOMPurify`（`search.html:2261`）が `javascript:` / `data:text/html` を落とすことを確認。
* **UUID化失敗**: `normalize-images.js` が rename に失敗した場合は `q_and_a_data.json` を書き換えず、CIはコミットをスキップして次回 push で再試行（§12-3）。
* **外部URL許容**: §12-4 で `https://` 等も許容するため、将来の R2 移行時もパス置換で対応可能。相対/絶対の判定は `config.file_url`（`physq/src/config.rs:273`）と `search.html` の相対解決で分岐。
* **フォーカス競合**: `related` と `image` で `detail_row_targets` を共有すると誤ジャンプ → 別ベクタに分離。`Tab` は `Related` と `Image` を順に循環（§12-6）。
* **キャッシュ不整合**: 画像更新を `version.json:qa_images.hash` の combined hash で検知（§12-7）。LFSは使わない。
* **ライセンス漏れ**: 第三者画像を `licenses.json` に書き忘れる → CIで `qa_images/` 内ファイルのうち `licenses.json` 未記載を警告（Apache-2.0扱いである旨をログ出力）。自動付与は後で B/C を選択（§12-5 は MVP では手書き運用）。

---

## 11. 実装順序（推奨）

1. `qa_images/.gitkeep` + `qa_images/licenses.json` + `scripts/normalize-images.js` + `package.json:scripts` に `normalize:images`
2. `scripts/build.js` の `stripMarkdownImages` と `search_text` テスト
3. `search.html`/`qa_editor.html` の検証と `.prose .img-row` CSS（軽微）
4. `physq` の `extract_images` + `open` クレート + `detail_lines`/`handle_mouse`/キーハンドラ
5. `.github/workflows/build.yml` への画像正規化ステップ統合（直接push）+ `README.md`/`qa_images/README.md` の運用ドキュメント

この順序なら、写真1枚を `qa_images/` に雑な名前で置き `answer` に `![](qa_images/photo_001.jpg)` と書いてpushするだけで、CIがUUIDに直して再pushし、HTML埋め込みとphysq外部オープンの両方が即動作する。

---

## 12. 決定事項（2026-08-31 追加協議）

本節は上記計画に対する追加決定を集約したもの。矛盾する場合は本節が優先する。

1. **docs は ignore のまま** — 計画書はローカル参照用、コミット対象外（`.gitignore:38 docs/` 維持）。
2. **画像サイズ**: 5MB超は警告のみ（reject しない）。CI で `0<=x<3MB / 3<=x<5MB / 5MB<=` の枚数と平均サイズを統計出力（`Image stats` ステップ）。将来的な自動圧縮は別計画。
3. **抽出の堅牢性**: コードフェンス/インラインコード内の `![]()` は無視、`title` 付き `![](url "title")` と `<img>` の両方に対応。外部URL（`https://`、`data:` 等）は許容し `normalize-images.js` のリネーム対象外。CI の UUID 化失敗時は `q_and_a_data.json` を書き換えずコミットをスキップして次回リトライ。
4. **alt 任意、URL制限なし** — 将来の別オリジン（R2等）移行を見据え外部URLも有効。`alt` が空でも検索インデックス上の問題はない（ヒットしないだけ）。
5. **ライセンス自動表示は C（ビルド時埋め込み）で採用** — 2026-08-31 決定。MVPは `answer` 内での手書き `*出典: ...*` 運用から開始するが、自動化は C で行う。`scripts/build.js` が `qa_images/licenses.json` を読み、各レコードに `image_licenses: { "qa_images/<uuid>.jpg": {license, attribution, url} }` として注入する方式（推奨形。`answer` 本文は書き換えず、表示側は埋め込まれたフィールドを `<figcaption>` / Detail 灰色併記に使う）。B（ランタイム fetch）は不採用。外部URLの画像のライセンスは `licenses.json` の対象外とし、手書きで運用する（本項 5 の「外部URLは手書き」決定）。
6. **Tab 循環**: Detail 内で `Related` と `Image` の両方を `Tab` で順に選択可能（`Results → Related → Image → Results`）。`PaneFocus` を3値に拡張し、別ベクタで管理。
7. **LFSなし**。画像も `version.json` のハッシュ対象に含める（`version.json:qa_images.hash` として `files` と分離、combined hash + count/total/buckets/avg。`physq` は hash 変化で更新を検知）。`schema_version` は `3→4` に bump する（2026-08-31 決定）。理由: 画像差し替えを `answer` 変更なしでも検知する必要があるため。
8. **qa_editor.html 挿入ボタンは低優先**。実装するならカーソル位置に `![](qa_images/)` テンプレを挿入するのみ（`textarea.setRangeText`）、ファイル書き込みはしない。

### 補足: ライセンス自動表示 B/C の違い（C を採用）

|  | B: ランタイム fetch（不採用） | **C: ビルド時埋め込み（採用）** |
|---|---|---|
| 仕組み | `search.html` / `physq` が表示時に `fetch('qa_images/licenses.json')` して `<figcaption>` を付与 | `scripts/build.js` が `licenses.json` を読み `q_and_a_data.json` に注入。表示時は fetch 不要 |
| ネットワーク | +1 リクエスト（オフライン時は取得失敗） | 追加リクエストなし（`q_and_a_data.json` に含まれるためオフライン耐性が高い） |
| データサイズ | `q_and_a_data.json` は肥大化しない | `q_and_a_data.json` がライセンス分だけ肥大化（数十文字/件） |
| 更新反映 | `licenses.json` 単独更新で即反映 | `q_and_a_data.json` 更新として一括検知（`version.json:files.q_and_a_data.json.hash` で一括） |
| 実装箇所 | 表示側（`search.html:2328` 周辺、`physq/src/tui/mod.rs:2129`） | ビルド側（`scripts/build.js`）の1箇所で完結 |
| 判定 | 頻繁に `licenses.json` のみを更新したい場合に有利だが、現行の「`q_and_a_data.json` が唯一の真実」方針とオフライン耐性を優先し不採用 | **採用** — データフローを一本化し、オフライン/キャッシュを最優先 |

**決定理由**: 現行アーキテクチャ（`CLAUDE.md` data flow）は `q_and_a_data.json` を唯一の真実とし `version.json` で一括ハッシュ管理する方針。C はこの方針と整合し、表示側の追加 fetch や分岐を増やさずに済むため。
