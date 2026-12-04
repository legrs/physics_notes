# ULTRACODE PROMPT — build Physics Notes CLI in one shot

How to run: open Claude Code (Opus 4.8) in an empty repo that contains `CLAUDE.md`,
`scripts/build.js`, `search.html`, and `q_and_a_data.json` (build.js lives under `scripts/` in
this repo — the CLI never runs it, it's reference only). Enable ultracode for the session:

```
/effort ultracode
```

Then paste everything in the box below as a single message. Ultracode will plan internally,
fan the modules out across parallel subagents, and verify. It won't stop for approval — the
spec is complete, so let it run.

---

```
Build the complete Physics Notes CLI described in CLAUDE.md. Read CLAUDE.md in full first —
it is the source of truth and every value in it is confirmed from the real web sources in this
repo (scripts/build.js, search.html, q_and_a_data.json). Do not re-derive or second-guess those
values.

GOAL (confirmed with owner): The CLI is NOT required to reproduce the web's result ordering
bit-for-bit. Web is web; the terminal is tuned to be as ACCURATE AS POSSIBLE — but it MUST run
on the single shared dataset (search_text + embeddings.json). Never generate a CLI-specific
corpus, tokens, or embeddings. The web algorithm below is the baseline; the one approved
deviation is the query tokenizer (real lindera IPADIC instead of the browser's bigram hack),
because it raises accuracy on the SAME search_text (CLAUDE.md §6).

This is a from-scratch Rust project. Orchestrate it as parallel workstreams with the interfaces
fixed up front, then integrate and verify. Ship a working binary.

SCOPE (v1):
- Rust + ratatui/crossterm TUI, single binary, Windows-clean (no POSIX-shell assumptions).
- Interactive search + `search "<q>"` one-shot + `--plain` piped mode + `cache clean|path`.
- Hybrid ranking from the web algorithm (CLAUDE.md §6): BM25 (k1=1.2, b=0.75) + all field
  boosts + priority multiplier + related boost, fused with semantic via RRF (k=60,
  semanticWeight=2.0, semantic counts 2x BM25). BM25 body sums over the EXPANDED query terms;
  field boosts use the RAW whitespace-split words — keep the two sets separate.
- typo/ngram fuzzy scores: implement BOTH accurately (owner decision). They affect ordering and
  the BM25 list fed into RRF; do NOT defer them. Formulas in CLAUDE.md §6.
- Query normalization: lowercase the query ONCE and use it everywhere — field-boost compares AND
  the embedding text (the web does this; corpus passages stay original-case).
- Semantic: fastembed MultilingualE5Small (384-dim, "small"), lowercased query prefixed
  "query: ", dot-product against embeddings.json["small"] (vectors already normalized), ranked
  over ALL items that have a vector (not just BM25 candidates).
- BM25 corpus tokens = search_text.split_whitespace() (already kuromoji-tokenized upstream —
  DO NOT re-tokenize the corpus). Query side = lowercase -> lindera IPADIC morphemes + the same
  "<2-char JP token" drop filter build.js uses + hiragana<->katakana expansion (search_text has
  kana readings appended, so kana variants match). DROP the web's CJK-bigram expansion — a real
  tokenizer replaces it. NOTE: the web's _expandQuery does NOT touch synonyms (it's hira/kata +
  CJK bigrams only); do not port a "synonym expansion" that doesn't exist. No user dictionary.
- normalizeId(id) reimplemented byte-identical to build.js (strip leading zeros on numeric ids,
  pass UUIDs through) so embedding lookups hit.
- Data/cache under dirs::cache_dir()/physics-notes as in CLAUDE.md §4. Fetch flow per §5.
- Loading spinner per CLAUDE.md §11: rotating general-whimsical gerund + braille throbber +
  elapsed seconds, animating on the render loop while heavy work runs on a background task.
  BM25 must stay responsive immediately; the semantic model loads behind the spinner.

PARALLEL WORKSTREAMS (fix the trait/struct interfaces in the plan, then build concurrently):
  1. data/      — version.json fetch + hash-diff + selective download + offline fallback.
  2. bm25/      — parse search_text tokens, BM25 index, bincode (de)serialize w/ tokenizer tag,
                  rebuild-on-change; field boosts + priority + related boost.
  3. query/     — lowercase -> lindera IPADIC tokenizer behind a Tokenizer trait + <2-char
                  filter + hira/kata expansion (NO CJK-bigram, NO synonym expansion). Produces
                  both the raw `words` and the `expanded` set the scorer needs.
  4. semantic/  — fastembed init, embeddings.json load, query embedding, dot-product ranking.
  5. rank/      — RRF fusion; the merged result type the UI consumes.
  6. tui/       — ratatui loop, 2-tier trigger (BM25 per-keystroke, semantic on submit/debounce),
                  spinner (§11), --plain fallback.
  7. cli/       — clap subcommands, config (base URL + params), main wiring the §5 startup flow.

VERIFICATION (run as an adversarial pass after integration — this is where ultracode earns it):
  - Correctness of shared-artifact reuse (NOT "same order as the web" — the CLI intentionally
    diverges via the lindera query tokenizer). Assert, with unit tests on known inputs:
      * normalizeId is byte-identical to build.js (numeric strip-leading-zeros; UUID pass-through).
      * embeddings are looked up by raw item.id and hit for real UUIDs; missing vectors skipped.
      * the "passage:"/"query:" prefixes and query lowercasing are applied exactly as §7.
      * the <2-char JP drop filter matches build.js on mixed JP/alphanumeric tokens.
      * BM25 (idf/tfn) reproduces hand-computed scores on a tiny fixed index.
      * RRF (k=60, semanticWeight=2.0) reproduces hand-computed fusion on fixed rank lists.
      * typo/ngram scores match hand-computed values (they must not be stubbed).
  - Sanity: a few real queries from q_and_a_data.json return sensible top results end-to-end.
  - `cargo fmt` + `cargo clippy` clean, `cargo test` green.
  - Windows-terminal sanity for the TUI input path (Japanese IME input in particular).

DATA HOST (confirmed): DATA_BASE_URL =
"https://raw.githubusercontent.com/legrs/physics_notes/refs/heads/master/". Public repo.
version.json is being added upstream but may not exist yet: if it 404s, fetch the data files
directly with ETag/If-None-Match conditional requests and warn once. Keep DATA_BASE_URL a
single config constant.

DATA REALITY (confirmed from the live file):
  - Every record `id` is a UUID → normalizeId is effectively pass-through, but still implement
    it (build.js uses it). Look up embeddings by raw item.id; keep both sides identical.
  - Some records may lack an embedding — skip them, don't crash.
  - Records can have multiple `questions`; only questions[0] is embedded (BM25 covers the
    rest). Do the same.

DELIVERABLES:
  - Compiling, runnable crate with the module layout above.
  - README: build/run, cache location, the DATA_BASE_URL TODO, and how to enable semantic.
  - Tests for BM25 scoring, RRF, normalizeId, and the tokenizer filter.

Constraints: never recompute corpus embeddings; never re-tokenize the corpus; never generate a
second/CLI-specific dataset; never hardcode a user dictionary; fail loudly if a shared-artifact
invariant (CLAUDE.md §7) breaks rather than degrading silently. Follow every "locked decision"
and "CONFIRMED" value in CLAUDE.md exactly (note §6 was corrected: _expandQuery is hira/kata +
CJK-bigrams, not synonyms, and the CLI swaps that bigram hack for real lindera morphemes).
```

---

Notes:

- If a step balks on a genuinely missing fact (only the data host URL should qualify), it will
  surface it — answer once and let it continue.
- After the run: `/effort high` for routine follow-up edits; reserve ultracode for the next
  big batch (e.g. adding Homebrew/crates.io distribution, or a user-dictionary experiment).
- A ready-made `spinner.rs` matching §11 exists if you'd rather drop it in than have it
  regenerated — otherwise the prompt above tells Claude to build one.
