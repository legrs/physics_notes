#!/usr/bin/env python3
"""
Physics Notes 索引前トークナイズ検証ツール
------------------------------------------------
実際の q_and_a_data.json を IPADIC で分割し、
  1) 基本統計
  2) IPADIC vs UniDic の分割ズレ（辞書依存語）
  3) 過分割の疑いがある複合語（隣接コンテンツ語bigram 頻度上位）
  4) lindera ユーザー辞書の登録候補
を出力する。lindera 本体の代理として MeCab(IPADIC/UniDic) を使用。
（lindera は同辞書をMeCab互換で使うため分割はほぼ一致）

使い方:
  python3 check_tokenization.py path/to/q_and_a_data.json
  python3 check_tokenization.py path/to/q_and_a_data.json --keys question,answer
  python3 check_tokenization.py            # 引数なし=内蔵サンプルでデモ
"""
import sys, json, re, argparse
from collections import Counter
import fugashi, ipadic, unidic_lite

ti = fugashi.GenericTagger(ipadic.MECAB_ARGS)   # IPADIC
tu = fugashi.Tagger()                            # UniDic

KANJI = r'\u4e00-\u9fff'
KATA  = r'\u30a0-\u30ff\u30fc'
def is_content(tok):
    # 助詞/記号/ひらがな単独などを除いた「内容語っぽい」トークン
    if len(tok) == 0: return False
    if re.fullmatch(r'[ぁ-ん]', tok): return False           # 1文字ひらがな
    if re.fullmatch(r'[\s\W_]+', tok): return False           # 記号/空白
    if re.fullmatch(r'[0-9０-９]+', tok): return False
    return bool(re.search(f'[{KANJI}{KATA}A-Za-z]', tok))

def seg(t, s): return [w.surface for w in t(s)]

def extract_strings(obj, keys=None):
    out = []
    def walk(o):
        if isinstance(o, dict):
            for k, v in o.items():
                if keys is None or k in keys:
                    if isinstance(v, str): out.append(v)
                    else: walk(v)
                else:
                    walk(v)
        elif isinstance(o, list):
            for v in o: walk(v)
        elif isinstance(o, str) and keys is None:
            out.append(o)
    walk(obj)
    return out

SAMPLE = [
    {"question":"電磁誘導とは何か、レンツの法則を用いて説明せよ。","answer":"コイルを貫く磁束が変化すると誘導起電力が生じる。"},
    {"question":"運動量保存則が成り立つ条件を述べよ。","answer":"外力が働かない系では全運動量が保存される。"},
    {"question":"万有引力による位置エネルギーの式を導け。","answer":"万有引力定数をGとして、U=-GMm/r となる。"},
    {"question":"自由落下する物体の加速度は何か。","answer":"重力加速度gに等しく、質量によらない。"},
    {"question":"電磁波の伝播速度を真空中で求めよ。","answer":"電磁波は光速cで伝播する。"},
    {"question":"比熱容量と熱容量の違いを説明せよ。","answer":"比熱容量は単位質量あたりの熱容量である。"},
    {"question":"角運動量保存則を回転運動の例で示せ。","answer":"外部トルクがなければ角運動量は一定に保たれる。"},
    {"question":"ドップラー効果で観測される振動数の変化を式で表せ。","answer":"音源と観測者の相対速度に依存する。"},
    {"question":"熱力学第一法則をエネルギー保存の観点から述べよ。","answer":"内部エネルギーの変化は加えた熱と仕事の和に等しい。"},
    {"question":"素粒子物理学における標準模型とは何か。","answer":"クォークとレプトンおよびゲージ粒子を記述する理論である。"},
    {"question":"ニュートンの運動方程式を成分ごとに書き下せ。","answer":"各方向について質量かける加速度が力に等しい。"},
    {"question":"相対性理論における時間の遅れを説明せよ。","answer":"高速で運動する系では時間が遅れて観測される。"},
]

def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("path", nargs="?", help="q_and_a_data.json のパス")
    ap.add_argument("--keys", help="抽出対象キーをカンマ区切りで(例: question,answer)")
    ap.add_argument("--top", type=int, default=25)
    args = ap.parse_args()

    keys = set(args.keys.split(",")) if args.keys else None
    if args.path:
        data = json.load(open(args.path, encoding="utf-8"))
        texts = extract_strings(data, keys)
        src = args.path
    else:
        texts = extract_strings(SAMPLE, keys)
        src = "内蔵サンプル(12件)"

    print(f"■ 対象: {src}  / 抽出テキスト {len(texts)} 件\n")

    # --- 全文トークナイズ(IPADIC) ---
    all_tokens, bigrams = Counter(), Counter()
    diverge = Counter()      # IPADIC != UniDic の語(元テキスト単位ではなく分割単位で検出)
    diverge_examples = {}
    single_kanji_ctx = {}    # 単漢字トークン -> それを含む元語の例

    for text in texts:
        it = seg(ti, text)
        all_tokens.update(t for t in it if is_content(t))
        content = [t for t in it if is_content(t)]
        for a, b in zip(content, content[1:]):
            bigrams[(a, b)] += 1

    # --- IPADIC vs UniDic ズレ検出(内容語spanごと) ---
    for text in texts:
        # 連続する非ひらがな/非記号の塊を取り出して両辞書で比較
        for span in re.findall(f'[{KANJI}{KATA}A-Za-z0-9]+', text):
            if len(span) < 2: continue
            i = seg(ti, span); u = seg(tu, span)
            if i != u:
                diverge[span] += 1
                diverge_examples.setdefault(span, (i, u))

    # ---------- 出力 ----------
    print("── ① 基本統計 ─────────────────────────")
    print(f"内容語トークン延べ: {sum(all_tokens.values())} / 異なり: {len(all_tokens)}")
    print(f"最頻トークン上位10: {[w for w,_ in all_tokens.most_common(10)]}\n")

    print("── ② IPADIC と UniDic で割れ方が違う語(辞書依存・要注意) ──")
    if diverge:
        for span, n in diverge.most_common(args.top):
            i, u = diverge_examples[span]
            print(f"  {span:<12} 出現{n}  IPADIC:{'/'.join(i):<20} UniDic:{'/'.join(u)}")
    else:
        print("  (なし)")
    print()

    print("── ③ 過分割の疑い: 隣接内容語 bigram 頻度上位 ──")
    print("   (物理の複合語がここに並ぶ = IPADICが分割している。まとめたければ辞書登録候補)")
    for (a, b), n in bigrams.most_common(args.top):
        joined = a + b
        # 全体を1語で引くとどうなるかも表示
        whole = seg(ti, joined)
        note = "→1語化候補" if len(whole) > 1 else ""
        print(f"  {a}+{b:<10} 出現{n:>3}  結合『{joined}』のIPADIC再分割:{'/'.join(whole)} {note}")
    print()

    print("── ④ lindera ユーザー辞書 登録候補(CSVたたき台) ──")
    print("   形式例(lindera simple userdic): 表層,品詞,読み  ※読みは要確認")
    cand = set()
    for (a, b), n in bigrams.most_common(args.top):
        joined = a + b
        if n >= 2 and re.fullmatch(f'[{KANJI}{KATA}A-Za-z]+', joined) and len(joined) >= 3:
            cand.add(joined)
    # ②のズレ語も候補に含める
    for span in list(diverge)[:args.top]:
        if re.fullmatch(f'[{KANJI}{KATA}A-Za-z]+', span) and len(span) >= 3:
            cand.add(span)
    if cand:
        for w in sorted(cand):
            print(f"  {w},名詞,")   # 読みは空欄。実運用時に付与
    else:
        print("  (候補なし)")
    print(f"\n候補語数: {len(cand)}  ※この中から本当に1語で扱いたい物理用語だけ採用する")

if __name__ == "__main__":
    main()