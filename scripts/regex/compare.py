#!/usr/bin/env python3
"""Compares our kernels for regular expressions with RE2, each on one core: compare.py [part of a pattern or of a file's name]

Needs `build_re2.sh` once before, and DuckDB for the strings. Prints ns per string, GB/s, and how many times faster we are.

With `compare.py --growth`, it replaces all matches in a single string that gets longer and longer, and prints how many ns that
takes per byte. If that grows with the length, a pattern takes more than linear time.

With `compare.py --languages`, it uses words from different languages, and prints ns per string.
"""
import random, subprocess, sys
from pathlib import Path

repo = Path(__file__).resolve().parents[2]
strings, data = repo / "target/re2/data", repo / "local/data"
HITS, TPCH = f"'{data}/hits/hits_0.parquet'", f"'{data}/tpch/lineitem_duckdb.parquet'"
WORDS = "['error', 'user', 'login', 'timeout', 'at', 'from', 'request', 'done', 'retry', 'GET', 'POST', '/index.html', 'cache']"
WORD = f"{WORDS}[1 + (hash(range * 31 + {{}}) % 13)::INT]"
LOG = (
    "strftime(TIMESTAMP '2024-01-01' + INTERVAL (range * 7919 % 31536000) SECOND, '%Y-%m-%d %H:%M:%S') || ' ' || "
    f"{WORD.format(1)} || ' ' || {WORD.format(2)} || CASE WHEN range % 3 = 0 THEN ' user' || range % 977 || '@example' || range % 7 || '.com ' ELSE ' ' END || {WORD.format(3)} || ' ' || range % 100000"
)
FILES = {
    "referers": f"SELECT Referer FROM read_parquet({HITS}, binary_as_string = true) WHERE Referer <> '' LIMIT 200000",
    "titles": f"SELECT Title FROM read_parquet({HITS}, binary_as_string = true) WHERE Title <> '' LIMIT 100000",
    "comments": f"SELECT l_comment FROM {TPCH} LIMIT 200000",
    "logs": f"SELECT {LOG} FROM range(200000)",
    "reviews": f"SELECT reviewText FROM read_ndjson('{data}/reviews/books.json', columns = {{reviewText: 'VARCHAR'}}, maximum_object_size = 100000000) WHERE length(reviewText) > 1000 LIMIT 5000",
}
CASES = [
    ("referers", "replace", r"^https?://(?:www\.)?([^/]+)/.*$", r"\1"),
    ("referers", "matches", r"google|yandex", ""),
    ("referers", "extract", r"[?&]text=([^&]*)", ""),
    ("referers", "matches", r"^https?://[^/]*\.ru/", ""),
    ("referers", "replace_all", r"[0-9]+", "N"),
    ("titles", "matches", r"[0-9]{4}", ""),
    ("titles", "extract", r"^([^ ]+) ", ""),
    ("titles", "replace_all", r"\s+", " "),
    ("comments", "matches", r"special|pending|final", ""),
    ("comments", "matches", r"[a-z]+ [a-z]+", ""),
    ("comments", "matches", r"zebra[0-9]+", ""),
    ("comments", "matches", r"(?i)FURIOUSLY", ""),
    ("comments", "replace_all", r"[aeiou]", "*"),
    ("logs", "matches", r"[0-9]{4}-[0-9]{2}", ""),
    ("logs", "matches", r"error|timeout|retry", ""),
    ("logs", "extract", r"(\w+)@\w+\.com", ""),
    ("logs", "extract", r"^[0-9-]+ ([0-9:]+) ", ""),
    ("logs", "matches", r"login.*timeout", ""),
    ("logs", "matches", r"(\w+ )+GET$", ""),
    ("logs", "replace", r"(.*) (\w+) (\d+)$", r"\2=\3"),
    ("reviews", "matches", r"(great|good|best) (book|read|story)", ""),
    ("reviews", "matches", r"xylophone|zeppelin", ""),
    ("reviews", "matches", r"\b[A-Z]{4,}\b", ""),
    ("reviews", "extract", r"([A-Z]\w+ [A-Z]\w+)", ""),
    ("reviews", "matches", r"(a+)+$", ""),
    ("reviews", "matches", r"character.*plot.*ending", ""),
    ("reviews", "replace_all", r"\s+", " "),
    ("reviews", "matches", r"[^.]*unput[^.]*\.$", ""),
    # A plain word. Queries use the kernel for `LIKE` instead.
    ("comments", "matches", r"furiously", ""),
    ("reviews", "matches", r"character", ""),
    # Hard for something that tries one way after the other.
    ("reviews", "matches", r"[a-q][^u-z]{13}x", ""),
    ("reviews", "matches", r"\w+\s+zebra", ""),
    ("reviews", "matches", r"^(\w+\W+)+zebra", ""),
    ("reviews", "matches", r"^(.*?,){11}P", ""),
    ("reviews", "matches", r"(.*)(.*)(.*)zebra", ""),
    ("reviews", "matches", r"([a-z]+ )+([a-z]+ )+zebra", ""),
    ("reviews", "extract", r"(\w+) (\w+) (\w+)\W*$", ""),
    ("comments", "matches", r"(a|e|i|o|u)+[a-z]*x", ""),
    # Many matches in each string, and with a bitmap.
    ("referers", "replace_all", r"([a-z]+[./])+", "x"),
    ("comments", "replace_all", r"(e|s)+ ?", "x"),
    ("comments", "replace_all", r"\w+?s", "x"),
    ("logs", "replace_all", r"(\w+) (\w+)", r"\2 \1"),
    ("reviews", "replace_all", r"(e|s)+ ?", "x"),
    ("reviews", "replace_all", r"t.*?e", "x"),
    # Classes that are more than ASCII for us, but not for RE2.
    ("logs", "matches", r"\d{4}-\d{2}", ""),
    ("logs", "extract", r"^(\w+)", ""),
    ("logs", "replace_all", r"\d+", "N"),
    ("reviews", "extract", r"^(\w+)", ""),
    ("reviews", "replace_all", r"\w+", "x"),
    ("reviews", "matches", r"\bunput\w*\b", ""),
    ("comments", "matches", r"\bfox\b", ""),
]
LENGTHS = [9_000, 90_000, 300_000, 3_000_000]
GROWING = [
    ("ab ", r"(a+b)+"),
    ("ab ", r"(a|b)+c?"),
    ("ab ", r"\w+?b"),
    ("ab ", r"a.*?b"),
    ("ab ", r"(a*)*"),
    ("ab ", r"((a|b)+ ?){1,3}"),
    ("ab, ", r"(\w+,? ?){2}"),
    # Each search has to look at everything after it.
    ("ab ", r"a.*x|b"),
    ("ab ", r"a([^x]*x|)"),
    ("ab ", r"(a|b| )*x|a"),
    # A single match, or none.
    ("ab ", r"a.*b"),
    ("ab ", r"(a+b ?)+x"),
    # Without a bitmap.
    ("ab ", r"[a-z]+"),
    ("ab ", r"a[^a]*"),
]


# Common words, so that they have the usual lengths and characters.
LANGUAGES = {
    "English": "the quick house and water people with their mountain every morning because language between something another through",
    "German": "der schöne Häuser und Wasser für Menschen mit größer Straße jeden Morgen weil Sprache zwischen etwas über können Mädchen",
    "French": "le château était très beau élève français où être déjà après garçon les montagnes chaque matin parce que même entre",
    "Polish": "szybki dom i woda ludzie których góra każdego ranka ponieważ język między coś jeszcze przez żółty źródło święto będzie",
    "Greek": "το σπίτι και νερό άνθρωποι με βουνό κάθε πρωί επειδή γλώσσα μεταξύ κάτι άλλο μέσα όμορφο θάλασσα ήλιος",
    "Russian": "быстрый дом и вода люди которые гора каждое утро потому что язык между что-то ещё через красивый море",
    "Arabic": "البيت الجميل والماء الناس مع الجبل كل صباح لأن اللغة بين شيء آخر من خلال مدينة كتاب",
    "Hindi": "घर और पानी लोग साथ पहाड़ हर सुबह क्योंकि भाषा बीच कुछ दूसरा सुंदर किताब हिन्दी शहर",
    "Chinese": "房子 和水 人们 每天早上 因为 语言 之间 东西 另一个 美丽的 城市 图书馆 今天天气 很好 我们",
    "Japanese": "きれいな 家と 水 人々 カタカナ 毎朝 言葉の 間に もう一つ 東京 コーヒー 図書館 です 今日は",
    "Korean": "아름다운 집과 물 사람들 산 매일 아침 때문에 언어 사이에 다른 도시 도서관 오늘 날씨가",
    "Emoji": "great 😀 food 🍕🍕 love ❤ it 100% 👍 best place ever 🎉 will come back 😍 soon ok",
}
# With what RE2 needs for the same, or as good as the same. It has no `\\b` for all of Unicode.
WORD = r"[\pL\pM\p{Nd}\p{Pc}]"
CLASSES = [
    ("replace_all", r"\w+", "x", WORD + "+"),
    ("replace_all", r"\pL+", "x", r"\pL+"),
    ("matches", r"\w+@\w+", "", f"{WORD}+@{WORD}+"),
    ("extract", r"^(\w+)", "", f"^({WORD}+)"),
    ("replace_all", r"\b", "|", None),
    ("matches", r"\bzebra\b", "", None),
    ("matches", r"\d{4}", "", r"\p{Nd}{4}"),
]


def build():
    """The program with our kernels."""
    subprocess.run(["cargo", "bench", "-p", "compiler", "--bench", "regex", "--no-run"], cwd=repo, check=True, capture_output=True)
    built = subprocess.run(["cargo", "bench", "-p", "compiler", "--bench", "regex", "--no-run", "--message-format=json"], cwd=repo, check=True, capture_output=True, text=True)
    return next(line.split('"executable":"')[1].split('"')[0] for line in built.stdout.splitlines() if '"executable":"' in line)


def growth(ours):
    print(f"{'ns per byte':24}{'':8}" + "".join(f"{length // 1000:>9} KB" for length in LENGTHS))
    for piece, pattern in GROWING:
        for engine, program in [("RE2", str(repo / "target/re2/bench")), ("ours", ours)]:
            times, results = [], ""
            for length in LENGTHS:
                file = strings / "growing"
                file.write_text(piece * (length // len(piece)) + "\n")
                try:
                    output = subprocess.run([program, "replace_all", pattern, "x", str(file)], check=True, capture_output=True, text=True, timeout=30).stdout.split()
                    times.append(f"{float(output[0]) / length:12.2f}")
                    results += f" {output[1]}"
                except subprocess.TimeoutExpired:
                    times.append(f"{'> 3 s':>12}")
            print(f"{pattern:24}{engine:8}{''.join(times)}   results:{results}", flush=True)


def run(program, *arguments):
    output = subprocess.run([program, *map(str, arguments)], check=True, capture_output=True, text=True).stdout.split()
    return float(output[0]), output[1]


def languages(ours):
    """All of them have 60 to 80 characters, some more bytes."""
    print(f"{'ns per string':10}{'bytes':>6}" + "".join(f"{pattern:>17}" for _, pattern, _, _ in CLASSES) + "   (RE2, ours)")
    for language, words in LANGUAGES.items():
        numbers, words, lines = random.Random(1), words.split(), []
        for _ in range(20_000):
            line = ""
            while len(line) < 60:
                line += numbers.choice(words) + numbers.choice([" ", " ", " ", ", ", ". "])
            lines.append(line)
        file = strings / language
        file.write_text("\n".join(lines) + "\n")
        cells = []
        for function, pattern, replacement, in_re2 in CLASSES:
            time, result = run(ours, function, pattern, replacement, file)
            re2, same = run(repo / "target/re2/bench", function, in_re2, replacement, file) if in_re2 else (0, result)
            cells.append(f"{f'{re2:.0f}' if re2 else '-':>9}{time:7.1f}{' ' if same == result else '!'}")
        print(f"{language:10}{sum(len(line.encode()) for line in lines) // len(lines):6}{''.join(cells)}", flush=True)


def main():
    ours = build()
    strings.mkdir(parents=True, exist_ok=True)
    wanted = sys.argv[1] if len(sys.argv) > 1 else ""
    if wanted == "--growth":
        return growth(ours)
    if wanted == "--languages":
        return languages(ours)
    cases = [case for case in CASES if wanted in case[0] or wanted in case[2]]
    sizes = {}
    for name in {case[0] for case in cases}:
        file = strings / name
        if not file.exists():
            query = f"COPY (SELECT replace(replace(s, chr(10), ' '), chr(13), ' ') FROM ({FILES[name]}) t(s)) TO '{file}' (FORMAT csv, HEADER false, QUOTE '', ESCAPE '', DELIMITER '\x01');"
            subprocess.run(["duckdb", "-no-agent", "-c", query], check=True)
        content = file.read_bytes()
        sizes[name] = len(content) / content.count(b"\n") - 1
    print(f"{'strings':10}{'bytes':>7}  {'function':12}{'pattern':42}{'RE2':>9}{'ours':>9}{'GB/s':>7}{'ours':>7}{'ratio':>8}")
    for name, function, pattern, replacement in cases:
        arguments = [function, pattern, replacement, str(strings / name)]
        best = {}
        # They take turns.
        for _ in range(2):
            for engine, program in [("re2", str(repo / "target/re2/bench")), ("ours", ours)]:
                output = subprocess.run([program, *arguments], check=True, capture_output=True, text=True).stdout.split()
                time, result, more = float(output[0]), output[1], " ".join(output[2:])
                best[engine] = (min(time, best.get(engine, (time,))[0]), result, more)
        (re2, a, _), (own, b, bitmap) = best["re2"], best["ours"]
        note = bitmap if a == b else f"DIFFERENT RESULTS: {a} and {b}"
        speed = lambda time: f"{sizes[name] / time:7.2f}"
        print(f"{name:10}{sizes[name]:7.0f}  {function:12}{pattern:42}{re2:9.1f}{own:9.1f}{speed(re2)}{speed(own)}{re2 / own:7.1f}x {note}", flush=True)


main()
