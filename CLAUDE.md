# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this repo is

松本深志高校 physics notes site: a hand-maintained Q&A corpus, a client-side hybrid search
engine over it (BM25 + semantic e5), Typst-authored physics notes (PDF), and `physq` — a
Rust terminal client for the same search corpus. There is no server; everything published is
static (GitHub Pages) or a downloadable binary.

**Subproject:** [physq/CLAUDE.md](physq/CLAUDE.md) has the full spec for the Rust CLI —
locked tech decisions, ranking-parity math, cache layout, etc. Read it before touching
anything under `physq/`. This file covers the rest of the repo and how the pieces connect.

## Data flow (the core architecture)

```
Google Sheet ──(q&a_text_importer.gs, Apps Script)──> q_and_a_data.json (repo root)
                                                              │
                                                    scripts/build.js
                                                    (kuromoji tokenize, e5 embed)
                                                              │
                              ┌───────────────────────────────┼───────────────────────────┐
                              ▼                               ▼                           ▼
                    q_and_a_data.json                embeddings.json               version.json
                    (adds `search_text`)              ({"small":{id:vec},          (hash/size per file
                                                        "large":{id:vec}})          + tokenizer/model tags)
                              │                               │                           │
                              └───────────────┬───────────────┴───────────────────────────┘
                                               ▼
                              search.html (browser, BM25+e5+RRF)   physq (Rust, fetches same 3 files)
```

`q_and_a_data.json` is authored via the Google Sheet, exported/synced through
`scripts/q&a_text_importer.gs`, then committed to the repo. **`search_text` and
`embeddings.json` are generated, not hand-edited** — `scripts/build.js` derives them from the
corpus (kuromoji tokenization + LaTeX stripping for `search_text`; `multilingual-e5-small`/
`large` via `@xenova/transformers` for embeddings). The "Build JSON" GitHub Actions workflow
(`.github/workflows/build.yml`) re-runs `build.js --embed` on every push to `master` that
touches `q_and_a_data.json` / `scripts/build.js` / `package.json`, then commits the
regenerated `embeddings.json`, `version.json`, and `dirlens.txt` back with `[skip ci]`.

`search.html` and `physq` are two independent readers of that same generated output — neither
recomputes embeddings or re-tokenizes the corpus. If you change `search_text` generation or
the embedding recipe in `build.js`, both consumers' ranking shifts; check
`physq/scripts/parity_check.js` (runs the real `search.html` scoring functions against fixed
vectors) and `physq/src/real_data_tests.rs` before assuming parity still holds.

## Commands

```sh
npm install                    # kuromoji + @xenova/transformers, for the build pipeline
npm run build                  # scripts/build.js — regenerate search_text only
npm run build:embed            # + regenerate embeddings.json (slow: loads e5 models)
npm run build:embed-only       # embeddings.json only, skip search_text regen
node scripts/build.js --data <path>  # search_text regen on a working copy (self-improve
                               # loop); never touches embeddings.json / version.json
npm run normalize:images       # rename qa_images/* to <uuid>.<ext> + rewrite refs in JSON
npm run normalize:images:check # dry-run; non-zero exit if a non-UUID image name exists
```

### Tests

```sh
npm test                       # scripts/tests/run_all.js — full strict suite, mirrors CI
npm run test:html              # html_syntax.js (inline-script parse, SRI, required ids) + html_stress.js
npm run test:data              # data_check.js (schema, embeddings coverage, version.json hashes,
                               # search_text determinism) + physq/scripts/parity_check.js
npm run test:qa-images         # normalize --check + qa_images_stress.js + data_check.js
npm run test:physq             # cargo fmt/clippy/test + binary stress (run_physq.js)
node scripts/tests/html_syntax.js    # run a single phase directly; each script is standalone
```

`.github/workflows/test.yml` runs on every push/PR (html / data / qa-images / build / physq
matrix in parallel, aggregated by a `gate` job — that's the required check). `html_stress.js`
extracts and executes the **real** scoring functions out of `search.html` (via
`scripts/tests/_extract.js`), so renaming or restructuring those functions breaks the tests.
`test.yml` also greps `search.html`/`qa_editor.html` for image-sanitizer hardening
(fail-closed XSS invariants) — don't weaken `sanitizeHtml`/`mdToSafeHtml` paths.

## Search self-improvement loop (`scripts/self_improve.py`)

LM Studio (local LLM, OpenAI-compatible API) × `physq eval` (§15 of physq/CLAUDE.md) で
データセットを自動改善する夜間ループ。LLM が言い換えクエリを生成して検索の弱点を探し、
1位を取れないレコードへ `keywords`/`synonyms`/`questions[1+]` を**追加のみ**提案 →
効果を実測して採否（terms と questions を別々にトライアルし、効かない語の混入を防ぐ）。
`questions[0]`/`description` は embeddings の入力なので**絶対に編集しない** — だから
embeddings.json の再計算は不要。作業は gitignored な `self_improve_work/` の作業コピー
上で行い、`--apply-only` で本番反映（その後の push で GitHub Actions が version.json 等を
確定させる）。Python は stdlib のみ、チェックポイントで中断・再開可能。

```sh
python3 scripts/self_improve.py --model <LM Studio model id> --records 5 --cycles 1  # smoke
python3 scripts/self_improve.py --model <id> --hours 8 --tune-weights                # 一晩
python3 scripts/self_improve.py --apply-only                                         # 反映
```

There's no local server or bundler for the web app — `index.html` / `search.html` are static
files opened directly or served as-is by GitHub Pages; edit and reload.

physq (Rust CLI) commands live in [physq/CLAUDE.md §12](physq/CLAUDE.md) / `physq/README.md`
— always run them from inside `physq/`.

No JS linter is configured; correctness is enforced by the test suite above.

## Web app (`index.html`, `search.html`, `fast/`)

- `index.html` — landing page, links into `search.html`.
- `search.html` — the actual search UI: vanilla JS (no build step), CDN-loaded `marked`
  (Markdown) and `KaTeX` (LaTeX rendering) with SRI hashes pinned. Implements the BM25 +
  e5 + RRF hybrid ranking described in [physq/CLAUDE.md §6](physq/CLAUDE.md) — that section
  is the authoritative description of this file's scoring functions (`_scoreItem`,
  `_expandQuery`, `_rrfMerge`), kept there because physq must match it byte-for-formula.
- `fast/index.html` / `fast/search.html` — tiny redirect shims to `../index.html?mode=fast`
  / `../search.html?mode=fast`, presumably for a lighter-weight entry path into the same app.
- `debug_search.html` — standalone debug/dev copy of the search page; not linked from the
  production pages.
- `qa_editor.html` — standalone Q&A editing UI (has its own `sanitizeHtml`/`mdToSafeHtml`
  copies, covered by the same CI XSS guards as `search.html`).

## Q&A images (`qa_images/`)

Photos referenced from an `answer` as `![](qa_images/<name>.<ext>)`. Locally any filename
works; the Build JSON workflow runs `scripts/normalize-images.js`, which renames to
`<uuid>.<ext>`, rewrites references in `q_and_a_data.json` and keys in
`qa_images/licenses.json`, and re-pushes with `[skip ci]`. Default license is Apache-2.0;
per-image exceptions go in `licenses.json`, and `build.js` injects them into records as
`image_licenses`. Details in `qa_images/README.md`.

## Data authoring (`q&a_text_importer.gs`, root README)

- `scripts/q&a_text_importer.gs` — Google Apps Script bound to the authoring Sheet. Converts
  between the Sheet and `q_and_a_data.json`: array fields (`questions`, `keywords`,
  `synonyms`, `related`, `category`) are `" | "`-joined in cells, split into JSON arrays on
  export. IDs are normalized (numeric → no leading zeros; UUIDs pass through — `_normalizeId`
  mirrors `normalizeId()` in `build.js`, keep them in sync if either changes).
  `assignMissingUUIDs()` (menu action) backfills blank `id` cells with UUIDs.
- Root `README.md` documents the `q_and_a_data.json` record shape and has a **`search_text`
  authoring guide** — read it before hand-editing `search_text` directly (normally you
  shouldn't; it's regenerated by `build.js`).
- `q_and_a_data_handcrafted.json` — a separate, not-pipeline-integrated JSON (Gemini-assisted
  dataset draft), distinct from the live `q_and_a_data.json`.

## Typst notes (`*.typ` / `*.pdf`)

`electromagnetism.typ`, `template.typ`, `phy.typ` are Typst source for the physics notes PDFs
linked from the README (e.g. `electromagnetism.pdf`). Compiled locally (`typst compile
<file>.typ`); there's no CI step for this — PDFs are committed alongside their `.typ` source.
`write.sh` is a local convenience that opens `electromagnetism.pdf` and runs
`typst watch electromagnetism.typ`.

## physq release process

physq ships via GitHub Releases, not npm/crates.io. `.github/workflows/physq-release.yml` is
**manual-dispatch only** (no auto-trigger yet) and cross-compiles 4 targets (no Intel Mac —
`ort`/ONNX Runtime has no prebuilt binary for `x86_64-apple-darwin`). It verifies the input
version against `physq/Cargo.toml` before tagging `physq-vX.Y.Z` and creating a draft release.
See the workflow file's inline comments for the macOS/Linux toolchain gotchas it works around
(glibc ≥2.38 requirement, Xcode image migration issues) before touching CI for that job.

## Licensing

Apache 2.0 (`LICENSE`, `NOTICE`). Web-embedded third-party assets (marked.js, KaTeX) are
CDN-loaded with SRI hashes rather than vendored — keep that pattern (pin version + integrity
hash) if adding another CDN dependency to `search.html`/`index.html`.
