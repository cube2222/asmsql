//! Whether a text matches a pattern, as far as that's known while planning. See [`CalculatedLike`] for patterns that are calculated.

use super::{Expr, ExprKind, Type};
use crate::{
    CalculatedLike, Case, NumberForm, Pattern, RowFunction, TextFunction, Wildcards,
    text::{MOST_PIECES, has_cases},
};
use std::slice::from_ref;

impl Expr {
    /// `LIKE`, and `ILIKE` if it `ignores_case`. After `escape`, a character stands for itself.
    pub fn like(text: Expr, pattern: Expr, escape: Option<char>, ignores_case: bool) -> Expr {
        if [&text, &pattern].iter().any(|side| side.kind == ExprKind::Null) {
            return Expr::null(Type::Boolean);
        }
        if let ExprKind::Text(pattern) = &pattern.kind {
            return Expr::of_text(TextFunction::like(Pattern::new(&String::from_utf8_lossy(pattern.bytes()), escape, ignores_case)), text);
        }
        if ignores_case && !escape.is_some_and(has_cases) {
            // Every character has a single lowercase one, so these are the same exactly if the characters only differ in their case.
            return Expr::like(text.lowercase(), pattern.lowercase(), escape, false);
        }
        let pieces = if ignores_case { None } else { pieces(&pattern, escape) };
        let (like, pieces) = pieces.unwrap_or_else(|| (CalculatedLike::Whole { escape, ignores_case }, vec![pattern]));
        // At least one of them isn't a constant.
        Expr::boolean(ExprKind::OfRow { function: RowFunction::Like(like), values: [text].into_iter().chain(pieces).collect() })
    }

    /// The text of any value with only lowercase letters.
    fn lowercase(self) -> Expr {
        match self.kind {
            ExprKind::Concat(parts) => Expr::concat(parts.into_iter().map(Expr::lowercase).collect()),
            ExprKind::InForm { form: NumberForm::Padded(_) | NumberForm::Bits(_), .. } => self,
            // They are printed like that. A year before the first one has a `(BC)` after it.
            _ if !self.ty.is_text() && !matches!(self.ty.without_zone(), Type::Date | Type::Timestamp | Type::TimestampNs) => self,
            _ => Expr::of_text(TextFunction::Case(Case::Lower), Expr::concat(vec![self])),
        }
    }

    /// Whether it's certain that the text of this value has nothing in it that means something else in a pattern.
    pub fn has_no_wildcards(&self, escape: Option<char>) -> bool {
        let is_special = |char: char| ['%', '_'].contains(&char) || Some(char) == escape;
        // Everything that can be in a number, a date or a boolean.
        let of_values = |char: char| char.is_ascii_alphanumeric() || "+-.: ()".contains(char);
        match &self.kind {
            ExprKind::Null => true,
            ExprKind::Text(text) => !String::from_utf8_lossy(text.bytes()).contains(is_special),
            ExprKind::InForm { form, .. } => *form != NumberForm::Character && !escape.is_some_and(of_values),
            _ if !self.ty.is_text() => !escape.is_some_and(of_values),
            // Changing the case of another letter could make one.
            _ if escape.is_some_and(|escape| of_values(escape) || has_cases(escape)) => false,
            ExprKind::Concat(parts) => parts.iter().all(|part| part.has_no_wildcards(escape)),
            ExprKind::Case { then, otherwise, .. } => then.has_no_wildcards(escape) && otherwise.has_no_wildcards(escape),
            ExprKind::Parsed { value, .. } => value.has_no_wildcards(escape),
            // These only have characters that were there before, or the same ones in another case.
            ExprKind::OfText { function: TextFunction::Substring(_) | TextFunction::Trim(_) | TextFunction::Split { .. } | TextFunction::Case(_) | TextFunction::Capitalize | TextFunction::Reverse | TextFunction::Repeat(_), value } => {
                value.has_no_wildcards(escape)
            }
            ExprKind::OfText { function: TextFunction::Pad(pad), value } => !String::from_utf8_lossy(pad.fill()).contains(is_special) && value.has_no_wildcards(escape),
            ExprKind::OfRow { function: RowFunction::Substring | RowFunction::Repeat | RowFunction::Split, values } => values[0].has_no_wildcards(escape),
            ExprKind::OfRow { function: RowFunction::Replace | RowFunction::Extreme { .. }, values } => values.iter().all(|value| value.has_no_wildcards(escape)),
            _ => false,
        }
    }
}

/// Takes a pattern apart at each `%` in its constants. `None` if they don't say enough.
fn pieces(pattern: &Expr, escape: Option<char>) -> Option<(CalculatedLike, Vec<Expr>)> {
    let parts = if let ExprKind::Concat(parts) = &pattern.kind { &parts[..] } else { from_ref(pattern) };
    let is_certain = parts.iter().all(|part| matches!(part.kind, ExprKind::Text(_)) || part.has_no_wildcards(escape));
    let mut pieces: Vec<Vec<Expr>> = vec![vec![]];
    for (number, part) in parts.iter().enumerate() {
        let ExprKind::Text(text) = &part.kind else {
            pieces.last_mut()?.push(part.clone());
            continue;
        };
        let text = String::from_utf8_lossy(text.bytes());
        let (mut chars, mut literal) = (text.chars(), String::new());
        while let Some(char) = chars.next() {
            let itself = match char {
                // If a value before it ends with the same character, it means something else. And what it's about could look like a wildcard later.
                _ if Some(char) == escape && !is_certain => return None,
                _ if Some(char) == escape => match chars.next() {
                    Some(next) => next,
                    // At the end of the pattern, it stands for itself. Before a value, it's about what that starts with.
                    None if number + 1 == parts.len() => char,
                    None => return None,
                },
                '%' => {
                    pieces.last_mut()?.push(Expr::text(std::mem::take(&mut literal).as_bytes()));
                    pieces.push(vec![]);
                    continue;
                }
                '_' => return None,
                _ => char,
            };
            literal.push(itself);
        }
        pieces.last_mut()?.push(Expr::text(literal.as_bytes()));
    }
    let mut pieces: Vec<Expr> = pieces.into_iter().map(Expr::concat).collect();
    let is_empty = |piece: &Expr| matches!(&piece.kind, ExprKind::Text(text) if text.bytes().is_empty());
    let (at_start, at_end) = (!is_empty(&pieces[0]), !is_empty(&pieces[pieces.len() - 1]));
    let count = pieces.len();
    pieces.retain(|piece| !is_empty(piece));
    // Several `%` in a row are the same as one, unless the value before them ends with the escape character. Then the first one stands for itself.
    if !is_certain && count > pieces.len() + !at_start as usize + !at_end as usize {
        return None;
    }
    if pieces.len() > MOST_PIECES {
        return None;
    }
    let wildcards = if is_certain { Wildcards::Themselves } else { Wildcards::Special { escape } };
    Some((CalculatedLike::Pieces { count: pieces.len(), at_start, at_end, wildcards }, pieces))
}
