//! `LIKE` with patterns that are calculated for each row: the kernels, and how the pattern is taken apart. The same pattern as a constant has to match the same texts.

mod kernels;

use compiler::{CalculatedLike, Expr, ExprKind, Pattern, RowFunction, Type, Wildcards};
use kernels::{Random, Row, check_rows};

const LETTERS: [&str; 26] =
    ["7", "42", "a", "a", "b", "ab", "B", "%", "%", "_", "_", "\\", "\\", "é", "É", "€", "😀", "k", "K", "\u{212a}", "İ", ",", "aaaa", "12345", "x\\", "longer than 16 bytes"];

/// A text whose length is often around 12 bytes, where the format changes, and sometimes around the size of a block.
fn text(random: &mut Random) -> String {
    let len = match random.below(8) {
        0 => 0,
        1 => 60 + random.below(10),
        2 => random.below(200),
        3..5 => 9 + random.below(9),
        _ => random.below(8),
    };
    // With only a few different ones, many places look right.
    let letters: Vec<&str> = (0..[1, 3, LETTERS.len()][random.below(3)]).map(|_| LETTERS[random.below(LETTERS.len())]).collect();
    let mut text = String::new();
    while text.len() < len {
        text += letters[random.below(letters.len())];
    }
    text
}

/// Texts that are often in this one, one after the other. Some have something in there that matches the same or something else.
fn pieces(text: &str, count: usize, random: &mut Random) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut at = 0;
    let mut pieces = vec![];
    for number in 0..count {
        let start = (at + if number == 0 && random.below(2) == 0 { 0 } else { random.below(4) }).min(chars.len());
        let is_last = number + 1 == count && random.below(2) == 0;
        let end = if is_last { chars.len() } else { (start + random.below(chars.len() + 2 - start)).min(chars.len()) };
        at = end;
        let mut piece: Vec<char> = chars[start..end].to_vec();
        match random.below(12) {
            0 | 1 if !piece.is_empty() => {
                let place = random.below(piece.len());
                piece[place] = ['%', '_', '\\', 'a'][random.below(4)];
            }
            2 => piece.insert(random.below(piece.len() + 1), ['%', '_', '\\', 'a'][random.below(4)]),
            3 => piece = self::text(random).chars().collect(),
            _ => {}
        }
        let is_special = |char: &char| ['%', '_', '\\'].contains(char);
        // Without anything special in it, or with a backslash before.
        match random.below(4) {
            0 => piece.retain(|char| !is_special(char)),
            1 => piece = piece.into_iter().flat_map(|char| is_special(&char).then_some('\\').into_iter().chain([char])).collect(),
            _ => {}
        }
        pieces.push(piece.into_iter().collect());
    }
    pieces
}

/// The pattern in one piece, written down in another way than in the compiler.
fn whole_pattern(like: CalculatedLike, pieces: &[String]) -> Pattern {
    match like {
        CalculatedLike::Whole { escape, ignores_case } => Pattern::new(&pieces[0], escape, ignores_case),
        CalculatedLike::Pieces { at_start, at_end, wildcards, .. } => {
            let (escape, pieces) = match wildcards {
                Wildcards::Special { escape } => (escape, pieces.to_vec()),
                Wildcards::Themselves => (Some('~'), pieces.iter().map(|piece| piece.replace('~', "~~").replace('%', "~%").replace('_', "~_")).collect()),
            };
            let pattern = format!("{}{}{}", if at_start { "" } else { "%" }, pieces.join("%"), if at_end { "" } else { "%" });
            Pattern::new(&pattern, escape, false)
        }
    }
}

fn random_like(random: &mut Random) -> CalculatedLike {
    let escape = ESCAPES[random.below(ESCAPES.len())];
    let wildcards = if random.below(4) > 0 { Wildcards::Special { escape } } else { Wildcards::Themselves };
    match random.below(6) {
        0 => CalculatedLike::Whole { escape, ignores_case: random.below(2) == 0 },
        _ if wildcards == (Wildcards::Special { escape: Some('%') }) => CalculatedLike::Pieces { count: 1, at_start: true, at_end: true, wildcards },
        _ => CalculatedLike::Pieces { count: [1, 1, 1, 2, 3, 4][random.below(6)], at_start: random.below(2) == 0, at_end: random.below(2) == 0, wildcards },
    }
}

const ESCAPES: [Option<char>; 6] = [Some('\\'), Some('\\'), None, Some('a'), Some('é'), Some('%')];

#[test]
fn rows() {
    let mut random = Random(1);
    let (mut matching, mut all, mut buffer) = (0, 0, vec![]);
    let rounds = std::env::var("LIKE_ROUNDS").map_or(4000, |rounds| rounds.parse().unwrap());
    for round in 0..rounds {
        let like = random_like(&mut random);
        let rows: Vec<Row> = (0..random.below(40)).map(|_| {
            let text = text(&mut random);
            let pieces = pieces(&text, like.pieces(), &mut random);
            Row { texts: [text].into_iter().chain(pieces).map(String::into_bytes).collect(), numbers: vec![], present: vec![] }
        }).collect();
        let expected = |row: &Row| {
            let texts: Vec<String> = row.texts.iter().map(|text| String::from_utf8(text.clone()).unwrap()).collect();
            whole_pattern(like, &texts[1..]).matches(&row.texts[0]) as i32
        };
        matching += rows.iter().map(|row| expected(row)).sum::<i32>();
        all += rows.len();
        check_rows(RowFunction::Like(like), &rows, round % 4 == 0, &mut random, &|row| Some(expected(row).to_le_bytes().to_vec()));
        // The kernel only leaves some of them to plain Rust, but that has to be right for all.
        for row in rows.iter().filter(|_| !like.is_exact()) {
            let texts: Vec<_> = row.texts.iter().map(|text| String::from_utf8_lossy(text)).collect();
            assert_eq!(like.matches(&row.texts[0], row.texts[1..].iter().map(|piece| &piece[..]), &mut buffer) as i32, expected(row), "{like:?} of {texts:?}");
        }
    }
    println!("{matching} of {all} match");
    assert!(matching as usize > all / 4 && (matching as usize) < all * 3 / 4);
}

/// Bytes that aren't valid only have to stay within the memory.
#[test]
fn bytes_that_are_not_text() {
    let mut random = Random(2);
    for _ in 0..500 {
        let like = random_like(&mut random);
        let mut bytes = |most: usize| -> Vec<u8> { (0..random.below(most)).map(|_| [b'a', b'%', b'_', b'\\', 0x80, 0xbf, 0xc3, 0xa9, 0xe2, 0xf0, 0xff, 0][random.below(12)]).collect() };
        let rows: Vec<Row> = (0..20).map(|_| Row { texts: [bytes(40)].into_iter().chain((0..like.pieces()).map(|_| bytes(8))).collect(), numbers: vec![], present: vec![] }).collect();
        check_rows(RowFunction::Like(like), &rows, true, &mut random, &|_| None);
    }
}

/// A pattern with texts and numbers in it, and values for these. It's looked at with each of them, once before and once after they are known.
#[test]
fn taking_patterns_apart() {
    let mut random = Random(3);
    let (mut apart, mut exact) = (0, 0);
    for _ in 0..30_000 {
        let text = text(&mut random);
        let pattern: String = pieces(&text, 1 + random.below(3), &mut random).join(["%", "%", "", "_", "%%"][random.below(5)]);
        let pattern = if random.below(2) == 0 { format!("%{pattern}%") } else { pattern };
        let (escape, ignores_case) = (ESCAPES[random.below(ESCAPES.len())], random.below(4) == 0);
        // Cut into parts, some of which are values that aren't known.
        let (mut parts, mut values) = (vec![], vec![]);
        let mut rest: Vec<char> = pattern.chars().collect();
        let only_numbers = random.below(3) == 0;
        while !rest.is_empty() {
            let is_number = rest[0].is_ascii_digit();
            let len = if only_numbers { rest.iter().take(9).take_while(|char| char.is_ascii_digit() == is_number).count() } else { 1 + random.below(rest.len()) };
            let part: String = rest.drain(..len).collect();
            let number = part.parse::<i32>().ok().filter(|number| number.to_string() == part);
            match (random.below(3), number) {
                (0, _) => parts.push(Expr::text(part.as_bytes())),
                (_, None) if only_numbers => parts.push(Expr::text(part.as_bytes())),
                (_, Some(number)) => {
                    parts.push(Expr::column(1 + values.len(), Type::Int32));
                    values.push(Expr::constant(number as i64, Type::Int32));
                }
                _ => {
                    parts.push(Expr::column(1 + values.len(), Type::Text));
                    values.push(Expr::text(part.as_bytes()));
                }
            }
        }
        let expected = Pattern::new(&pattern, escape, ignores_case).matches(text.as_bytes()) as i64;
        let like = Expr::like(Expr::column(0, Type::Text), Expr::concat(parts), escape, ignores_case);
        if let ExprKind::OfRow { function: RowFunction::Like(function), .. } = &like.kind {
            apart += matches!(function, CalculatedLike::Pieces { .. }) as usize;
            exact += function.is_exact() as usize;
        }
        // First some of the values, and then all others. With a constant pattern, it's a function of only the text.
        let known = random.below(values.len() + 2);
        let some = like.replaced(&|expr| if let ExprKind::Column(number) = expr.kind { (number > 0 && number <= known).then(|| values[number - 1].clone()) } else { None });
        let all = some.replaced(&|expr| if let ExprKind::Column(number) = expr.kind { Some(if number == 0 { Expr::text(text.as_bytes()) } else { values[number - 1].clone() }) } else { None });
        assert_eq!(all.simplified(&|_| unreachable!("all are known")), Expr::constant(expected, Type::Boolean), "`{text}` LIKE `{pattern}` ESCAPE {escape:?}, ignores case: {ignores_case}, as {like:?} and then {some:?}, with {values:?}");
    }
    println!("{apart} were taken apart, {exact} of them without wildcards in the values");
    assert!(apart > 10_000 && exact > 500);
}
