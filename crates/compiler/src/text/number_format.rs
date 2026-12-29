//! Formats for numbers, as in PostgreSQL's `to_char`:
//!
//! ```text
//! to_char(1234.5, '999,990.00')     '   1,234.50'       `9` is a digit that's blank before the number, and `0` is always there
//! to_char(-1234.5, 'FM999,990.00')  '-1,234.50'         `FM` leaves out the blanks, and zeros at the end where there's a `9`
//! ```
//!
//! The number is a text with the right digits after the point already, such as `-1234.50`. From its length, its sign and how it starts and ends, it's clear which of a few forms the result
//! has. For each of them, a table says which byte of the number goes to which place, and what's in all others. So the kernel never has to go through the digits:
//!
//! ```text
//! number            '-1234.50'
//! places            _  _  _  0  1  _  2  3  4  5  6  7        _ is none
//! all others       ' '' '' '         ','
//! ```

use super::{ConstantText, NEW_TEXT_SLACK, TextVars, WorkSize, length, new::NewString};
use backend::{B16, Builder, Cond, P, Val, Var, X};
use std::{fmt, ops::Range};

/// How long a result can be. The last byte of a form says how long it is.
const LONGEST: usize = 31;
/// The most digits that can be left out at the end.
const MOST_LEFT_OUT: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Piece {
    /// Whether there's always one.
    Digit { is_zero: bool },
    Comma,
    Point,
    /// `S`: always a sign.
    Sign,
    /// `MI`: a minus or a blank.
    Minus,
    Text(String),
}

/// A result, as far as it's the same for many numbers.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C, align(16))]
struct Form {
    /// Which byte of the number comes here, or more than there can be.
    places: [u8; 32],
    /// In all other places, what's there, and the length at the end.
    others: [u8; 32],
}

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct NumberFormat {
    written: String,
    pieces: Vec<Piece>,
    /// Without blanks, and without zeros at the end where they aren't needed.
    is_filled: bool,
    /// How many digits there are before and after the point.
    pub whole: usize,
    pub scale: usize,
    /// How many of the last ones can be left out.
    left_out: usize,
    /// By the sign, how many digits come before the point, and how many zeros are at the end.
    forms: Vec<Form>,
}

impl NumberFormat {
    /// Says what's not supported if it isn't.
    pub fn new(format: &str) -> Result<NumberFormat, String> {
        const UNKNOWN: [&str; 9] = ["EEEE", "PL", "SG", "PR", "TH", "RN", "L", "V", "FM"];
        let starts = |text: &str, word: &str| text.get(..word.len()).is_some_and(|start| start.eq_ignore_ascii_case(word));
        let is_filled = starts(format, "FM");
        let mut rest = if is_filled { &format[2..] } else { format };
        let mut pieces: Vec<Piece> = vec![];
        while let Some(char) = rest.chars().next() {
            if let Some(unknown) = UNKNOWN.iter().find(|word| starts(rest, word)) {
                return Err(format!("`{unknown}` isn't supported here"));
            }
            let (piece, len) = match char {
                '9' | '0' => (Piece::Digit { is_zero: char == '0' }, 1),
                ',' | 'G' | 'g' => (Piece::Comma, 1),
                '.' | 'D' | 'd' => (Piece::Point, 1),
                'S' | 's' => (Piece::Sign, 1),
                _ if starts(rest, "MI") => (Piece::Minus, 2),
                '"' => match rest[1..].split_once('"') {
                    Some((text, _)) => (Piece::Text(text.into()), text.len() + 2),
                    None => return Err("a quote doesn't end".into()),
                },
                char => (Piece::Text(char.into()), char.len_utf8()),
            };
            pieces.push(piece);
            rest = &rest[len..];
        }
        let count = |wanted: Piece| pieces.iter().filter(|piece| **piece == wanted).count();
        if count(Piece::Point) > 1 || count(Piece::Sign) + count(Piece::Minus) > 1 {
            return Err("there can only be one point and one sign".into());
        }
        let point = pieces.iter().position(|piece| *piece == Piece::Point);
        let digits = |pieces: &[Piece]| pieces.iter().filter(|piece| matches!(piece, Piece::Digit { .. })).count();
        let (before, after) = pieces.split_at(point.unwrap_or(pieces.len()));
        let (whole, scale) = (digits(before), digits(after));
        if whole == 0 || point.is_some() && scale == 0 {
            return Err("it needs a digit before the point, and one after it if there is one".into());
        }
        let left_out = if is_filled { after.iter().filter(|piece| matches!(piece, Piece::Digit { .. })).rev().take_while(|piece| **piece == Piece::Digit { is_zero: false }).count() } else { 0 };
        let texts: usize = pieces.iter().map(|piece| if let Piece::Text(text) = piece { text.len() } else { 1 }).sum();
        // Before the point there's always at least one digit, also in the number.
        if texts + 1 > LONGEST || whole + scale + 3 > 32 || left_out > MOST_LEFT_OUT {
            return Err("it's too long".into());
        }
        let format = NumberFormat { written: format.into(), pieces, is_filled, whole, scale, left_out, forms: vec![] };
        let all = [false, true].into_iter().flat_map(|is_negative| (0..=whole + 1).flat_map(move |digits| (0..=left_out).map(move |zeros| (is_negative, digits, zeros))));
        let forms = all.map(|(is_negative, digits, zeros)| format.form(is_negative, digits, zeros)).collect();
        Ok(NumberFormat { forms, ..format })
    }

    /// The form of numbers with this many digits before the point. Without any, it's a 0, and there can also be more than fit.
    fn form(&self, is_negative: bool, digits: usize, zeros: usize) -> Form {
        let is_too_large = digits > self.whole;
        let zeros = if is_too_large { 0 } else { zeros };
        let of_whole = self.pieces.iter().take_while(|piece| **piece != Piece::Point).filter(|piece| matches!(piece, Piece::Digit { .. }));
        let always = self.whole - of_whole.clone().position(|piece| *piece == Piece::Digit { is_zero: true }).unwrap_or(self.whole);
        // How many are there in the result.
        let mut shown = digits.min(self.whole).max(always);
        if shown == 0 && (self.scale == 0 || self.is_filled && zeros == self.scale) {
            shown = 1;
        }
        let (mut places, mut others, mut len) = ([0xff; 32], [0; 32], 0);
        let mut add = |place: Option<usize>, byte: u8| {
            match place {
                Some(place) => places[len] = place as u8,
                None => others[len] = byte,
            }
            len += 1;
        };
        let has_own_sign = self.pieces.iter().any(|piece| *piece == Piece::Minus);
        let sign = self.pieces.iter().position(|piece| *piece == Piece::Sign);
        let first_digit = self.pieces.iter().position(|piece| matches!(piece, Piece::Digit { .. }));
        // Right before the first digit.
        let floating = match sign {
            _ if is_negative && !has_own_sign && sign.is_none_or(|sign| Some(sign) < first_digit) => Some(b'-'),
            Some(sign) if Some(sign) < first_digit => Some(b'+'),
            None if !has_own_sign && !self.is_filled => Some(b' '),
            _ => None,
        };
        let start = is_negative as usize;
        // Also of a 0.
        let own = digits.max(1);
        let (mut left, mut after_point, mut has_started) = (self.whole, 0, false);
        for piece in &self.pieces {
            let starts = match piece {
                Piece::Digit { .. } => left <= shown,
                Piece::Point => true,
                _ => false,
            };
            if starts && !has_started {
                floating.into_iter().for_each(|sign| add(None, sign));
                has_started = true;
            }
            match piece {
                Piece::Digit { .. } if left > 0 => {
                    match left <= shown {
                        true if is_too_large => add(None, b'#'),
                        // The number of a digit from the right, counted from 1.
                        true if left <= own => add(Some(start + own - left), 0),
                        true => add(None, b'0'),
                        false if !self.is_filled => add(None, b' '),
                        false => {}
                    }
                    left -= 1;
                }
                Piece::Digit { .. } => {
                    after_point += 1;
                    match () {
                        () if is_too_large => add(None, b'#'),
                        () if after_point <= self.scale - zeros => add(Some(start + own + after_point), 0),
                        () => {}
                    }
                }
                Piece::Comma if has_started => add(None, b','),
                Piece::Comma if self.is_filled => {}
                Piece::Comma => add(None, b' '),
                Piece::Point => add(None, b'.'),
                Piece::Sign if sign > first_digit => add(None, if is_negative { b'-' } else { b'+' }),
                Piece::Sign => {}
                Piece::Minus if is_negative => add(None, b'-'),
                Piece::Minus if self.is_filled => {}
                Piece::Minus => add(None, b' '),
                Piece::Text(text) => text.bytes().for_each(|byte| add(None, byte)),
            }
        }
        others[LONGEST] = len as u8;
        Form { places, others }
    }

    /// The place of a form.
    fn number(&self, is_negative: bool, digits: usize, zeros: usize) -> usize {
        ((is_negative as usize) * (self.whole + 2) + digits) * (self.left_out + 1) + zeros
    }

    /// A simple version.
    pub fn apply(&self, number: &[u8]) -> Vec<u8> {
        let is_negative = number.first() == Some(&b'-');
        let rest = &number[is_negative as usize..];
        let after_point = if self.scale > 0 { self.scale + 1 } else { 0 };
        let digits = if rest.first() == Some(&b'0') { 0 } else { rest.len().saturating_sub(after_point).min(self.whole + 1) };
        let zeros = number.iter().rev().take(self.left_out).take_while(|digit| **digit == b'0').count();
        let Form { places, others } = self.forms[self.number(is_negative, digits, zeros)];
        let of_number = |place: u8| number.get(place as usize).copied().unwrap_or(0);
        (0..others[LONGEST] as usize).map(|at| of_number(places[at]) | others[at]).collect()
    }

    pub fn work_size(&self, count: usize) -> WorkSize {
        WorkSize { strings: count * size_of::<Form>() + NEW_TEXT_SLACK, ..WorkSize::default() }
    }

    pub fn memory(&self) -> Range<usize> {
        let forms = self.forms.as_ptr_range();
        forms.start as usize..forms.end as usize
    }

    /// Emits it for a single number. The result goes to `strings`, which moves on.
    pub fn emit(&self, f: &mut Builder, number: TextVars, strings: Var<P>) -> [Val<X>; 2] {
        let (start, len) = (number.start(f), length(f, number.first));
        let first = f.ldrb(start, 0);
        let is_negative = f.compare_x_imm(first, Cond::Eq, b'-' as usize);
        let whole = f.add_p(start, is_negative);
        let first = f.ldrb(whole, 0);
        // What's left are the digits before the point.
        let rest = f.sub_x(len, is_negative);
        let after_point = f.constant::<X>(if self.scale > 0 { self.scale as u64 + 1 } else { 0 });
        let digits = f.sub_or_zero_x(rest, after_point);
        let most = f.constant::<X>(self.whole as u64 + 1);
        let digits = f.select_x(digits, Cond::Below, most, digits, most);
        let (zero, nothing) = (f.constant::<X>(b'0' as u64), f.constant::<X>(0));
        let digits = f.select_x(first, Cond::Eq, zero, nothing, digits);
        let of_sign = f.constant::<X>(self.whole as u64 + 2);
        let mut form = f.madd_x(is_negative, of_sign, digits);
        if self.left_out > 0 {
            // The last digits as the highest bytes, and something that isn't a 0 before them.
            let left_out = f.constant::<X>(self.left_out as u64);
            let before = f.sub_or_zero_x(len, left_out);
            let end = f.add_p(start, before);
            let last = f.ldur_x(end, 0);
            let last = if self.left_out < 8 { f.lsl_x(last, 64 - 8 * self.left_out) } else { last };
            let zeros = f.constant::<X>(u64::from_le_bytes([b'0'; 8]));
            let others = f.eor_x(last, zeros);
            let bits = f.leading_zeros_x(others);
            let count = f.lsr_x(bits, 3);
            let of_digits = f.constant::<X>(self.left_out as u64 + 1);
            form = f.madd_x(form, of_digits, count);
        }
        let forms = f.constant::<P>(self.forms.as_ptr() as u64);
        let offset = f.lsl_x(form, size_of::<Form>().ilog2() as usize);
        let form = f.add_p(forms, offset);
        let (from, more) = f.ldp_q(start, 0);
        let (places, more_places) = f.ldp_q(form, 0);
        let (others, more_others) = f.ldp_q(form, 32);
        let (low, high) = f.tbl_32b_twice(from.cast::<B16>(), more.cast::<B16>(), places.cast::<B16>(), more_places.cast::<B16>());
        let low = f.orr_q(low, others);
        let high = f.orr_q(high, more_others);
        f.stp_q(low, high, strings, 0);
        let len = f.ldrb(form, 32 + LONGEST);
        let new = NewString::new(f, strings);
        new.skip(f, len);
        new.finish(f)
    }
}

impl fmt::Debug for NumberFormat {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "NumberFormat({:?})", ConstantText::new(self.written.as_bytes()))
    }
}
