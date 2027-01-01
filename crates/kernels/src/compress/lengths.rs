//! Finds the best lengths of Huffman codes.

/// How many bits the code of each symbol should have, at most `most`, from how often it comes. Those that never do have 0. There have to be at least two others.
pub fn code_lengths(counts: &[u32], most: u32) -> Vec<u8> {
    let mut symbols: Vec<usize> = (0..counts.len()).filter(|symbol| counts[*symbol] > 0).collect();
    assert!(symbols.len() >= 2 && symbols.len() <= 1 << most, "there's a code for each");
    symbols.sort_by_key(|symbol| counts[*symbol]);
    // The two rarest nodes become one, again and again. New ones are at least as frequent as those before, so both queues stay sorted.
    let count = symbols.len();
    let mut weights: Vec<u64> = symbols.iter().map(|symbol| counts[*symbol] as u64).collect();
    let mut parents = vec![0; 2 * count - 1];
    let (mut leaf, mut inner) = (0, count);
    for new in count..2 * count - 1 {
        let mut rarest = || {
            let is_leaf = leaf < count && (inner >= new || weights[leaf] <= weights[inner]);
            let next = if is_leaf { &mut leaf } else { &mut inner };
            *next += 1;
            *next - 1
        };
        let pair = [rarest(), rarest()];
        pair.iter().for_each(|node| parents[*node] = new);
        weights.push(weights[pair[0]] + weights[pair[1]]);
    }
    let mut depths = vec![0u32; 2 * count - 1];
    for node in (0..2 * count - 2).rev() {
        depths[node] = depths[parents[node]] + 1;
    }
    let mut lengths: Vec<u32> = depths[..count].iter().map(|depth| (*depth).min(most)).collect();
    // Codes that were cut take too much room. The rarest ones that aren't as long yet get longer until all fit.
    let room = |length: u32| 1i64 << (most - length);
    let mut left = (1i64 << most) - lengths.iter().map(|length| room(*length)).sum::<i64>();
    while left < 0 {
        let at = lengths.iter().position(|length| *length < most).expect("they fit if all are that long");
        // The longest of the shorter ones costs the least.
        let longest = lengths.iter().copied().filter(|length| *length < most).max().expect("there's one");
        let at = (at..count).find(|at| lengths[*at] == longest).expect("it's one of them");
        left += room(longest) - room(longest + 1);
        lengths[at] += 1;
    }
    // What's left over goes to the most frequent ones.
    for at in (0..count).rev() {
        while lengths[at] > 1 && left >= room(lengths[at] - 1) - room(lengths[at]) {
            left -= room(lengths[at] - 1) - room(lengths[at]);
            lengths[at] -= 1;
        }
    }
    assert_eq!(left, 0, "the codes fill all of the room");
    let mut all = vec![0; counts.len()];
    symbols.iter().zip(lengths).for_each(|(symbol, length)| all[*symbol] = length as u8);
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_fit_and_frequent_ones_are_short() {
        let mut state = 1;
        for round in 0..3000 {
            let mut next = |below: u64| random::next(&mut state) % below;
            let symbols = 2 + next(280) as usize;
            let skew = next(20);
            let counts: Vec<u32> = (0..symbols).map(|_| (next(1 << 20) >> next(skew + 1)) as u32 * (round % 3 > 0 || next(3) > 0) as u32).collect();
            if counts.iter().filter(|count| **count > 0).count() < 2 {
                continue;
            }
            for most in [9, 11, 15] {
                if counts.iter().filter(|count| **count > 0).count() > 1 << most {
                    continue;
                }
                let lengths = code_lengths(&counts, most);
                assert_eq!(lengths.iter().filter(|length| **length > 0).map(|length| 1u64 << (most - *length as u32)).sum::<u64>(), 1 << most);
                for (a, b) in counts.iter().zip(&lengths).zip(counts.iter().zip(&lengths).skip(1)) {
                    assert!((*a.0 > 0) == (*a.1 > 0) && *a.1 as u32 <= most);
                    assert!(*a.0 == 0 || *b.0 == 0 || a.0 <= b.0 || a.1 <= b.1, "{counts:?}");
                }
            }
        }
        assert_eq!(code_lengths(&[1, 1, 2, 4, 0, 8], 11), [4, 4, 3, 2, 0, 1]);
    }
}
