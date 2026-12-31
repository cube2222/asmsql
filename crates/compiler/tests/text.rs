//! Compares the kernels for functions of strings with simple versions.

mod kernels;

use backend::{Builder, Kernel, P, Pool};
use compiler::{
    Bytes, CalculatedRegex, Case, blobs, ColumnType, CompareFn, Comparison, ConstantText, DigestKind, Encoding, CsvField, Error, MISSING, NO_MATCH, Nulls, NumberFormat, Pad, Pattern, Regex, RegexBuffers, Replace, RowFunction, SEPARATOR, Substring, TEXT_DECODE_SLACK, TEXT_SLACK, TextDecodeFn, TextDecoder, TextEnd, TextFn,
    TextForms, TextFunction, TextInput, TextList, TextNumbers, TextRange, TextWork, Translate, Trim, Type, WorkSize, Zone, compare_columns, compare_texts, error_at, parse_text, run_text,
};
use kernels::{Random, Row, Views, applied, check, check_rows, text};
use std::{ops::Range, ptr::{null, null_mut}};

/// Strings that often only differ in a single place. Some are the same as an earlier one.
fn strings(random: &mut Random) -> Vec<Vec<u8>> {
    let mut all: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0, 0], b"abc".to_vec(), vec![0xff; 40]];
    for _ in 0..60 {
        let mut text = if random.below(2) == 0 {
            all[random.below(all.len())].clone()
        } else {
            let most = [8, 14, 40, 200][random.below(4)];
            let len = random.below(most);
            (0..len).map(|_| random.next() as u8).collect()
        };
        match random.below(4) {
            0 if !text.is_empty() => {
                let at = random.below(text.len());
                text[at] ^= 1 << random.below(8);
            }
            1 => text.push(random.below(3) as u8),
            2 => drop(text.pop()),
            _ => {}
        }
        all.push(text);
    }
    all
}

/// Strings with characters of all lengths in both cases. Many of them have some of the same words.
fn texts(random: &mut Random) -> Vec<Vec<u8>> {
    const WORDS: [&str; 25] = [
        "\0", "a", "A", "ab", "kiosk", "Kiosk", "\u{212a}İosk", "é", "É", "straße", "STRAẞE", "рост", "РОСТ", "€", "😀", " ", "%", "_", "\\", "aaa", "Ⱥx", "ⱥX",
        "a longer one with 32 characters.",
        // Each of their bytes is also one of a letter in the words before, in one of its cases.
        "\u{400}ост", "\u{460}ОСТ",
    ];
    let text = |random: &mut Random| {
        let most = [2, 4, 12][random.below(3)];
        (0..random.below(most)).map(|_| WORDS[random.below(WORDS.len())]).collect::<String>().into_bytes()
    };
    (0..60).map(|_| text(random)).collect()
}

/// A pattern that often matches this text.
fn pattern(text: &str, random: &mut Random) -> String {
    let mut pattern = String::new();
    let mut chars = text.chars().peekable();
    while chars.peek().is_some() || random.below(4) == 0 {
        match random.below(12) {
            0 | 1 => {
                pattern.push('%');
                (0..random.below(6)).for_each(|_| _ = chars.next());
            }
            2 => pattern.extend(chars.next().map(|_| '_')),
            3 => pattern.push(['%', '_', 'a', 'k', 'É', '\\'][random.below(6)]),
            _ => {
                for char in chars.by_ref().take(1 + random.below(20)) {
                    pattern.extend(if ['%', '_', '\\'].contains(&char) && random.below(4) > 0 { Some('\\') } else { None });
                    pattern.push(char);
                }
            }
        }
    }
    pattern
}

/// A longer string with only a few different words, so that a pattern matches in many places.
fn repetitive(random: &mut Random) -> Vec<u8> {
    let words: Vec<&str> = (0..1 + random.below(3)).map(|_| ["a", "b", "ab ", "k", "é", "aab", " ", "€", "a%"][random.below(9)]).collect();
    let mut text = String::new();
    (0..random.below(300)).for_each(|_| text += words[random.below(words.len())]);
    text.into_bytes()
}

/// Parts of patterns that often match the words in `texts`.
const PARTS: [&str; 46] = [
    "a", "b", "k", "K", "é", "рост", "€", "😀", " ", "%", ".", "[ab]", "[^a]", "[a-z]", "[A-Za-z]", "\\w", "\\W", "\\d", "\\s", "[é-ю]", "[^é😀]", "[aé]", "kiosk", "osk", "longer one", "32 characters", "^", "$", "\\b",
    "\\B", "", "(?i:k)", "(?i:É)", "[a-k%]", "\\D", "\\S", "\\pL", "\\PL", "\\p{Lu}", "\\p{Cyrillic}", "[^\\p{Latin} ]", "[\\w%]", "[^\\w%]", "[[:word:]]", "\\p{So}", "(?i:\\p{Lu})",
];

/// A random pattern that's made of some parts.
fn regex(random: &mut Random, depth: usize, parts: &[&str]) -> String {
    const REPEATED: [&str; 14] = ["*", "+", "?", "*?", "+?", "??", "{2}", "{2,}", "{1,3}", "{0,2}?", "{3,5}", "{2,3}?", "{0}", "{4}"];
    match random.below(if depth == 0 { 3 } else { 9 }) {
        0..3 => parts[random.below(parts.len())].into(),
        3 | 4 => (0..2 + random.below(3)).map(|_| regex(random, depth - 1, parts)).collect(),
        5 => (0..2 + random.below(2)).map(|_| regex(random, depth - 1, parts)).collect::<Vec<_>>().join("|"),
        6 => format!("({})", regex(random, depth - 1, parts)),
        _ => {
            let (part, repeated) = (regex(random, depth - 1, parts), REPEATED[random.below(REPEATED.len())]);
            format!("{}{part}){repeated}", ["(", "(?:"][random.below(2)])
        }
    }
}

/// Running the pattern as it is, for all that can be done with it.
fn check_interpreter(pattern: &str, group: usize, with: &str, options: &str, strings: &[Vec<u8>]) {
    let plain = options.replace('g', "");
    let all = [
        (CalculatedRegex::matches(&plain), Regex::matches(pattern, &plain)),
        (CalculatedRegex::extract(group, &plain), Regex::extract(pattern, group, &plain)),
        (CalculatedRegex::replace(options), Regex::replace(pattern, with, options)),
        (CalculatedRegex::first(&plain), CalculatedRegex::first(&plain).unwrap().regex(&[pattern.as_bytes()])),
        (CalculatedRegex::group(group, &plain), CalculatedRegex::group(group, &plain).unwrap().regex(&[pattern.as_bytes()])),
        (CalculatedRegex::captures(&plain), CalculatedRegex::captures(&plain).unwrap().regex(&[pattern.as_bytes()])),
    ];
    let mut buffers = RegexBuffers::default();
    for (calculated, regex) in all {
        let others = [pattern.as_bytes(), with.as_bytes()];
        let calculated = calculated.unwrap();
        let interpreter = calculated.interpreter(&others[..calculated.texts() - 1]);
        let regex = match (regex, &interpreter) {
            (Ok(regex), Ok(_)) => regex,
            (Err(reason), Err(other)) => {
                assert_eq!(reason, *other, "{pattern}");
                continue;
            }
            (regex, _) => panic!("{pattern}: {:?} and {:?}", regex.err(), interpreter.err()),
        };
        let interpreter = interpreter.unwrap();
        for text in strings.iter().filter(|text| str::from_utf8(text).is_ok()) {
            let context = || format!("{regex:?} of {:?}", String::from_utf8_lossy(text));
            if regex.is_condition() {
                assert_eq!(interpreter.matches(text, &mut buffers) as i64, regex.apply(text), "{}", context());
            } else {
                let mut result = vec![];
                interpreter.text(text, &mut buffers, &mut result);
                assert_eq!(String::from_utf8_lossy(&result), String::from_utf8_lossy(&regex.apply_text(text)), "{}", context());
            }
        }
    }
}

/// Fields of CSV files, which only get quotes if they need them.
#[test]
fn fields() {
    let mut random = Random(23);
    let parts = [",", ";", "\"", "'", "\n", "\r", "\t", "a", "b", " ", "NULL", "NUL", "ü", "€", "a longer one, with more than 16 bytes", "0123456789", "\u{2c2c}"];
    for round in 0..300 {
        let texts: Vec<Vec<u8>> = (0..40).map(|_| (0..random.below(6)).flat_map(|_| parts[random.below(parts.len())].bytes()).collect()).collect();
        // The start and the length are the same as for a longer one here.
        let null = [&b""[..], b"NULL", b"a", b"a longer one"][random.below(4)].to_vec();
        let field = CsvField { delimiter: b",;\t|a"[random.below(5)], quote: b"\"'"[random.below(2)], null };
        check(&TextFunction::PathPart, &texts, &Views::new(&texts, &mut random), round % 5 == 0, |_| true);
        check(&TextFunction::Csv(field), &texts, &Views::new(&texts, &mut random), round % 5 == 0, |_| true);
    }
    let field = CsvField { delimiter: b',', quote: b'"', null: b"NA".to_vec() };
    assert_eq!(TextFunction::PathPart.apply_text("aZ09-._~ /=%é".as_bytes()), b"aZ09-._~%20%2F%3D%25%C3%A9");
    for (text, expected) in [("", "\"\""), ("a", "a"), ("NA", "\"NA\""), ("NAN", "NAN"), ("a,b", "\"a,b\""), ("\"", "\"\"\"\""), ("a\nb", "\"a\nb\""), ("a;b", "a;b")] {
        assert_eq!(field.apply(text.as_bytes()), expected.as_bytes());
    }
}

#[test]
fn regular_expressions() {
    let (mut with_bitmap, mut tested) = (0, 0);
    let rounds = std::env::var("REGEX_ROUNDS").map_or(3000, |rounds| rounds.parse().unwrap());
    for seed in 0..rounds {
        let mut random = Random(seed);
        let mut strings = texts(&mut random);
        if seed % 8 == 0 {
            strings.extend((0..4).map(|_| repetitive(&mut random)));
        }
        let views = Views::new(&strings, &mut random);
        let mut pattern = regex(&mut random, 1 + seed as usize % 4, &PARTS);
        if random.below(4) == 0 {
            pattern = format!("(?:{pattern})$");
        }
        let group = random.below(3);
        let with = ["", "<\\0>", "\\1", "x", "\\1-\\2", "a longer replacement for it, \\0\\0"][random.below(6)];
        let options = ["", "g", "i", "gs", "g"][random.below(5)];
        check_interpreter(&pattern, group, with, options, &strings);
        let plain = options.replace('g', "");
        let all = [Regex::matches(&pattern, &plain), Regex::extract(&pattern, group, &plain), Regex::replace(&pattern, with, options), Regex::count(&pattern, &plain), Regex::separate(&pattern, &plain)];
        // Of these, some results are marked as missing.
        let others = [CalculatedRegex::first(&plain), CalculatedRegex::group(group, &plain), CalculatedRegex::captures(&plain)].map(|regex| regex.unwrap().regex(&[pattern.as_bytes()]));
        for regex in all.into_iter().chain(others).chain([Regex::extract_all(&pattern, group, &plain)]).flatten() {
            tested += 1;
            with_bitmap += regex.has_bitmap() as usize;
            check(&TextFunction::Regex(regex.into()), &strings, &views, seed % 5 == 0, |_| true);
        }
    }
    println!("{tested} regular expressions, {with_bitmap} with a bitmap");
    assert!(with_bitmap * 10 > tested && with_bitmap * 10 < 9 * tested);
}

/// Characters of all kinds: from many scripts, letters, digits, marks, symbols and spaces, also some that look like others.
const CHARS: [&str; 44] = [
    "a", "Z", "k", "7", "_", " ", "-", ".", "\t", "\n", "\u{b}", "é", "ß", "Ł", "ı", "×", "ª", "²", "Ж", "я", "λ", "Ω", "א", "ع", "٣", "ं", "क", "४", "ไ", "か", "ン", "字", "한", "Ⅷ", "€", "—", "«", "\u{a0}", "\u{2003}", "\u{200d}", "\u{301}", "😀",
    "𝒳", "𐐷",
];

/// The classes are the same as in Rust's `regex`. This only has patterns where it doesn't matter how a match is found.
#[test]
fn classes_of_characters() {
    const CLASSES: [&str; 30] = [
        "\\w", "\\W", "\\d", "\\D", "\\s", "\\S", "[\\w-]", "[^\\w ]", "[\\d.]", "[^\\s.]", "[\\W\\d]", "[[:alpha:]]", "[[:^word:]]", "[[:space:]]", "\\pL", "\\PL", "\\p{Lu}", "\\p{Greek}", "\\P{Greek}", "[\\p{Han}\\p{Hiragana}]", "\\pN",
        "\\p{Mn}", "\\p{Sc}", "\\p{Pd}", "(?i:\\p{Lu})", "(?i:\\p{Cyrillic})", "(?i:[\\p{Lu}k])", "[é-ю]", "[^é-ю]", ".",
    ];
    let mut random = Random(17);
    for round in 0..1500 {
        // Some strings only have ASCII, and in some, a single character isn't.
        let strings = (0..40).map(|i| {
            let most = [CHARS.len(), 11, 7, CHARS.len()][i % 4];
            let mut chars: Vec<&str> = (0..random.below([4, 20, 100][i % 3])).map(|_| CHARS[random.below(most)]).collect();
            if i % 4 == 2 {
                chars.insert(random.below(chars.len() + 1), CHARS[random.below(CHARS.len())]);
            }
            chars.concat().into_bytes()
        });
        let strings = strings.collect::<Vec<_>>();
        let views = Views::new(&strings, &mut random);
        let mut class = || CLASSES[random.below(CLASSES.len())];
        let (a, b, c) = (class(), class(), class());
        let pattern = match round % 14 {
            0 => format!("{a}+"),
            1 => format!("\\b{a}+\\b"),
            2 => format!("{a}{b}"),
            3 => format!("{a}+{b}"),
            4 => format!("{a}*?{b}{c}"),
            5 => format!("{a}{{2,4}}{b}"),
            6 => format!("^{a}+{b}*"),
            7 => format!("{a}+$"),
            8 => format!("\\B{a}\\B"),
            9 => format!("({a}+{b})+{c}"),
            10 => format!("{a}{{3}}"),
            11 => format!("\\m{a}+\\M"),
            12 => format!("{a}\\M{b}?|\\y{a}*\\m{c}\\Y"),
            _ => format!("{a}+?{b}+{c}"),
        };
        // `.` doesn't stand for the end of a line in either.
        let theirs = [("\\m", "\\b{start}"), ("\\M", "\\b{end}"), ("\\y", "\\b"), ("\\Y", "\\B")].into_iter().fold(pattern.clone(), |pattern, (ours, theirs)| pattern.replace(ours, theirs));
        let theirs = regex::Regex::new(&theirs).unwrap();
        let ours = Regex::replace(&pattern, "<\\0>", "g").unwrap();
        for text in &strings {
            let text = std::str::from_utf8(text).unwrap();
            let expected = theirs.replace_all(text, "<$0>");
            assert_eq!(String::from_utf8(ours.apply_text(text.as_bytes())).unwrap(), expected, "{pattern} in {text:?}");
            assert_eq!(Regex::count(&pattern, "").unwrap().apply(text.as_bytes()), theirs.find_iter(text).count() as i64, "{pattern} in {text:?}");
            let (separated, parts) = (Regex::separate(&pattern, "").unwrap().apply_text(text.as_bytes()), theirs.split(text).map(str::as_bytes).collect::<Vec<_>>());
            assert_eq!(separated.split(|byte| *byte == SEPARATOR).collect::<Vec<_>>(), parts, "{pattern} in {text:?}");
            let all = Regex::extract_all(&pattern, 0, "").unwrap().apply_text(text.as_bytes());
            let found: Vec<&[u8]> = theirs.find_iter(text).map(|found| found.as_str().as_bytes()).collect();
            assert_eq!(all, if found.is_empty() { vec![NO_MATCH] } else { found.join(&SEPARATOR) }, "{pattern} in {text:?}");
            let captures = CalculatedRegex::captures("").unwrap().regex(&[pattern.as_bytes()]).unwrap().apply_text(text.as_bytes());
            let groups = theirs.captures(text).map(|found| found.iter().skip((found.len() > 1) as usize).map(|group| group.map_or(&[MISSING][..], |group| group.as_str().as_bytes())).collect::<Vec<_>>());
            assert_eq!(captures, groups.map_or(vec![NO_MATCH], |groups| groups.join(&SEPARATOR)), "{pattern} in {text:?}");
        }
        check(&TextFunction::Regex(ours.into()), &strings, &views, round % 10 == 0, |_| true);
    }
}

/// Replaces all matches where they are right next to each other, and some are empty. The bytes after a string could be part of a
/// match as well.
#[test]
fn matches_next_to_each_other() {
    let rounds = std::env::var("REGEX_ROUNDS").map_or(6000, |rounds| rounds.parse().unwrap());
    let (mut with_bitmap, mut tested) = (0, 0);
    for seed in 0..rounds {
        let mut random = Random(seed);
        let letters = |random: &mut Random, len: usize| (0..len).map(|_| b"aaabbc"[random.below(6)]).collect::<Vec<u8>>();
        let strings: Vec<Vec<u8>> = (0..30).map(|i| { let len = random.below(8) + [0, 13][i % 2]; letters(&mut random, len) }).collect();
        let mut views = Views::new(&strings, &mut random);
        for (memory, text) in views.memory.iter_mut().zip(&strings) {
            memory[text.len()..].copy_from_slice(&letters(&mut random, TEXT_SLACK));
        }
        let pattern = match seed {
            // What's left from the search before the second match must not make it start at the wrong alternative.
            0 => "(?:c|)(?:ab)*?|ab".into(),
            _ => regex(&mut random, 2 + seed as usize % 3, &["a", "b", "c", "[ab]", "", "", "$", "ab"]),
        };
        check_interpreter(&pattern, 1, "<\\0>", "g", &strings);
        for regex in [Regex::replace(&pattern, "<\\0>", "g"), Regex::count(&pattern, ""), Regex::separate(&pattern, "")].into_iter().flatten() {
            tested += 1;
            with_bitmap += regex.has_bitmap() as usize;
            check(&TextFunction::Regex(regex.into()), &strings, &views, seed % 10 == 0, |_| true);
        }
    }
    println!("{tested} regular expressions, {with_bitmap} with a bitmap");
    assert!(with_bitmap * 5 > tested);
}

/// A run that gives back all it can still has to end between two characters.
#[test]
fn runs_give_back_whole_characters() {
    let mut random = Random(4);
    let strings = ["éb", "€€b", "b€", "éé", "😀b", "aéb", "é", "longer than 12 bytes, éb"].map(|text| text.as_bytes().to_vec());
    let views = Views::new(&strings, &mut random);
    for pattern in ["[^a]+\\B", "[^a]+(\\B|x)", "[^a]*\\B", "[^a]+?\\B", "[^a]{1,3}\\B", "[^a]+\\Bb", "([^a]+\\B)+"] {
        for regex in [Regex::extract(pattern, 0, ""), Regex::replace(pattern, "<\\0>", "g")] {
            check(&TextFunction::Regex(regex.unwrap().into()), &strings, &views, true, |_| true);
        }
    }
}

/// The first kernel has to stop whenever a character that isn't ASCII could make a difference, wherever it is.
#[test]
fn few_characters_that_are_not_ascii() {
    const PARTS: [&str; 27] = [
        "\\m", "\\M", "\\Y", "\\w", "\\d", "\\s", "\\w", "\\W", "\\S", "\\D", "a", "b", "1", " ", "ab", "b1 a", "[ab]", "[aé]", "[^b]", ".", "é", "", "$", "\\b", "\\B", "(?i:k)", "[[:word:]]",
    ];
    let rounds = std::env::var("REGEX_ROUNDS").map_or(6000, |rounds| rounds.parse().unwrap());
    let mut has_other = 0;
    for seed in 0..rounds {
        let mut random = Random(seed);
        let strings = (0..30).map(|i| {
            let len = random.below(9) + [0, 12, 25][i % 3];
            let mut chars: Vec<char> = (0..len).map(|_| ['a', 'b', '1', ' ', 'k'][random.below(5)]).collect();
            for _ in 0..random.below(3) {
                chars.insert(random.below(chars.len() + 1), ['é', '٣', '\u{a0}', '\u{212a}', '€'][random.below(5)]);
            }
            chars.into_iter().collect::<String>().into_bytes()
        });
        let strings: Vec<_> = strings.collect();
        let views = Views::new(&strings, &mut random);
        let pattern: String = (0..1 + random.below(3)).map(|_| regex(&mut random, seed as usize % 3, &PARTS)).collect();
        check_interpreter(&pattern, 0, "<\\0>", "g", &strings);
        for regex in [Regex::matches(&pattern, ""), Regex::extract(&pattern, 0, ""), Regex::replace(&pattern, "<\\0>", "g")] {
            let function = TextFunction::Regex(regex.unwrap().into());
            has_other += function.generate_other().is_some() as u64;
            check(&function, &strings, &views, seed % 20 == 0, |_| true);
        }
    }
    assert!(has_other > rounds * 2);
}

/// Text that isn't valid can give any result, but the kernels still have to end, and stay within their memory. The interpreter checks
/// that, and that it's the same result as in the compiled version.
#[test]
fn text_that_is_not_valid() {
    let rounds = std::env::var("REGEX_ROUNDS").map_or(600, |rounds| rounds.parse().unwrap());
    for seed in 0..rounds {
        let mut random = Random(seed);
        let byte = |random: &mut Random| [b'a', b' ', b'1', 0x80, 0xbf, 0xc3, 0xd0, 0xe2, 0xf0, 0xff, random.next() as u8][random.below(11)];
        let strings: Vec<Vec<u8>> = (0..30).map(|_| (0..random.below(40)).map(|_| byte(&mut random)).collect()).collect();
        let views = Views::new(&strings, &mut random);
        let pattern = regex(&mut random, 1 + seed as usize % 3, &PARTS);
        // It only has to come to an end.
        let interpreter = CalculatedRegex::replace("g").unwrap().interpreter(&[pattern.as_bytes(), b"<\\0>"]).unwrap();
        strings.iter().for_each(|text| interpreter.text(text, &mut RegexBuffers::default(), &mut vec![]));
        for regex in [Regex::matches(&pattern, ""), Regex::extract(&pattern, 0, ""), Regex::replace(&pattern, "<\\0>", "g")] {
            check(&TextFunction::Regex(regex.unwrap().into()), &strings, &views, true, |_| false);
        }
    }
}

/// These would take minutes if every search started from scratch, because there are a million matches. Or if every character of a
/// run was tried as its start.
#[test]
fn long_strings_take_linear_time() {
    const COUNT: usize = 1_000_000;
    let mut random = Random(3);
    let matches = [("(a+b)+", "x "), ("(a|b)+c?", "x "), ("\\w+?b", "x "), ("a.*?b", "x "), ("a([^x]*x|)", "xb "), ("a.*x|b", "ax "), ("(a|b| )*x|a", "xb "), ("(a|b)*?( |c)", "x")];
    let others = [("\\w+x", "éж字"), ("\\pL+?x", "éж字"), ("(\\w+) (\\w+) (\\w+)", "éж字"), ("\\w+$", "")];
    let cases = matches.map(|(pattern, each)| ("ab ", pattern, each)).into_iter().chain(others.map(|(pattern, each)| ("éж字", pattern, each)));
    for (piece, pattern, each) in cases {
        let strings = [piece.repeat(COUNT).into_bytes()];
        let views = Views::new(&strings, &mut random);
        let function = TextFunction::Regex(Regex::replace(pattern, "x", "g").unwrap().into());
        let WorkSize { strings: new, stack, bitmap } = function.work_size([strings[0].len()].into_iter());
        let mut memory = [new, stack, bitmap].map(Vec::<u8>::with_capacity);
        let [new, stack, bitmap] = memory.each_mut().map(|memory| memory.as_mut_ptr());
        let mut result = [0; 16];
        let kernel = Kernel::new(&function.generate().allocate(Pool::ALL));
        let other = function.generate_other().map(|other| Kernel::new(&other.allocate(Pool::ALL)));
        let other = || unsafe { other.as_ref().expect("the first one stopped").function::<TextFn>() };
        unsafe { run_text(&function, kernel.function(), other, &views.views[..1], result.as_mut_ptr(), &mut TextWork { strings: new, stack, bitmap }) };
        let result = text(&result);
        let expected = if each.is_empty() { "x".into() } else { each.repeat(COUNT) };
        assert!(unsafe { result.bytes() } == expected.as_bytes(), "{pattern}");
    }
}

#[test]
fn substrings() {
    let mut random = Random(11);
    for round in 0..600 {
        let strings = texts(&mut random);
        let views = Views::new(&strings, &mut random);
        let most = [3, 14, 40, 200][random.below(4)];
        let start = random.below(2 * most) as i64 - most as i64;
        let len = (random.below(3) > 0).then(|| random.below(most) as u64);
        check(&TextFunction::Substring(Substring::new(start, len)), &strings, &views, round % 4 == 0, |_| true);
    }
    // As in DuckDB.
    for (start, len, expected) in [
        (2, Some(3), "öü€"), (0, Some(2), "ä"), (-3, Some(2), "€😀"), (-10, Some(8), "äöü€"), (2, None, "öü€😀x"), (10, Some(2), ""), (-2, None, "😀x"), (2, Some(0), ""), (-10, None, "äöü€😀x"),
        (-10, Some(2), ""), (i64::MIN, Some(u64::MAX), "äöü€😀x"), (i64::MAX, None, ""), (3, Some(u64::MAX), "ü€😀x"),
    ] {
        let strings = ["äöü€😀x".as_bytes().to_vec()];
        let function = TextFunction::Substring(Substring::new(start, len));
        assert_eq!(function.apply_text(&strings[0]), expected.as_bytes(), "{start}, {len:?}");
        check(&function, &strings, &Views::new(&strings, &mut random), true, |_| true);
    }
}

/// The first or last characters, or all others.
#[test]
fn ends() {
    let mut random = Random(13);
    for round in 0..400 {
        let strings = texts(&mut random);
        let views = Views::new(&strings, &mut random);
        let most = [3, 14, 40, 200][random.below(4)];
        let count = random.below(2 * most) as i64 - most as i64;
        for substring in [Substring::left(count), Substring::right(count), Substring::between(count, Some(random.below(most) as i64))] {
            check(&TextFunction::Substring(substring), &strings, &views, round % 4 == 0, |_| true);
        }
    }
    let of = |substring: Substring| String::from_utf8(substring.apply("aéb".as_bytes()).to_vec()).unwrap();
    assert_eq!([2, -1, 0, 9, -9].map(|count| of(Substring::left(count))), ["aé", "aé", "", "aéb", ""]);
    assert_eq!([2, -1, 0, 9, -9].map(|count| of(Substring::right(count))), ["éb", "éb", "", "aéb", ""]);
}

/// Characters with one byte and with several, at the ends of strings with any number of them.
#[test]
fn trimmed() {
    let mut random = Random(14);
    for round in 0..500 {
        let characters: String = (0..1 + random.below(4)).map(|_| [" ", "x", "y", "é", "€", "\u{c3}", "0", "\n", "z", "è"][random.below(if round % 2 == 0 { 3 } else { 10 })]).collect();
        let some = |random: &mut Random| {
            let most = [1, 3, 20, 70][random.below(4)];
            let all: Vec<char> = characters.chars().collect();
            (0..random.below(most)).map(|_| all[random.below(all.len())]).collect::<String>()
        };
        let mut strings = texts(&mut random);
        strings.iter_mut().for_each(|text| *text = [some(&mut random).as_bytes(), text, some(&mut random).as_bytes()].concat());
        strings.extend((0..5).map(|_| some(&mut random).into_bytes()));
        let views = Views::new(&strings, &mut random);
        for (start, end) in [(true, true), (true, false), (false, true)] {
            check(&TextFunction::Trim(Trim::new(&characters, start, end).unwrap()), &strings, &views, round % 4 == 0, |_| true);
        }
    }
    assert!(Trim::new("", true, true).is_none());
}

/// In a page, the strings are right next to each other. So a function must not go on beyond the ends of one, although it looks like the same text there.
#[test]
fn among_others() {
    let mut random = Random(18);
    for round in 0..600 {
        let few = [["é", " ", "a"], ["€", "é", "è"], ["a", "b", "ab"]][random.below(3)];
        let all: Vec<&str> = (0..150).map(|_| { let most = 1 + random.below(3); few[random.below(most)] }).collect();
        let ends: Vec<usize> = std::iter::once(0).chain(all.iter().scan(0, |end, text| { *end += text.len(); Some(*end) })).collect();
        let mut memory = all.concat().into_bytes();
        memory.extend([(); TEXT_SLACK].map(|()| random.next() as u8));
        let ranges: Vec<Range<usize>> = (0..40).map(|_| {
            let first = random.below(all.len());
            ends[first]..ends[(first + random.below(16)).min(all.len())]
        }).collect();
        let strings: Vec<Vec<u8>> = ranges.iter().map(|range| memory[range.clone()].to_vec()).collect();
        let mut views = Views::new(&strings, &mut random);
        ranges.into_iter().zip(&mut views.views).for_each(|(range, view)| *view = Bytes::new(&memory[range]));
        views.memory = vec![memory];
        let [one, two, three] = [few[0], &few[..2].concat(), &few.concat()].map(|text| ConstantText::new(text.as_bytes()));
        let number = 1 + random.below(3);
        let functions = [
            TextFunction::Trim(Trim::new(&few[..1 + random.below(2)].concat(), true, true).unwrap()),
            TextFunction::Substring(Substring::new(number as i64, Some(random.below(6) as u64))),
            TextFunction::Substring(Substring::new(-(number as i64), Some(random.below(6) as u64))),
            TextFunction::Position(three.clone()),
            TextFunction::Split { delimiter: one, number: number as i64 },
            TextFunction::Split { delimiter: two.clone(), number: -(number as i64) },
            TextFunction::Replace(Replace::new(two.bytes(), b"-")),
            TextFunction::Capitalize,
            TextFunction::Reverse,
            TextFunction::Pad(Pad::new(random.below(20), few[0], random.below(2) == 0)),
        ];
        for function in functions {
            check(&function, &strings, &views, round % 4 == 0, |_| true);
        }
    }
}

/// Texts to look for: parts of these strings, and others. Some of them overlap with themselves.
fn needle(strings: &[Vec<u8>], random: &mut Random) -> Vec<u8> {
    let text = &strings[random.below(strings.len())];
    match random.below(4) {
        0 => ["", "a", "aa", "aba", " ", "é", ", ", "not in there"][random.below(8)].into(),
        1 => vec![random.next() as u8],
        _ => {
            let start = random.below(text.len() + 1);
            let most = [2, 4, 40][random.below(3)];
            text[start..text.len().min(start + 1 + random.below(most))].to_vec()
        }
    }
}

#[test]
fn searching_for_constants() {
    let mut random = Random(15);
    for round in 0..500 {
        let mut strings = [strings(&mut random), texts(&mut random)][random.below(2)].clone();
        strings.extend((0..6).map(|_| repetitive(&mut random)));
        let views = Views::new(&strings, &mut random);
        let [needle, other] = [(); 2].map(|()| self::needle(&strings, &mut random));
        let number = 1 + random.below(5) as i64;
        let delimiter = ConstantText::new(&needle);
        let functions = [
            TextFunction::Position(delimiter.clone()),
            TextFunction::Split { delimiter: delimiter.clone(), number },
            TextFunction::Split { delimiter, number: -number },
            TextFunction::Replace(Replace::new(&needle, &other)),
            TextFunction::Replace(Replace::new(&needle[..needle.len().min(1)], &other[..other.len().min(1)])),
        ];
        for function in functions {
            check(&function, &strings, &views, round % 4 == 0, |_| true);
        }
    }
    let replaced = |text: &str, from: &str, to: &str| String::from_utf8(Replace::new(from.as_bytes(), to.as_bytes()).apply(text.as_bytes())).unwrap();
    assert_eq!([replaced("aaaxa", "aa", "b"), replaced("aaaxa", "", "x"), replaced("aaaxa", "a", "")], ["baxa", "aaaxa", "x"]);
}

#[test]
fn new_strings() {
    let mut random = Random(16);
    for round in 0..500 {
        let strings = texts(&mut random);
        let views = Views::new(&strings, &mut random);
        let fill = ["", " ", "0", "xy", "é", "a€", "longer than 16 bytes"][random.below(7)];
        let [most, most_repeated] = [[4, 14, 60, 300][random.below(4)], [3, 12, 70][random.below(3)]];
        let len = random.below(most);
        let functions = [
            TextFunction::Reverse,
            TextFunction::Digest([DigestKind::Md5, DigestKind::Sha1, DigestKind::Sha224, DigestKind::Sha256, DigestKind::Sha384, DigestKind::Sha512][round % 6]),
            TextFunction::Encode([Encoding::Base64, Encoding::Hex][round % 2]),
            TextFunction::Capitalize,
            TextFunction::Pad(Pad::new(len, fill, random.below(2) == 0)),
            TextFunction::Repeat(random.below(most_repeated) as u32),
        ];
        // Bytes that aren't valid only have to stay within the memory.
        let byte = |random: &mut Random| [b'a', b'Z', b' ', 0x80, 0xbf, 0xc3, 0xe2, 0xf0, 0xff, random.next() as u8][random.below(10)];
        let invalid: Vec<Vec<u8>> = (0..30).map(|_| (0..random.below(40)).map(|_| byte(&mut random)).collect()).collect();
        let invalid_views = Views::new(&invalid, &mut random);
        for function in functions {
            check(&function, &strings, &views, round % 4 == 0, |_| true);
            check(&function, &invalid, &invalid_views, round % 4 == 0, |_| false);
        }
    }
    let capitalized = |text: &str| String::from_utf8(TextFunction::Capitalize.apply_text(text.as_bytes())).unwrap();
    assert_eq!(capitalized("hello wORLD o'neil x-ray_2ND 3rd élan ÉCOLE straße"), "Hello World O'Neil X-Ray_2nd 3rd Élan École Straße");
}

#[test]
fn encoded_texts() {
    let mut random = Random(20);
    for round in 0..1000 {
        let encoding = [Encoding::Base64, Encoding::Hex][round % 2];
        let mut strings: Vec<Vec<u8>> = texts(&mut random).iter().map(|text| TextFunction::Encode(encoding).apply_text(text)).collect();
        for text in &mut strings {
            // Some of them become wrong.
            if !text.is_empty() && random.below(4) == 0 {
                let at = if random.below(2) == 0 { random.below(text.len()) } else { text.len() - 1 - random.below(text.len().min(4)) };
                text[at] = [b'=', b'F', b' ', b'-', b'@', b'G', 0, 0x7f, 0x80, 0xc3, 0xff][random.below(11)];
            }
            if random.below(20) == 0 {
                text.pop();
            }
        }
        let (views, is_right) = (Views::new(&strings, &mut random), |text: &[u8]| TextFunction::IsEncoded(encoding).apply(text) == 1);
        assert!(strings.iter().filter(|text| is_right(text)).count() * 2 >= strings.len());
        check(&TextFunction::IsEncoded(encoding), &strings, &views, round % 8 < 2, |_| true);
        check(&TextFunction::Decode(encoding), &strings, &views, round % 8 < 2, |text| is_right(text));
        for text in texts(&mut random) {
            let encoded = TextFunction::Encode(encoding).apply_text(&text);
            assert!(is_right(&encoded) && TextFunction::Decode(encoding).apply_text(&encoded) == text);
        }
    }
}

/// The table with a number for each part of both texts.
fn simple_distance(a: &str, b: &str) -> i64 {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<i64> = (0..=b.len() as i64).collect();
    for (number, character) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], number as i64 + 1);
        for at in 0..b.len() {
            let replaced = diagonal + (b[at] != character) as i64;
            diagonal = row[at + 1];
            row[at + 1] = replaced.min(diagonal + 1).min(row[at] + 1);
        }
    }
    row[b.len()]
}

#[test]
fn differences_between_texts() {
    let mut random = Random(21);
    for round in 0..600 {
        let characters = [&["a", "b"][..], &["a", "b", "c", "d", "e"], &["a", "b", "ł", "€", "😀"]][random.below(3)];
        let rows: Vec<Row> = (0..random.below(20)).map(|_| {
            let text = |random: &mut Random| {
                let most = [4, 20, 70, 200][random.below(4)];
                (0..random.below(most)).map(|_| characters[random.below(characters.len())]).collect::<String>()
            };
            let first = text(&mut random);
            // Often, only a few characters are different.
            let second = if random.below(3) == 0 { text(&mut random) } else {
                let mut changed: Vec<char> = first.chars().collect();
                for _ in 0..random.below(5) {
                    let at = random.below(changed.len() + 1);
                    if at < changed.len() && random.below(2) == 0 { changed[at] = 'c' } else { changed.insert(at, 'b') }
                }
                changed.into_iter().collect()
            };
            Row { texts: vec![first.into_bytes(), second.into_bytes()], numbers: vec![], present: vec![] }
        }).collect();
        let expected = |row: &Row| {
            let [first, second] = [0, 1].map(|text| str::from_utf8(&row.texts[text]).unwrap());
            Some(simple_distance(first, second).to_le_bytes().to_vec())
        };
        check_rows(RowFunction::Levenshtein, &rows, round % 4 == 0, &mut random, &expected);
    }
}

#[test]
fn common_divisors() {
    let mut random = Random(22);
    for round in 0..200 {
        let mut number = |other: i64| match random.below(5) {
            0 => [0, 1, -1, i64::MIN, i64::MAX, 1 << 62, 6, -4][random.below(8)],
            1 => random.next() as i64 >> random.below(64),
            2 => other.wrapping_mul(random.below(1000) as i64),
            _ => random.below(1000) as i64 - 300,
        };
        let rows: Vec<Row> = (0..40).map(|_| {
            let first = number(0);
            Row { texts: vec![], numbers: vec![first, number(first)], present: vec![] }
        }).collect();
        let expected = |row: &Row| {
            let (mut a, mut b) = (row.numbers[0].unsigned_abs(), row.numbers[1].unsigned_abs());
            while b != 0 {
                (a, b) = (b, a % b);
            }
            Some(a.to_le_bytes().to_vec())
        };
        check_rows(RowFunction::Gcd, &rows, round % 4 == 0, &mut random, &expected);
    }
}

#[test]
fn uuids() {
    let mut random = Random(23);
    for round in 0..100 {
        let rows: Vec<Row> = (0..40).map(|_| Row { texts: vec![], numbers: vec![random.next() as i64, random.next() as i64], present: vec![] }).collect();
        check_rows(RowFunction::Uuid, &rows, round % 4 == 0, &mut random, &|row| Some(applied(RowFunction::Uuid, row)));
    }
}

/// Characters that are often in these texts, and sometimes others.
fn characters(texts: &[Vec<u8>], random: &mut Random) -> String {
    let there: Vec<char> = texts.iter().flat_map(|text| String::from_utf8(text.clone()).unwrap().chars().collect::<Vec<_>>()).collect();
    let most = [2, 5, 20, 80][random.below(4)];
    (0..random.below(most)).map(|_| match random.below(3) {
        0 => ['a', 'b', '-', '\0', '\u{7f}', '\u{80}', 'é', '€', '\u{ffff}', '😀', char::MAX][random.below(11)],
        1 => char::from_u32(random.below(0x3000) as u32).unwrap(),
        _ => there.get(random.below(there.len() + 1)).copied().unwrap_or(' '),
    }).collect()
}

#[test]
fn other_characters() {
    let mut random = Random(18);
    let byte = |random: &mut Random| [b'a', b' ', 0x80, 0xbf, 0xc3, 0xe2, 0xf0, 0xff, random.next() as u8][random.below(9)];
    for round in 0..1000 {
        let mut strings = texts(&mut random);
        let more: Vec<Vec<u8>> = (0..6).map(|_| characters(&strings, &mut random).into_bytes()).collect();
        strings.extend(more);
        let [from, to] = [(); 2].map(|()| characters(&strings, &mut random).into_bytes());
        let function = TextFunction::Translate(Translate::new(&from, &to));
        check(&function, &strings, &Views::new(&strings, &mut random), round % 4 == 0, |_| true);
        let invalid: Vec<Vec<u8>> = (0..30).map(|_| (0..random.below(40)).map(|_| byte(&mut random)).collect()).collect();
        check(&function, &invalid, &Views::new(&invalid, &mut random), round % 4 == 0, |_| false);

        // The same if the characters aren't constant.
        let function = RowFunction::Translate;
        let rows: Vec<Row> = (0..random.below(30)).map(|_| {
            let [from, to] = [(); 2].map(|()| characters(&strings, &mut random).into_bytes());
            Row { texts: vec![strings[random.below(strings.len())].clone(), from, to], numbers: vec![], present: vec![] }
        }).collect();
        check_rows(function, &rows, round % 4 == 0, &mut random, &|row| Some(applied(function, row)));
    }
    let translated = |text: &str, from: &str, to: &str| String::from_utf8(Translate::new(from.as_bytes(), to.as_bytes()).apply(text.as_bytes())).unwrap();
    assert_eq!([translated("(030) 12", "() ", "-"), translated("Äpfel", "äÄ", "aA"), translated("aab", "aa", "xy"), translated("abc", "", "x")], ["-03012", "Apfel", "xxb", "abc"]);
}

#[test]
fn numbers_of_characters() {
    let mut random = Random(19);
    let characters: Vec<char> = ('\0'..=char::MAX).filter(|char| (*char as u32) < 0x1_0000 || (*char as u32).is_multiple_of(97)).collect();
    for (number, some) in characters.chunks(2000).enumerate() {
        let after = ["", "a", "é😀", "more than twelve bytes"][number % 4];
        let mut strings: Vec<Vec<u8>> = some.iter().map(|char| format!("{char}{after}").into_bytes()).collect();
        strings.push(vec![]);
        check(&TextFunction::CodePoint, &strings, &Views::new(&strings, &mut random), number < 4, |_| true);
    }
    let invalid: Vec<Vec<u8>> = (0..1000).map(|_| (0..random.below(20)).map(|_| random.next() as u8 | 0x80).collect()).collect();
    check(&TextFunction::CodePoint, &invalid, &Views::new(&invalid, &mut random), true, |_| false);
}

/// Functions of several values in a row, with random ones for all of them.
#[test]
fn several_values() {
    const FUNCTIONS: [RowFunction; 8] =
        [RowFunction::Substring, RowFunction::Part, RowFunction::Repeat, RowFunction::Position, RowFunction::Replace, RowFunction::Split, RowFunction::Extreme { largest: true }, RowFunction::Extreme { largest: false }];
    let mut random = Random(17);
    for round in 0..1000 {
        let function = FUNCTIONS[round % FUNCTIONS.len()];
        let mut strings = texts(&mut random);
        strings.extend((0..6).map(|_| repetitive(&mut random)));
        let rows: Vec<Row> = (0..random.below(40)).map(|_| {
            let mut texts = vec![strings[random.below(strings.len())].clone()];
            for _ in 1..function.texts() {
                texts.push(if random.below(3) == 0 { texts[0].clone() } else { needle(&strings, &mut random) });
            }
            let mut number = || match random.below(6) {
                // The length of a text times the last two can look like a small number.
                0 => [i64::MIN, i64::MAX, 0, -1, 1 << 40, i64::MIN + 1, (1 << 62) + 1][random.below(7)],
                _ => random.below(30) as i64 - 5,
            };
            let numbers = (0..function.numbers()).map(|_| number()).collect();
            Row { texts, numbers, present: if function.nulls() == Nulls::Result { vec![] } else { (0..function.texts()).map(|_| random.below(4) > 0).collect() } }
        }).collect();
        let expected = |row: &Row| match row.present[..] {
            [true, false] => Some(row.texts[0].clone()),
            [false, true] => Some(row.texts[1].clone()),
            [false, false] => None,
            _ => Some(applied(function, row)),
        };
        check_rows(function, &rows, round % 4 == 0, &mut random, &expected);
    }
}

/// Every character on its own and next to others, and random strings.
#[test]
fn upper_and_lower() {
    let mut random = Random(12);
    let characters: Vec<char> = ('\0'..=char::MAX).filter(|char| (*char as u32) < 0x3_0000 || (*char as u32).is_multiple_of(97)).collect();
    for function in [TextFunction::Case(Case::Upper), TextFunction::Case(Case::Lower), TextFunction::Case(Case::WithoutAccents), TextFunction::Capitalize, TextFunction::Reverse] {
        for (number, some) in characters.chunks(2000).enumerate() {
            let around = |char: &char| match number % 3 {
                0 => format!("{char}"),
                1 => format!("aZ{char}"),
                _ => format!("{char}{char}[more than Twelve bytes]@{char}"),
            };
            let strings: Vec<Vec<u8>> = some.iter().map(|char| around(char).into_bytes()).collect();
            check(&function, &strings, &Views::new(&strings, &mut random), number == 0, |_| true);
        }
        for round in 0..600 {
            let strings = texts(&mut random);
            check(&function, &strings, &Views::new(&strings, &mut random), round % 4 == 0, |_| true);
            // Bytes that aren't valid only have to stay within the memory.
            let byte = |random: &mut Random| [b'a', b'Z', 0x80, 0xbf, 0xc3, 0xe2, 0xf0, 0xff, random.next() as u8][random.below(9)];
            let strings: Vec<Vec<u8>> = (0..30).map(|_| (0..random.below(40)).map(|_| byte(&mut random)).collect()).collect();
            check(&function, &strings, &Views::new(&strings, &mut random), round % 4 == 0, |_| false);
        }
    }
}

/// Casts between texts and bytes, and whether bytes are text.
#[test]
fn bytes() {
    let mut random = Random(14);
    const PARTS: [&str; 16] = ["\\x", "\\x41", "\\xfF", "\\xzz", "\\\\", "\\", "\\101", "\\377", "\\400", " ", "41", "a", "é", "x", "0", "a longer part of a text"];
    for round in 0..200 {
        let is_usual = round % 2 == 0;
        let written = |random: &mut Random| -> Vec<u8> {
            let bytes: Vec<u8> = (0..random.below(50)).map(|_| random.next() as u8).collect();
            match random.below(if is_usual { 2 } else { 4 }) {
                0 => blobs::written(&bytes),
                // Without a backslash.
                1 => bytes.into_iter().map(|byte| if byte == b'\\' { b'/' } else { byte }).collect(),
                2 => (0..random.below(6)).map(|_| PARTS[random.below(PARTS.len())]).collect::<String>().into_bytes(),
                _ => {
                    let mut text = blobs::written(&bytes);
                    let at = random.below(text.len());
                    text[at] = b"gG \\x0\xff"[random.below(7)];
                    text
                }
            }
        };
        let texts: Vec<Vec<u8>> = (0..30).map(|_| written(&mut random)).collect();
        let views = Views::new(&texts, &mut random);
        check(&TextFunction::ReadBytes, &texts, &views, is_usual, |_| true);
        for explains in [true, false] {
            let function = TextFunction::Parse { ty: Type::Blob, explains };
            let kernel = Kernel::new(&function.generate().allocate(Pool::ALL));
            let mut memory = vec![0u8; function.work_size(texts.iter().map(Vec::len)).strings];
            let mut work = TextWork { strings: memory.as_mut_ptr(), stack: null_mut(), bitmap: null_mut() };
            let mut results = vec![[7u64; 2]; texts.len()];
            unsafe { run_text(&function, kernel.function(), || unreachable!("it has no other one"), &views.views[..texts.len()], results.as_mut_ptr().cast(), &mut work) };
            for (text, [_, error]) in texts.iter().zip(results) {
                let context = String::from_utf8_lossy(text);
                assert_eq!(error == 0, blobs::read(text).is_some(), "{context}");
                if error != 0 && explains {
                    let error = unsafe { error_at(error) }.to_string();
                    assert!(error.contains("to BLOB. `convert_to(s, 'UTF8')`"), "{error}");
                }
            }
        }
    }
    // Texts where a single byte is different, at any place.
    for round in 0..400 {
        let mut texts = texts(&mut random);
        for text in texts.iter_mut().filter(|text| !text.is_empty()) {
            let at = random.below(text.len());
            match random.below(4) {
                0 => text[at] = [0x80, 0xbf, 0xc0, 0xc1, 0xc2, 0xe0, 0xed, 0xef, 0xf0, 0xf4, 0xf5, 0xff, random.next() as u8][random.below(13)],
                1 => text.truncate(at),
                2 => drop(text.remove(at)),
                _ => {}
            }
        }
        check(&TextFunction::IsUtf8, &texts, &Views::new(&texts, &mut random), round % 8 == 0, |_| true);
    }
    // All pairs of bytes, and the first bytes that matter with all others after them.
    let all = (0..=u16::MAX).map(|pair| pair.to_le_bytes().to_vec());
    let longer = [0xe0u8, 0xe1, 0xed, 0xef, 0xf0, 0xf1, 0xf3, 0xf4, 0xf5].into_iter().flat_map(|first| (0..=u8::MAX).flat_map(move |second| [0x7f, 0x80, 0xbf, 0xc0].into_iter().flat_map(move |third| {
        [vec![first, second, third], vec![first, second, third, 0x80], vec![first, second, 0x80, third, b'a']]
    })));
    for texts in all.chain(longer).collect::<Vec<_>>().chunks(1000) {
        for before in [0, 13, 14, 15] {
            let texts: Vec<Vec<u8>> = texts.iter().map(|text| [&vec![b'a'; before][..], text].concat()).collect();
            check(&TextFunction::IsUtf8, &texts, &Views::new(&texts, &mut random), false, |_| true);
        }
    }
}

/// Something like a value of this type. The usual ways to write it if `usual`, where the kernel can't leave it to the simple version.
fn written(ty: Type, usual: bool, random: &mut Random) -> String {
    let digits = |random: &mut Random, most: usize| (0..1 + random.below(most)).map(|_| char::from(b'0' + random.below(10) as u8)).collect::<String>();
    let sign = |random: &mut Random| if random.below(3) == 0 { "-" } else { "" };
    let mut text = match ty {
        // Also with a point, as some programs write them.
        Type::Int32 if random.below(4) == 0 => format!("{}{}.{}", sign(random), random.below(100_000_000), ["", "0", "00", "5", "49"][random.below(5)]),
        Type::Int64 if random.below(4) == 0 => format!("{}{}.{}", sign(random), random.next() >> 24 >> random.below(39), ["", "0", "5"][random.below(3)]),
        Type::Int32 => format!("{}{}", sign(random), random.next() as u32 >> (1 + random.below(31))),
        Type::Int64 => format!("{}{}", sign(random), random.next() >> (1 + random.below(63))),
        // Those from 2^63 on are left to the simple version.
        Type::UInt64 if usual => (random.next() >> (1 + random.below(63))).to_string(),
        Type::UInt64 => format!("{}{}", sign(random), random.next() >> random.below(64)),
        Type::Decimal { digits, scale } => {
            let whole = random.next() % 10u64.pow((digits - scale).min(9) as u32);
            let after = if random.below(4) > 0 { format!(".{:01$}", random.next() % 10u64.pow(scale.min(5) as u32), scale.min(5) as usize) } else { String::new() };
            format!("{}{}{after}", sign(random), whole)
        }
        Type::Float32 | Type::Float64 => {
            let (most, most_after) = ([2, 7, 10][random.below(3)], [3, 8][random.below(2)]);
            let after = if random.below(4) > 0 { format!(".{}", digits(random, most_after)) } else { String::new() };
            let whole = digits(random, most);
            format!("{}{whole}{after}", sign(random))
        }
        Type::Boolean => ["true", "false", "TRUE", "False", "t", "F", "1", "0", "yes", "No", "y", "n"][random.below(12)].to_string(),
        Type::Date | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) => {
            let (year, month, day) = (1700 + random.below(500), 1 + random.below(12), 1 + random.below(28));
            let time = format!("{}{:02}:{:02}:{:02}", ["T", " "][random.below(2)], random.below(24), random.below(60), random.below(60));
            let after = if random.below(2) == 0 { format!(".{}", digits(random, 9)) } else { String::new() };
            let zone = ["", "", "Z"][random.below(3)];
            format!("{year:04}-{month:02}-{day:02}{}", if random.below(3) == 0 { String::new() } else { format!("{time}{after}{zone}") })
        }
        Type::Time | Type::TimeNs => {
            let after = if random.below(2) == 0 { format!(".{}", digits(random, 9)) } else { String::new() };
            format!("{:02}:{:02}:{:02}{after}", random.below(24), random.below(60), random.below(60))
        }
        Type::Text | Type::Blob | Type::Json | Type::Interval(_) | Type::List(_) | Type::LargeDecimal { .. } | Type::Struct(_) | Type::Map(_) | Type::Small(_) => unreachable!(),
    };
    if usual {
        return text;
    }
    // Everything that could go wrong somewhere: characters that are missing, twice, or others.
    for _ in 0..random.below(3) {
        let characters: Vec<char> = text.chars().collect();
        let at = random.below(characters.len() + 1);
        let other = *[".", "-", "+", "e", "E5", "e-3", "0", "9", "00000000", " ", "\t", "a", "é", ":", "Z", "+02", "-05:30", " Asia/Tokyo", "12345678901234567890", "/", "_", "\0"].iter().nth(random.below(22)).unwrap();
        let (before, after) = (characters[..at].iter().collect::<String>(), characters[at..].iter().skip(random.below(2)).collect::<String>());
        text = before + other + &after;
    }
    match random.below(40) {
        0 => String::new(),
        1 => format!("  {text} "),
        2 => ["nan", "-inf", "Infinity", "NULL", "1e400", "1e-400", ".5", "5.", "-", ".", "2147483648", "-2147483648", "9223372036854775808", "-9223372036854775808", "18446744073709551615", "18446744073709551616", "0000-01-01", "2023-02-29",
            // Just above the middle between two floats with 32 bits. With 64, that's gone.
            "1.00000005960464478", "16777217.0000000001"][random.below(20)].into(),
        _ => text,
    }
}

/// Casts of text. The kernels have to agree with the simple version, and do the usual strings on their own.
#[test]
fn casts() {
    let decimal = |digits, scale| Type::Decimal { digits, scale };
    let zone = |name| Zone::named(name).unwrap();
    let types = [
        Type::TimestampTz(Zone::utc()), Type::TimestampTz(zone("Europe/Warsaw")), Type::TimestampTz(zone("Africa/Casablanca")), Type::TimestampTzNs(zone("Asia/Kolkata")), Type::TimestampTzNs(zone("Australia/Lord_Howe")),
        Type::Int32, Type::Int64, Type::UInt64, Type::Float32, Type::Float64, Type::Boolean, Type::Date, Type::Time, Type::TimeNs, Type::Timestamp, Type::TimestampNs, decimal(9, 2), decimal(18, 4), decimal(4, 4), decimal(18, 18), decimal(5, 0), decimal(38, 3),
    ];
    let mut random = Random(13);
    for ty in types {
        let function = TextFunction::Parse { ty, explains: true };
        let code = function.generate();
        let kernel = Kernel::new(&code.allocate(Pool::ALL));
        let (mut converted, mut failed) = (0, 0);
        for round in 0..600 {
            let usual = round % 3 == 0;
            let strings: Vec<Vec<u8>> = (0..1 + random.below(60)).map(|_| written(ty, usual, &mut random).into_bytes()).collect();
            let views = Views::new(&strings, &mut random);
            let texts = &views.views[..strings.len()];
            let mut memory = vec![0u8; function.work_size(strings.iter().map(Vec::len)).strings];
            let mut work = TextWork { strings: memory.as_mut_ptr(), stack: null_mut(), bitmap: null_mut() };
            let mut results = vec![[7u64; 2]; strings.len()];
            unsafe { run_text(&function, kernel.function(), || unreachable!("there's no other kernel"), texts, results.as_mut_ptr().cast(), &mut work) };
            assert!(work.strings <= memory.as_mut_ptr_range().end);
            for (string, [value, error]) in strings.iter().zip(&results) {
                let shown = String::from_utf8_lossy(string);
                let result = if *error == 0 { Some(*value as i64) } else { None };
                assert_eq!(result, parse_text(string, ty), "{shown:?} to {ty}");
                if let None = result {
                    let error = match unsafe { error_at(*error) } {
                        Error::NotConverted(error) => error,
                        // It has up to 38 digits, so there's another way.
                        Error::OutOfRange if matches!(ty, Type::Decimal { digits: 19.., .. }) => {
                            failed += 1;
                            continue;
                        }
                        other => panic!("{other} isn't about a conversion"),
                    };
                    assert!(error == "an empty string" || error.contains(&shown.chars().take(20).collect::<String>()) && error.ends_with(&format!("to {ty}")), "{error}");
                }
                (converted, failed) = (converted + result.is_some() as usize, failed + result.is_none() as usize);
            }
            // The errors can be in other places, or have no text.
            let known = |results: &[[u64; 2]]| results.iter().map(|[value, error]| (*value, *error != 0)).collect::<Vec<_>>();
            let (silent, mut others) = (TextFunction::Parse { ty, explains: false }, vec![[7u64; 2]; strings.len()]);
            assert_eq!(silent.work_size(strings.iter().map(Vec::len)).strings, 0);
            let mut nothing = TextWork { strings: null_mut(), stack: null_mut(), bitmap: null_mut() };
            unsafe { run_text(&silent, kernel.function(), || unreachable!("there's no other kernel"), texts, others.as_mut_ptr().cast(), &mut nothing) };
            assert_eq!(known(&others), known(&results));
            // The kernel on its own, starting anywhere.
            let start = random.below(strings.len());
            let mut own = vec![[7u64; 2]; strings.len()];
            let mut run = |interpret: bool| {
                let arguments = [texts[start..].as_ptr() as u64, (strings.len() - start) as u64, own.as_mut_ptr() as u64, &raw mut work as u64];
                if !interpret {
                    return unsafe { kernel.function::<TextFn>()(texts[start..].as_ptr(), strings.len() - start, own.as_mut_ptr().cast(), &mut work) };
                }
                let bytes = own.as_ptr_range();
                let ranges = [views.ranges(), function.memory(), vec![bytes.start as usize..bytes.end as usize]].concat();
                unsafe { code.interpret(&arguments, &ranges) as usize }
            };
            let left = run(false);
            if round % 4 == 0 {
                assert_eq!(run(true), left);
            }
            let done = strings.len() - start - left;
            assert_eq!(known(&own[..done]), known(&results[start..start + done]));
            // Floats with 32 bits can seem to be exactly between two of them, and what comes after the end can look like a part of the time.
            let is_unusual = |number: usize| match ty {
                Type::Decimal { .. } => strings[number].len() > 15,
                Type::Date | Type::Time | Type::TimeNs | Type::Timestamp | Type::TimestampNs | Type::TimestampTz(_) | Type::TimestampTzNs(_) => b".Z".contains(&views.memory[number][strings[number].len()]),
                _ => ty == Type::Float32,
            };
            assert!(!usual || left == 0 || is_unusual(start + done), "{:?} to {ty} is unusual", String::from_utf8_lossy(&strings[start + done]));
        }
        assert!(converted > 3000 && failed > 1000, "{ty}: {converted} and {failed}");
    }
}

/// In a column, the next string often starts right after the end of one. If that's a point after 16 digits, it's no part of the number.
#[test]
fn floats_in_front_of_a_point() {
    let mut random = Random(20);
    for ty in [Type::Float32, Type::Float64] {
        let function = TextFunction::Parse { ty, explains: true };
        let kernel = Kernel::new(&function.generate().allocate(Pool::ALL));
        for string in ["1234567890123456", "-1234567890123456", "123456789.123456", "123456789012345", "12345678901234567", "1234567"] {
            let mut views = Views::new(&[string.as_bytes().to_vec()], &mut random);
            views.memory[0][string.len()..].fill(b'5');
            views.memory[0][string.len()] = b'.';
            let mut result = [7u64; 2];
            let mut work = TextWork { strings: null_mut(), stack: null_mut(), bitmap: null_mut() };
            unsafe { run_text(&function, kernel.function(), || unreachable!("there's no other kernel"), views.all(), result.as_mut_ptr().cast(), &mut work) };
            assert_eq!((result[0] as i64, result[1]), (parse_text(string.as_bytes(), ty).unwrap(), 0), "{string} to {ty}");
        }
    }
}

/// The kernel looks for the point among the first 16 characters. If it comes right after them, the kernel leaves the string to the simple version. But until it
/// knows that, it must not take the number of digits after the point for less than 0, and read what's in front of the table of powers.
#[test]
fn decimals_with_a_point_after_16_digits() {
    let mut random = Random(19);
    for (digits, scale) in [(18, 0), (18, 2), (18, 18), (5, 0), (38, 3)] {
        let ty = Type::Decimal { digits, scale };
        let function = TextFunction::Parse { ty, explains: true };
        let code = function.generate();
        for string in ["1234567890123456.", "-1234567890123456.5", "0000000000000001.25", "1234567890123456.7890123456789"] {
            let views = Views::new(&[string.as_bytes().to_vec()], &mut random);
            let mut result = [7u64; 2];
            let mut work = TextWork { strings: null_mut(), stack: null_mut(), bitmap: null_mut() };
            let arguments = [views.views.as_ptr() as u64, 1, result.as_mut_ptr() as u64, &raw mut work as u64];
            let start = result.as_ptr() as usize;
            let left = unsafe { code.interpret(&arguments, &[views.ranges(), function.memory(), vec![start..start + size_of_val(&result)]].concat()) };
            assert_eq!(left, 1, "{string} to {ty}");
        }
    }
}

#[test]
fn functions() {
    for seed in 0..50 {
        let mut random = Random(seed);
        let strings = [strings(&mut random), texts(&mut random)].concat();
        let views = Views::new(&strings, &mut random);
        assert!(views.all().iter().zip(&strings).all(|(view, text)| unsafe { view.bytes() } == *text));
        let mut functions = vec![TextFunction::Length, TextFunction::Characters, TextFunction::Hash, TextFunction::LongHash];
        functions.extend([1, 7, 31, 32, 63, 64].map(TextFunction::Prefix));
        functions.extend(strings.iter().map(|text| TextFunction::Equals(text[..].into())));
        for function in functions {
            check(&function, &strings, &views, true, |_| true);
        }
    }
}

/// Some strings have numbers in the same order, and any other one has its place between them.
#[test]
fn numbers_with_the_same_order() {
    let mut calculated = 0;
    for seed in 0..120 {
        let random = &mut Random(seed);
        // Dates and times in a few forms, sometimes with something else among them.
        let time = |random: &mut Random| {
            let mut below = |n: usize| random.below(n);
            let day = format!("20{:02}-{:02}-{:02}", 19 + below(8), 1 + below(12), 1 + below(28));
            match seed % 5 {
                0 => day,
                1 => format!("{day} {:02}:{:02}:{:02}", below(24), below(60), below(60)),
                2 => format!("{day}T{:02}:{:02}:{:02}.{:09}Z", below(24), below(60), below(60), below(1_000_000_000)),
                3 => day[..[4, 7, 10][below(3)]].to_string(),
                _ => format!("{}/{}/20{:02}", 1 + below(12), 1 + below(28), 19 + below(8)),
            }
        };
        let mut some: Vec<Vec<u8>> = (0..random.below(50)).map(|_| time(random).into_bytes()).collect();
        if seed % 7 == 0 {
            some.extend(strings(random));
        }
        // Their numbers are nearly too large, or a bit.
        if seed % 7 == 1 {
            let len = 5 + random.below(5);
            some = (0..40).map(|_| (0..len).map(|_| random.next() as u8).collect()).collect();
        }
        let forms = some.chunks(7).map(|some| some.iter().fold(TextForms::default(), |mut forms, text| { forms.add(text); forms })).fold(TextForms::default(), TextForms::and);
        some.sort();
        some.dedup();
        let of_forms = forms.numbers();
        calculated += of_forms.is_some() as usize;
        // Most others are nearly the same as one of them.
        let mut all = [some.clone(), strings(random), (0..40).map(|_| time(random).into_bytes()).collect()].concat();
        for _ in 0..60 {
            let mut text = all[random.below(all.len())].clone();
            match random.below(3) {
                0 => text.push(random.next() as u8),
                1 => drop(text.pop()),
                _ if text.is_empty() => {}
                _ => {
                    let at = random.below(text.len());
                    text[at] = text[at].wrapping_add([1, 255, 9, 100][random.below(4)]);
                }
            }
            all.push(text);
        }
        let views = Views::new(&all, random);
        let sorted = TextNumbers::sorted(&some.iter().map(|text| &text[..]).collect::<Vec<_>>());
        for numbers in of_forms.into_iter().chain([sorted]) {
            for text in &all {
                let number = numbers.of(text);
                assert!((numbers.bounds().min..=numbers.bounds().max).contains(&number));
                for other in &some {
                    assert_eq!(number.cmp(&numbers.of(other)), text.cmp(other), "{} and {}, {numbers:?}", String::from_utf8_lossy(text), String::from_utf8_lossy(other));
                }
            }
            check(&TextFunction::Number(numbers.into()), &all, &views, true, |_| true);
        }
    }
    assert!(calculated > 80, "{calculated}");
}

#[test]
fn ranges_and_lists() {
    for seed in 0..60 {
        let random = &mut Random(seed);
        let strings = [strings(random), texts(random)].concat();
        let views = Views::new(&strings, random);
        // Constants of different sizes need different code.
        let mut pick = |most: usize| loop {
            let text = &strings[random.below(strings.len())];
            if text.len() <= most {
                return TextEnd::new(text, random.below(2) == 0);
            }
        };
        for i in 0..40 {
            let most = [4, 12, 1000][i % 3];
            let range = match i % 4 {
                0 => TextRange { from: Some(pick(most)), to: None },
                1 => TextRange { from: None, to: Some(pick(most)) },
                _ => TextRange { from: Some(pick(most)), to: Some(pick(most)) },
            };
            check(&TextFunction::Within(range.clone()), &strings, &views, i < 8, |_| true);

            let other = TextRange { from: (i % 5 > 0).then(|| pick(most)), to: (i % 7 > 0).then(|| pick(most)) };
            let [and, or] = [range.clone().and(other.clone()), range.clone().or(other.clone())];
            let mut ends = [pick(1000).text, pick(1000).text];
            ends.sort();
            let [min, max] = &ends;
            let is_between = strings.iter().any(|text| **min <= **text && **text <= **max && range.contains(text));
            assert!(range.overlaps(Some(min), Some(max)) || !is_between, "{range:?} from {min:?} to {max:?}");
            for text in &strings {
                assert_eq!(and.contains(text), range.contains(text) && other.contains(text), "{text:?} in {range:?} and {other:?}");
                assert!(or.contains(text) || !range.contains(text) && !other.contains(text), "{text:?} in {range:?} or {other:?}");
                let start = TextRange::starting_with(&pick(most).text);
                assert_eq!(start.contains(text), text.starts_with(&start.from.as_ref().unwrap().text), "{text:?} in {start:?}");
            }
        }
        for i in 0..12 {
            let size = [1, 3, 4, 5, 9, 50][i % 6];
            let texts = (0..size).map(|_| pick([4, 12, 1000][i % 3]).text).collect();
            check(&TextFunction::In(TextList::new(texts).into()), &strings, &views, i < 6, |_| true);
        }
    }
}

#[test]
fn patterns() {
    let mut matching = 0;
    for seed in 0..150 {
        let random = &mut Random(seed);
        // Also bytes that aren't UTF-8. What these match doesn't matter.
        let texts = texts(random);
        let strings = [strings(random), texts.clone()].concat();
        let views = Views::new(&strings, random);
        let is_text = |text: &[u8]| std::str::from_utf8(text).is_ok();
        for i in 0..60 {
            let pattern = pattern(str::from_utf8(&texts[random.below(texts.len())]).unwrap(), random);
            let function = TextFunction::Like(Pattern::new(&pattern, Some('\\'), i % 2 == 0).into());
            check(&function, &strings, &views, i < 6, is_text);
            matching += texts.iter().filter(|text| function.apply(text) == 1).count();
        }
    }
    println!("{matching} matches");
    assert!(matching > 30_000);
}

/// With only a few different letters, there are many places that almost match.
#[test]
fn similar_places() {
    let random = &mut Random(1);
    let mut matching = 0;
    for _ in 0..400 {
        let mut word = |letters: &[u8], most: usize| (0..random.below(most)).map(|_| letters[random.below(letters.len())]).collect::<Vec<u8>>();
        let strings: Vec<Vec<u8>> = (0..60).map(|i| word(b"abB", [6, 20, 90][i % 3])).collect();
        let patterns: Vec<Vec<u8>> = (0..4).map(|_| word(b"aabb%_", 9)).collect();
        let views = Views::new(&strings, random);
        for (i, pattern) in patterns.iter().enumerate() {
            let function = TextFunction::Like(Pattern::new(str::from_utf8(pattern).unwrap(), None, i % 2 == 0).into());
            check(&function, &strings, &views, true, |_| true);
            matching += strings.iter().filter(|text| function.apply(text) == 1).count();
        }
    }
    println!("{matching} matches");
    assert!(matching > 5000);
}

/// Matches at every position, and strings of every length around the size of a block.
#[test]
fn places_of_matches() {
    let random = &mut Random(1);
    for needle in ["q", "qx", "qxz", "longer than sixteen bytes", "q_x", "Kq", "kik", "i\u{212a}İ"] {
        let mut strings = vec![];
        for len in [40, 63, 64, 65, 127, 128, 129, 200] {
            for at in 0..len {
                let mut text = vec![b'q'; len];
                text.iter_mut().step_by(1 + random.below(3)).for_each(|byte| *byte = b'-');
                let needle = needle.replace('_', "é");
                text.splice(at..(at + needle.len()).min(len), needle.bytes());
                strings.push(text);
            }
        }
        let views = Views::new(&strings, random);
        for pattern in ["%N%", "%N", "N%", "_%N", "%N%N%", "%N%-", "%-%N%-%"] {
            for ignores_case in [false, true] {
                let pattern = Pattern::new(&pattern.replace('N', needle), None, ignores_case);
                check(&TextFunction::Like(pattern.into()), &strings, &views, true, |_| true);
            }
        }
    }
}

#[test]
fn comparing_columns() {
    const OPS: [Comparison; 6] = [Comparison::Eq, Comparison::Ne, Comparison::Lt, Comparison::Le, Comparison::Gt, Comparison::Ge];
    let kernels = OPS.map(|op| Kernel::new(&compare_columns(op).allocate(Pool::ALL)));
    for seed in 0..60 {
        let random = &mut Random(seed);
        let left = strings(random);
        let mut similar = |text: &Vec<u8>| {
            let mut other = if random.below(4) == 0 { left[random.below(left.len())].clone() } else { text.clone() };
            if random.below(2) == 0 && !other.is_empty() {
                let at = random.below(other.len());
                other[at] ^= 1 << random.below(8);
            }
            other
        };
        let right: Vec<Vec<u8>> = left.iter().map(&mut similar).collect();
        let [a, b] = [&left, &right].map(|strings| Views::new(strings, random));
        for (op, kernel) in OPS.into_iter().zip(&kernels) {
            let expected: Vec<i32> = left.iter().zip(&right).map(|(a, b)| op.holds(a.cmp(b) as i64, 0) as i32).collect();
            let mut results = vec![0i32; expected.len()];
            let arguments = [a.views.as_ptr() as u64, b.views.as_ptr() as u64, left.len() as u64, results.as_mut_ptr() as u64];
            let ranges = [a.ranges(), b.ranges(), vec![results.as_ptr() as usize..results.as_ptr_range().end as usize]].concat();
            unsafe { compare_columns(op).interpret(&arguments, &ranges) };
            assert_eq!(results, expected, "{op:?}, interpreted");
            results.fill(7);
            unsafe { kernel.function::<CompareFn>()(a.views.as_ptr(), b.views.as_ptr(), left.len(), results.as_mut_ptr().cast()) };
            assert_eq!(results, expected, "{op:?}");
        }
    }
}

#[test]
fn comparing_two() {
    let mut f = Builder::new();
    let sides = [f.parameter::<P>(), f.parameter::<P>()];
    let [left, right] = sides.map(|side| {
        let (first, rest) = f.ldp_x(side, 0);
        [f.variable(first), f.variable(rest)]
    });
    let order = compare_texts(&mut f, left, right);
    f.ret(order);
    let code = f.finish();
    let kernel = Kernel::new(&code.allocate(Pool::ALL));
    let run = unsafe { kernel.function::<unsafe extern "C" fn(*const Bytes, *const Bytes) -> i64>() };
    for seed in 0..30 {
        let mut random = Random(seed);
        let mut strings = strings(&mut random);
        // Long ones that only differ close to the end, or in their length.
        for len in [13, 16, 20, 21, 28, 29, 50] {
            let text: Vec<u8> = (0..len).map(|_| random.next() as u8).collect();
            let at = 12 + random.below(len - 12);
            let mut other = text.clone();
            other[at] ^= 1 << random.below(8);
            strings.extend([text[..at].to_vec(), [&text[..], &[0]].concat(), other, text]);
        }
        let views = Views::new(&strings, &mut random);
        let ranges = views.ranges();
        for (a, left) in strings.iter().zip(views.all()) {
            for (b, right) in strings.iter().zip(views.all()) {
                let expected = a.cmp(b) as i64;
                let arguments = [left, right].map(|text| &raw const *text as u64);
                if seed < 2 {
                    assert_eq!(unsafe { code.interpret(&arguments, &ranges) } as i64, expected, "{a:?} and {b:?}, interpreted");
                }
                assert_eq!(unsafe { run(left, right) }, expected, "{a:?} and {b:?}");
            }
        }
    }
}

/// The order of the numbers is the one of the strings, unless the first bits are the same.
#[test]
fn prefixes() {
    let mut random = Random(1);
    assert_eq!([31, 32].map(|bits| TextFunction::Prefix(bits).stored()), [ColumnType::Int32, ColumnType::Int64]);
    let strings = strings(&mut random);
    for bits in [8, 31, 63, 64] {
        for a in &strings {
            for b in &strings {
                let [first, second] = [a, b].map(|text| TextFunction::Prefix(bits).apply(text));
                assert!(first == second || first.cmp(&second) == a.cmp(b), "{a:?} and {b:?}");
            }
        }
    }
}

/// Strings the way that a page can store them.
struct Stored {
    page: Vec<u8>,
    /// Where each string is.
    addresses: Vec<u8>,
    lengths: Vec<u32>,
    shared: Vec<u32>,
}

impl Stored {
    fn new(strings: &[Vec<u8>], decoder: TextDecoder, random: &mut Random) -> Self {
        let len = strings.iter().map(|text| text.len() + 4).sum::<usize>() + TEXT_DECODE_SLACK;
        let mut stored = Stored { page: Vec::with_capacity(len), addresses: vec![], lengths: vec![], shared: vec![] };
        let mut before = &[][..];
        for text in strings {
            // A page can leave out fewer bytes than possible.
            let same = before.iter().zip(text).take_while(|(a, b)| a == b).count();
            let shared = if decoder == TextDecoder::Shared { random.below(same + 1) } else { 0 };
            if decoder == TextDecoder::Plain {
                stored.page.extend((text.len() as u32).to_le_bytes());
            }
            stored.addresses.extend((stored.page.as_ptr_range().end as u64).to_le_bytes());
            stored.page.extend(&text[shared..]);
            stored.lengths.push((text.len() - shared) as u32);
            stored.shared.push(shared as u32);
            before = text;
        }
        stored.page.extend([(); TEXT_DECODE_SLACK].map(|()| random.next() as u8));
        stored
    }
}

/// If a page is broken, a string can claim to be longer than what's left of it. Kernels have to notice that before they read anything else.
#[test]
fn strings_that_are_too_long() {
    for decoder in [TextDecoder::Plain, TextDecoder::Lengths] {
        let code = decoder.generate();
        for seed in 0..100 {
            let mut random = Random(seed);
            let strings = strings(&mut random);
            let Stored { mut page, addresses, mut lengths, .. } = Stored::new(&strings, decoder, &mut random);
            let wrong = random.below(strings.len());
            let more = 1 + (random.next() >> (32 + random.below(32))) as u32;
            lengths[wrong] = lengths[wrong].saturating_add(more);
            if decoder == TextDecoder::Plain {
                let at = u64::from_le_bytes(addresses[wrong * 8..][..8].try_into().unwrap()) as usize - page.as_ptr() as usize - 4;
                page[at..at + 4].copy_from_slice(&lengths[wrong].to_le_bytes());
            }
            let end = page[..page.len() - TEXT_DECODE_SLACK].as_ptr_range().end;
            let mut texts = vec![Bytes::default(); strings.len()];
            let mut input = TextInput { next: page.as_ptr(), end, lengths: lengths.as_ptr(), shared: null(), before: null(), before_len: 0, buffer: null_mut() };
            let range = |start: usize, len: usize| start..start + len;
            let ranges = [
                range(&raw const input as usize, size_of::<TextInput>()),
                range(page.as_ptr() as usize, page.len()),
                range(lengths.as_ptr() as usize, 4 * lengths.len()),
                range(texts.as_ptr() as usize, size_of_val(&texts[..])),
                range(&raw const STATIC as usize - (16 << 20), 32 << 20),
            ];
            let result = unsafe { code.interpret(&[&raw mut input as u64, texts.len() as u64, texts.as_mut_ptr() as u64], &ranges) };
            // Together, they are longer than the page now. But if the lengths are between the strings, the next ones are read from other places, and can be shorter.
            let mut left = &page[..page.len() - TEXT_DECODE_SLACK];
            let is_too_long = decoder != TextDecoder::Plain || strings.iter().any(|_| match left.split_first_chunk().map(|(len, rest)| rest.split_at_checked(u32::from_le_bytes(*len) as usize)) {
                Some(Some((_, rest))) => {
                    left = rest;
                    false
                }
                _ => true,
            });
            assert_eq!(result, is_too_long as u64, "{decoder:?}, seed {seed}");
        }
    }
}

/// The same for a string that leaves out more bytes than there are in the one before.
#[test]
fn strings_that_share_too_much() {
    let code = TextDecoder::Shared.generate();
    for seed in 0..100 {
        let mut random = Random(seed);
        let strings = strings(&mut random);
        let Stored { page, lengths, mut shared, .. } = Stored::new(&strings, TextDecoder::Shared, &mut random);
        let wrong = random.below(strings.len());
        let len = if wrong == 0 { 0 } else { strings[wrong - 1].len() };
        shared[wrong] = (len as u32 + 1).saturating_add((random.next() >> (32 + random.below(32))) as u32);
        // As much as the strings before it need.
        let mut buffer = vec![0u8; strings[..wrong].iter().map(Vec::len).sum::<usize>() + TEXT_DECODE_SLACK];
        let mut texts = vec![Bytes::default(); strings.len()];
        let before = [0u8; TEXT_DECODE_SLACK];
        let mut input = TextInput { next: page.as_ptr(), end: null(), lengths: lengths.as_ptr(), shared: shared.as_ptr(), before: before.as_ptr(), before_len: 0, buffer: buffer.as_mut_ptr() };
        let range = |start: usize, len: usize| start..start + len;
        let ranges = [
            range(&raw const input as usize, size_of::<TextInput>()),
            range(page.as_ptr() as usize, page.len()),
            range(before.as_ptr() as usize, before.len()),
            range(buffer.as_ptr() as usize, buffer.len()),
            range(lengths.as_ptr() as usize, 4 * lengths.len()),
            range(shared.as_ptr() as usize, 4 * shared.len()),
            range(texts.as_ptr() as usize, size_of_val(&texts[..])),
            range(&raw const STATIC as usize - (16 << 20), 32 << 20),
        ];
        let result = unsafe { code.interpret(&[&raw mut input as u64, texts.len() as u64, texts.as_mut_ptr() as u64], &ranges) };
        assert_eq!(result, 1, "seed {seed}");
    }
}

/// The kernels' tables are static, so they are close to this.
static STATIC: u8 = 0;

#[test]
fn stored_strings() {
    for seed in 0..100 {
        let mut random = Random(seed);
        let strings = strings(&mut random);
        for decoder in TextDecoder::ALL {
            let code = decoder.generate();
            let kernel = Kernel::new(&code.allocate(Pool::ALL));
            let Stored { page, addresses, lengths, shared } = Stored::new(&strings, decoder, &mut random);
            let (input, end) = if decoder == TextDecoder::Addresses { (&addresses, addresses.len()) } else { (&page, page.len() - TEXT_DECODE_SLACK) };
            let (start, end) = (input.as_ptr(), input[..end].as_ptr_range().end);
            for interpret in [true, false] {
                let len = if decoder == TextDecoder::Shared { strings.iter().map(Vec::len).sum() } else { 0 };
                let mut buffer = vec![0x55u8; len + TEXT_DECODE_SLACK + 8];
                let mut texts = vec![Bytes::default(); strings.len() + 1];
                let mut input = TextInput { next: start, end, lengths: null(), shared: null(), before: page.as_ptr(), before_len: 0, buffer: buffer.as_mut_ptr() };
                let mut done = 0;
                while done < strings.len() {
                    let count = 1 + random.below(strings.len() - done);
                    (input.lengths, input.shared) = (lengths[done..].as_ptr(), shared[done..].as_ptr());
                    let out = texts[done..].as_mut_ptr();
                    if interpret {
                        let range = |start: usize, len: usize| start..start + len;
                        let ranges = [
                            range(&raw const input as usize, size_of::<TextInput>()),
                            range(page.as_ptr() as usize, page.len()),
                            range(addresses.as_ptr() as usize, addresses.len()),
                            range(input.lengths as usize, 4 * count),
                            range(input.shared as usize, 4 * count),
                            range(buffer.as_ptr() as usize, buffer.len() - 8),
                            range(out as usize, count * size_of::<Bytes>()),
                            range(&raw const STATIC as usize - (16 << 20), 32 << 20),
                        ];
                        assert_eq!(unsafe { code.interpret(&[&raw mut input as u64, count as u64, out as u64], &ranges) }, 0);
                    } else {
                        assert_eq!(unsafe { kernel.function::<TextDecodeFn>()(&mut input, count, out) }, 0);
                    }
                    done += count;
                    input.buffer = buffer.as_mut_ptr().wrapping_add(strings[..done].iter().map(Vec::len).sum());
                    input.before_len = strings[done - 1].len();
                    input.before = input.buffer.wrapping_sub(input.before_len);
                }
                assert_eq!(input.next, end, "{decoder:?}");
                assert!(texts[done] == Bytes::default() && buffer.ends_with(&[0x55; 8]), "{decoder:?} wrote too much");
                for (text, expected) in texts.iter().zip(&strings) {
                    assert_eq!(unsafe { text.bytes() }, expected, "{decoder:?}");
                    // Unused bytes have to be 0.
                    let same = Bytes::new(expected);
                    assert!(text.first == same.first && (text.has_address() || text.rest == same.rest), "{decoder:?}");
                }
            }
        }
    }
}

/// Numbers in the formats of `to_char`, compared with what PostgreSQL returns.
#[test]
fn formats_of_numbers() {
    let mut wrong = vec![];
    for (format, results) in [
        // 0, 5, -5, 0.5, -0.05, 12.345, 1234.5 and 99999
        ("999", ["   0", "   5", "  -5", "   1", "   0", "  12", " ###", " ###"]),
        ("FM999", ["0", "5", "-5", "1", "0", "12", "###", "###"]),
        ("000", [" 000", " 005", "-005", " 001", " 000", " 012", " ###", " ###"]),
        ("9,999.99", ["      .00", "     5.00", "    -5.00", "      .50", "     -.05", "    12.35", " 1,234.50", " #,###.##"]),
        ("FM9,999.99", ["0.", "5.", "-5.", ".5", "-.05", "12.35", "1,234.5", "#,###.##"]),
        ("FM9,990.00", ["0.00", "5.00", "-5.00", "0.50", "-0.05", "12.35", "1,234.50", "#,###.##"]),
        ("S999", ["  +0", "  +5", "  -5", "  +1", "  +0", " +12", "+###", "+###"]),
        ("999S", ["  0+", "  5+", "  5-", "  1+", "  0+", " 12+", "###+", "###+"]),
        ("MI999", ["   0", "   5", "-  5", "   1", "   0", "  12", " ###", " ###"]),
        ("999MI", ["  0 ", "  5 ", "  5-", "  1 ", "  0 ", " 12 ", "### ", "### "]),
        ("FM$9,999.00", ["$.00", "$5.00", "$-5.00", "$.50", "$-.05", "$12.35", "$1,234.50", "$#,###.##"]),
        ("999%", ["   0%", "   5%", "  -5%", "   1%", "   0%", "  12%", " ###%", " ###%"]),
        ("99 999", ["      0", "      5", "     -5", "      1", "      0", "     12", "  1 235", " 99 999"]),
        ("FM0,000", ["0,000", "0,005", "-0,005", "0,001", "0,000", "0,012", "1,235", "#,###"]),
        ("\"n: \"999", ["n:    0", "n:    5", "n:   -5", "n:    1", "n:    0", "n:   12", "n:  ###", "n:  ###"]),
        ("fm990.0 €", ["0.0 €", "5.0 €", "-5.0 €", "0.5 €", "-0.1 €", "12.3 €", "###.# €", "###.# €"]),
    ] {
        let of = NumberFormat::new(format).unwrap();
        for (number, expected) in [0.0, 5.0, -5.0, 0.5, -0.05, 12.345, 1234.5, 99999.0].into_iter().zip(results) {
            let result = String::from_utf8(of.apply(rounded(number, of.scale).as_bytes())).unwrap();
            if result != expected {
                wrong.push(format!("{number} as `{format}` is {result:?} instead of {expected:?}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{wrong:#?}");
    for format in ["", "FM", "abc", "$", ".99", "99.", "9.9.9", "S99S", "SMI9", "9EEEE", "L999", "999PR", "RN", "99V9", "9\"x", "9999999999999999.99999999999999999", &"9,".repeat(20)] {
        assert!(NumberFormat::new(format).is_err(), "{format}");
    }
}

/// With this many digits after the point, where the middle goes away from 0.
fn rounded(number: f64, scale: usize) -> String {
    let factor = 10f64.powi(scale as i32);
    let digits = (number.abs() * factor + 0.5 + 1e-9).floor() as i64;
    let sign = if number < 0.0 && digits > 0 { "-" } else { "" };
    let text = format!("{digits:0width$}", width = scale + 1);
    let (whole, fraction) = text.split_at(text.len() - scale);
    format!("{sign}{whole}{}{fraction}", if scale > 0 { "." } else { "" })
}

#[test]
fn random_formats_of_numbers() {
    let mut random = Random(31);
    for round in 0..400 {
        let mut format = String::from(["", "FM"][random.below(2)]);
        format += ["", "S", "MI", "$", "\"a b\""][random.below(5)];
        let sign_first = format.contains(['S', 'M']) && !format.ends_with("FM");
        for place in (0..1 + random.below(9)).rev() {
            format.push(['9', '9', '9', '0'][random.below(4)]);
            format += if place > 0 && place % 3 == 0 { [",", " ", ""][random.below(3)] } else { "" };
        }
        if random.below(2) == 0 {
            format.push('.');
            (0..1 + random.below(8)).for_each(|_| format.push(['9', '0'][random.below(2)]));
        }
        format += ["", "%", " €", if sign_first { "" } else { "S" }, if sign_first { "" } else { "MI" }][random.below(5)];
        let of = NumberFormat::new(&format).unwrap();
        let digits = |random: &mut Random, count: usize| (0..count).map(|_| ['0', '0', '5', '9'][random.below(4)]).collect::<String>();
        let mut numbers: Vec<Vec<u8>> = (0..60).map(|_| {
            let count = 1 + random.below(of.whole + 2);
            let whole = digits(&mut random, count).trim_start_matches('0').to_string();
            let whole = if whole.is_empty() { "0".into() } else { whole };
            let point = if of.scale > 0 { format!(".{}", digits(&mut random, of.scale)) } else { String::new() };
            format!("{}{whole}{point}", ["", "-"][random.below(2)]).into_bytes()
        }).collect();
        // Nulls can be empty, and others are never there. They only have to stay within the memory.
        let scale = of.scale;
        numbers.extend([vec![], b"-".to_vec(), b"0".to_vec(), vec![0xff; 40], b".....................".to_vec()]);
        let views = Views::new(&numbers, &mut random);
        check(&TextFunction::FormatNumber(of.into()), &numbers, &views, round % 4 == 0, |number| number.iter().any(u8::is_ascii_digit) && number.len() < 25 && number.contains(&b'.') == (scale > 0));
    }
}
