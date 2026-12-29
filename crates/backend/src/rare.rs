//! A way out of generated code for lanes that hardly ever occur, such as the sine of 1e300. Calculating them in the loop as well would make it slower for all others.
//!
//! ```text
//! kernel:  usual result → is any lane rare? ─ no → goes on
//!                             ↓ yes
//!          rare_2d → saves all registers → a function in Rust, for each lane → goes on with its results
//! ```

use std::arch::naked_asm;

/// What [`rare_2d`](crate::Builder::rare_2d) needs, as a `static`.
#[repr(C)]
pub struct RareLanes {
    /// The instruction calls this. It has to be the first field.
    entry: unsafe extern "C" fn(),
    /// Given the input of a lane and its usual result, both as bits. If one of the lanes is rare, it's called for both of them.
    function: fn(u64, u64) -> u64,
}

impl RareLanes {
    pub const fn new(function: fn(u64, u64) -> u64) -> Self {
        RareLanes { entry, function }
    }

    pub fn call(&self, input: u64, result: u64) -> u64 {
        (self.function)(input, result)
    }
}

/// Calls [`run`] for the vectors in `v28` and `v29`, and the [`RareLanes`] in `d31`. It changes nothing but `v29`, `v30` and `x30`, so the code around it doesn't have to know that
/// there's a call.
#[unsafe(naked)]
unsafe extern "C" fn entry() {
    naked_asm!(
        "stp x29, x30, [sp, #-16]!",
        "mov x29, sp",
        "sub sp, sp, #624",
        "stp x0, x1, [sp]",
        "stp x2, x3, [sp, #16]",
        "stp x4, x5, [sp, #32]",
        "stp x6, x7, [sp, #48]",
        "stp x8, x9, [sp, #64]",
        "stp x10, x11, [sp, #80]",
        "stp x12, x13, [sp, #96]",
        "stp x14, x15, [sp, #112]",
        "stp x16, x17, [sp, #128]",
        "stp q0, q1, [sp, #144]",
        "stp q2, q3, [sp, #176]",
        "stp q4, q5, [sp, #208]",
        "stp q6, q7, [sp, #240]",
        "stp q8, q9, [sp, #272]",
        "stp q10, q11, [sp, #304]",
        "stp q12, q13, [sp, #336]",
        "stp q14, q15, [sp, #368]",
        "stp q16, q17, [sp, #400]",
        "stp q18, q19, [sp, #432]",
        "stp q20, q21, [sp, #464]",
        "stp q22, q23, [sp, #496]",
        "stp q24, q25, [sp, #528]",
        "stp q26, q27, [sp, #560]",
        "stp q28, q29, [sp, #592]",
        "add x0, sp, #592",
        "fmov x1, d31",
        "bl {run}",
        "ldp q28, q29, [sp, #592]",
        "ldp q26, q27, [sp, #560]",
        "ldp q24, q25, [sp, #528]",
        "ldp q22, q23, [sp, #496]",
        "ldp q20, q21, [sp, #464]",
        "ldp q18, q19, [sp, #432]",
        "ldp q16, q17, [sp, #400]",
        "ldp q14, q15, [sp, #368]",
        "ldp q12, q13, [sp, #336]",
        "ldp q10, q11, [sp, #304]",
        "ldp q8, q9, [sp, #272]",
        "ldp q6, q7, [sp, #240]",
        "ldp q4, q5, [sp, #208]",
        "ldp q2, q3, [sp, #176]",
        "ldp q0, q1, [sp, #144]",
        "ldp x16, x17, [sp, #128]",
        "ldp x14, x15, [sp, #112]",
        "ldp x12, x13, [sp, #96]",
        "ldp x10, x11, [sp, #80]",
        "ldp x8, x9, [sp, #64]",
        "ldp x6, x7, [sp, #48]",
        "ldp x4, x5, [sp, #32]",
        "ldp x2, x3, [sp, #16]",
        "ldp x0, x1, [sp]",
        "add sp, sp, #624",
        "ldp x29, x30, [sp], #16",
        "ret",
        run = sym run,
    )
}

/// `lanes` has the two inputs, and then the two results.
extern "C" fn run([inputs, results]: &mut [[u64; 2]; 2], of: &RareLanes) {
    inputs.iter().zip(results).for_each(|(input, result)| *result = of.call(*input, *result));
}
