//! Compares our encoding with what `clang` makes of the printed instructions, for the M4 and for
//! Graviton5 (Neoverse V3).

use super::Random;
use crate::{
    allocate::MAX_SLOTS,
    func::{Block, Code},
    inst::Inst,
    operand::{Class, Kind, Label, Literal, Physical, Sampler, Slot},
};
use std::process::Command;

const BLOCKS: usize = 4000;
const LITERALS: usize = 50;

impl Sampler<Physical> for Random {
    fn input(&mut self, kind: Kind) -> Physical {
        let class = kind.class();
        Physical::new(class, self.below(if class == Class::General { 31 } else { 32 }) as u8)
    }
    fn output(&mut self, kind: Kind) -> Physical {
        self.input(kind)
    }
    fn below(&mut self, n: u32) -> u32 {
        // The largest and smallest numbers are the most interesting ones.
        match self.below(4) {
            0 => 0,
            1 => n - 1,
            _ => self.below(n as usize) as u32,
        }
    }
    fn label(&mut self) -> Option<Label> {
        Some(Label(self.below(BLOCKS) as u32))
    }
    fn literal(&mut self) -> Option<Literal> {
        Some(Literal(self.below(LITERALS) as u32))
    }
    fn slot(&mut self) -> Option<Slot> {
        // Vectors and the whole frame need an even one.
        Some(Slot(self.below(MAX_SLOTS / 2) as u32 * 2))
    }
}

#[test]
fn matches_clang() {
    let mut random = Random(1);
    let kinds = Inst::<Physical>::NAMES.len();
    let blocks = (0..BLOCKS).map(|b| {
        let insts = (0..5).map(|i| {
            let sample = || Inst::sample((b * 5 + i) % kinds, &mut random).unwrap();
            // An instruction can't write two results to the same register.
            let is_same = |inst: &Inst<_>| matches!(inst, Inst::ldp_q { t, u, .. } | Inst::ldp_x { t, u, .. } | Inst::ldp_p { t, u, .. } if t == u);
            std::iter::repeat_with(sample).find(|inst| !is_same(inst)).unwrap()
        });
        Block { label: Label(b as u32), insts: insts.collect(), is_rare: false }
    });
    let blocks = blocks.collect();
    let literals = (0..LITERALS).map(|_| random.vector()).collect();
    let code = Code { blocks, parameters: vec![], literals, positions: (0..BLOCKS).collect() };

    // It rejects instructions that one of these doesn't have.
    // AES and SHA are optional for this core, but Graviton5 has them.
    let [clang, graviton] = ["apple-m4", "neoverse-v3+aes+sha2+sha3"].map(|cpu| assemble(&code.to_string(), cpu));
    assert_eq!(clang, graviton);
    let ours = code.encode().unwrap();
    let mut at = 0;
    for inst in code.blocks.iter().flat_map(|b| &b.insts) {
        let words = at..at + inst.words() as usize;
        assert_eq!(ours[words.clone()], clang[words.clone()], "`{inst}`: {:08x?}, clang: {:08x?}", &ours[words.clone()], &clang[words.clone()]);
        at = words.end;
    }
    // The constants, and the padding before them.
    assert_eq!(ours[at..], clang[at..]);
}

fn assemble(text: &str, cpu: &str) -> Vec<u32> {
    // Finding markers in the object file is easier than parsing it.
    const MARKER: &str = ".quad 0x0123456789abcdef, 0xfedcba9876543210\n";
    let directory = std::env::temp_dir().join(format!("encoder-test-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let (source, object) = (directory.join("test.s"), directory.join("test.o"));
    std::fs::write(&source, format!(".text\n.p2align 4\n{MARKER}{text}{MARKER}")).unwrap();
    let status = Command::new("clang").args(["-c", &format!("-mcpu={cpu}"), "-o"]).args([&object, &source]).status().unwrap();
    assert!(status.success());
    let bytes = std::fs::read(&object).unwrap();
    std::fs::remove_dir_all(&directory).unwrap();

    let marker: Vec<u8> = [0x0123456789abcdefu64, 0xfedcba9876543210].iter().flat_map(|m| m.to_le_bytes()).collect();
    let mut found = (0..bytes.len() - 16).filter(|&i| bytes[i..i + 16] == marker);
    let (start, end) = (found.next().unwrap() + 16, found.next().unwrap());
    bytes[start..end].as_chunks::<4>().0.iter().map(|w| u32::from_le_bytes(*w)).collect()
}
