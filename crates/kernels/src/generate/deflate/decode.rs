//! Decodes several places of a block at once, see [`deflate`](super).

use super::{COPY_MASK, Distance, EXTRA_DISTANCE_MASK, EXTRA_MASK, LENGTH, MISSING, MISSING_DISTANCE, MISSING_SYMBOL, SECOND_BITS, SECOND_DISTANCE_BITS, SECOND_DISTANCE_START, SECOND_START, Symbol, Token, bits};
use backend::{BitRange, Builder, Function, Label, Mask, P, Val, Var, X};
use std::mem::offset_of;

/// The most places that are decoded at once.
pub const PARTS: usize = 5;

/// A block, and where decoding is in there.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Decoding {
    pub input: *const u8,
    pub symbols: *const Symbol,
    pub distances: *const Distance,
    /// How many bits select an entry in the first tables.
    pub symbol_bits: u64,
    pub distance_bits: u64,
    /// The next bit of each part, counted from the start of the input.
    pub at: [u64; PARTS],
}

/// Decodes up to this many tokens of each part, at least one. The first ones of all parts come first, then the second ones. It stops before that if a token is [missing](Token::missing) in one of
/// them. Returns how many are left, together with those that the missing one is a part of. For each token, up to 8 bytes after the last bit that was used are read.
pub type DecodeFn = unsafe extern "C" fn(*mut Decoding, tokens: *mut Token, rounds: usize) -> u64;

/// What's the same for all parts.
struct Block {
    state: Var<P>,
    input: Var<P>,
    symbols: Var<P>,
    distances: Var<P>,
    /// All bits that don't select an entry.
    not_symbol: Var<X>,
    not_distance: Var<X>,
}

struct Registers {
    at: Var<X>,
    /// What comes there. Finding that out doesn't have to wait for loading more bits, because the ones before are always enough.
    symbol: Var<X>,
}

/// The kernel for this many parts.
pub fn decoder(parts: usize) -> Function {
    let mut f = Builder::new();
    let (state, tokens, rounds) = (f.parameter::<P>(), f.parameter::<P>(), f.parameter::<X>());
    let [input, symbols, distances] = [offset_of!(Decoding, input), offset_of!(Decoding, symbols), offset_of!(Decoding, distances)].map(|offset| {
        let pointer = f.ldr_p(state, offset);
        f.variable(pointer)
    });
    let ones = f.constant::<X>(u64::MAX);
    let [not_symbol, not_distance] = [offset_of!(Decoding, symbol_bits), offset_of!(Decoding, distance_bits)].map(|offset| {
        let count = f.ldr_x(state, offset);
        let others = f.lsl_x_by(ones, count);
        f.variable(others)
    });
    let block = Block { state, input, symbols, distances, not_symbol, not_distance };
    let place = |part: usize| offset_of!(Decoding, at) + 8 * part;
    let all: Vec<Registers> = (0..parts).map(|part| {
        let at = f.ldr_x(state, place(part));
        let at = f.variable(at);
        let bits = block.load(&mut f, at);
        let symbol = block.symbol(&mut f, bits);
        Registers { at, symbol: f.variable(symbol) }
    }).collect();
    let [rare, next, done] = [(); 3].map(|()| f.label());

    let start = f.place_here();
    let mut any: Option<Val<X>> = None;
    for (number, part) in all.iter().enumerate() {
        let bits = block.load(&mut f, part.at);
        let (token, rest) = block.finish(&mut f, part.at, bits, part.symbol.fixed());
        let symbol = block.symbol(&mut f, rest);
        f.set(part.symbol, symbol);
        f.str_x(token, tokens, 8 * number);
        any = Some(any.map_or(token, |any| f.orr_x(any, token)));
    }
    f.branch_any_x(any.expect("there's at least one"), Mask(MISSING), rare);
    f.place(next);
    let after = f.add_p_imm(tokens, 8 * parts);
    f.set(tokens, after);
    let left = f.sub_x_imm(rounds, 1);
    f.set(rounds, left);
    f.branch_not_zero(rounds, start);

    f.place(done);
    for (number, part) in all.iter().enumerate() {
        f.str_x(part.at, state, place(number));
    }
    f.ret(rounds.fixed());

    f.set_rare(true);
    f.place(rare);
    let zero = f.mov_x_imm(0);
    let stops = f.variable(zero);
    for (number, part) in all.iter().enumerate() {
        block.look_again(&mut f, part.at, tokens, 8 * number, stops);
        let bits = block.load(&mut f, part.at);
        let symbol = block.symbol(&mut f, bits);
        f.set(part.symbol, symbol);
    }
    f.branch_not_zero(stops, done);
    f.jump(next);
    f.finish()
}

impl Block {
    /// The bits from this one on, at least 57 of them.
    fn load(&self, f: &mut Builder, at: Var<X>) -> Val<X> {
        let byte = f.lsr_x(at, 3);
        let word = f.ldr_x_byte(self.input, byte);
        let used = f.and_x_imm(at, Mask(bits(0, 3)));
        f.lsr_x_by(word, used)
    }

    fn symbol(&self, f: &mut Builder, bits: Val<X>) -> Val<X> {
        let place = f.bic_x(bits, self.not_symbol);
        f.ldr_x_at(self.symbols, place)
    }

    /// Makes a token of a symbol with its additional bits, and a distance. Also returns the bits after that.
    fn finish(&self, f: &mut Builder, at: Var<X>, bits: Val<X>, symbol: Val<X>) -> (Val<X>, Val<X>) {
        let rest = f.lsr_x_by(bits, symbol);
        let place = f.bic_x(rest, self.not_distance);
        let distance = f.ldr_x_at(self.distances, place);

        let before = f.lsr_x(symbol, 8);
        let more = f.lsr_x_by(bits, before);
        let more = f.and_x_lsr(more, symbol, EXTRA_MASK.start as usize);
        let token = f.add_x_lsl(symbol, more, LENGTH.start as usize);
        let far = far(f, rest, distance);
        let token = f.with_low_17_x(token, far);
        let token = f.with_high_11_x(token, at);

        let used = f.and_x_lsr(distance, symbol, COPY_MASK.start as usize);
        let after = f.add_x_byte(at, symbol);
        let after = f.add_x_byte(after, used);
        f.set(at, after);
        (token, f.lsr_x_by(rest, used))
    }

    /// Looks into the second tables, if the token of this part needs that. `stops` is set if it isn't there either.
    fn look_again(&self, f: &mut Builder, at: Var<X>, tokens: Var<P>, place: usize, stops: Var<X>) {
        let [symbol, distance, broken, over] = [(); 4].map(|()| f.label());
        let token = f.ldr_x(tokens, place);
        let token = f.variable(token);
        f.branch_any_x(token, Mask(MISSING_SYMBOL), symbol);
        f.branch_any_x(token, Mask(MISSING_DISTANCE), distance);
        f.jump(over);

        f.place(symbol);
        let next = self.load(f, at);
        let entry = self.second(f, self.symbols, next, token.fixed(), offset_of!(Decoding, symbol_bits), [SECOND_START, SECOND_BITS], broken);
        let missing = f.with_high_11_x(entry, at);
        f.str_x(missing, tokens, place);
        f.branch_any_x(entry, Mask(MISSING_SYMBOL), broken);
        let (whole, _) = self.finish(f, at, next, entry);
        f.str_x(whole, tokens, place);
        f.set(token, whole);
        f.branch_any_x(token, Mask(MISSING_DISTANCE), distance);
        f.jump(over);

        f.place(distance);
        let length = f.ubfx_x(token, LENGTH);
        // It doesn't matter without a copy.
        let is_needed = f.label();
        f.branch_not_zero(length, is_needed);
        let nothing = f.mov_x_imm(0);
        let without = f.with_low_17_x(token, nothing);
        f.str_x(without, tokens, place);
        f.jump(over);
        f.place(is_needed);
        let next = self.load(f, at);
        let entry = self.second(f, self.distances, next, token.fixed(), offset_of!(Decoding, distance_bits), [SECOND_DISTANCE_START, SECOND_DISTANCE_BITS], broken);
        let far = far(f, next, entry);
        let whole = f.with_low_17_x(token, far);
        f.str_x(whole, tokens, place);
        f.branch_any_x(whole, Mask(MISSING_DISTANCE), broken);
        let after = f.add_x_byte(at, entry);
        f.set(at, after);
        f.jump(over);

        f.place(broken);
        let one = f.mov_x_imm(1);
        f.set(stops, one);
        f.place(over);
    }

    /// The entry in a second table, whose place is a part of the token. `first_bits` is where the number of bits for the first table is.
    #[allow(clippy::too_many_arguments)]
    fn second(&self, f: &mut Builder, tables: Var<P>, next: Val<X>, token: Val<X>, first_bits: usize, [start, count]: [BitRange; 2], broken: Label) -> Val<X> {
        let (start, count) = (f.ubfx_x(token, start), f.ubfx_x(token, count));
        f.branch_zero(count, broken);
        let ones = f.constant::<X>(u64::MAX);
        let others = f.lsl_x_by(ones, count);
        let first_bits = f.ldr_x(self.state, first_bits);
        let rest = f.lsr_x_by(next, first_bits);
        let number = f.bic_x(rest, others);
        let number = f.add_x(number, start);
        f.ldr_x_at(tables, number)
    }
}

/// The distance, whether it isn't there, and more bits after these 17.
fn far(f: &mut Builder, bits: Val<X>, distance: Val<X>) -> Val<X> {
    let before = f.lsr_x(distance, 8);
    let more = f.lsr_x_by(bits, before);
    let more = f.and_x_lsr(more, distance, EXTRA_DISTANCE_MASK as usize);
    f.add_x_lsr(more, distance, 16)
}
