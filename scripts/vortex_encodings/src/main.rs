//! Writes two files in which each column has an encoding that is chosen here, and not by the library. It never uses some of them on its own.

use std::sync::Arc;
use vortex::{
    VortexSessionDefault,
    array::{
        ArrayRef, ExecutionCtx, IntoArray, VortexSessionExecute,
        arrays::{
            BoolArray, ChunkedArray, ConstantArray, DecimalArray, DictArray, FixedSizeListArray, ListArray, ListViewArray, MaskedArray, NullArray, PrimitiveArray, RunEnd, StructArray, VarBinArray, VarBinViewArray,
        },
        validity::Validity,
    },
    buffer::{Buffer, ByteBuffer},
    dtype::{DType, DecimalDType, Nullability},
    encodings::{
        alp::{RDEncoder, RDEncoderExt as _, alp_encode},
        bytebool::ByteBool,
        fastlanes::{BitPacked, FoR, RLEData},
        fsst::{fsst_compress, fsst_train_compressor},
        sequence::Sequence,
        sparse::Sparse,
        zigzag::zigzag_encode,
    },
    file::WriteOptionsSessionExt,
    layout::layouts::{flat::writer::FlatLayoutStrategy, table::TableStrategy},
    scalar::Scalar,
    session::VortexSession,
};
use vortex_onpair::{DEFAULT_CONFIG, onpair_compress};

/// The encodings that have blocks of 1,024 values. They are in a file of their own, because the others would only make it larger.
const IN_BLOCKS: [&str; 16] = [
    "packed", "packed_with_patches", "packed_and_nulls", "packed_from_the_middle", "no_bits", "added", "runs_in_blocks", "runs_in_blocks_from_the_middle", "runs_in_blocks_and_nulls", "scaled_with_patches",
    "halves_with_patches", "sparse", "chunks", "runs_from_the_middle", "bits_from_the_middle", "dictionary_with_null_codes",
];
/// How many rows are cut off at the start of some arrays, so that they start in the middle of a block, a byte or a run.
const CUT: usize = 13;

fn main() -> anyhow::Result<()> {
    let folder = std::env::args().nth(1).expect("the folder for the files");
    write(&format!("{folder}/encodings.vortex"), 130, |_| true)?;
    write(&format!("{folder}/blocks.vortex"), 1100, |name| IN_BLOCKS.contains(&name))
}

fn write(path: &str, rows: usize, is_wanted: impl Fn(&str) -> bool) -> anyhow::Result<()> {
    let session = VortexSession::default();
    let mut columns = columns(rows, &mut session.create_execution_ctx())?;
    columns.retain(|(name, _)| is_wanted(name));
    for (name, array) in &columns {
        assert_eq!(array.len(), rows, "{name}");
    }
    let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
    let table = StructArray::try_new(names.into(), columns.iter().map(|(_, array)| array.clone()).collect::<Vec<_>>(), rows, Validity::NonNullable)?;
    // Without anything that compresses it again.
    let flat = Arc::new(FlatLayoutStrategy::default());
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async {
        use vortex::io::session::RuntimeSessionExt;
        let session = session.with_tokio();
        let mut file = tokio::fs::File::create(path).await?;
        session.write_options().with_strategy(Arc::new(TableStrategy::new(flat.clone(), flat))).write(&mut file, table.into_array().to_array_stream()).await?;
        anyhow::Ok(())
    })
}

/// The same numbers each time.
fn random(seed: u64) -> impl FnMut(u64) -> u64 {
    let mut state = seed;
    move |below| {
        state = state.wrapping_add(0x9e3779b97f4a7c15);
        let z = (state ^ state >> 30).wrapping_mul(0xbf58476d1ce4e5b9);
        let z = (z ^ z >> 27).wrapping_mul(0x94d049bb133111eb);
        (z ^ z >> 31) % below
    }
}

fn columns(rows: usize, ctx: &mut ExecutionCtx) -> anyhow::Result<Vec<(&'static str, ArrayRef)>> {
    let mut r = random(1);
    let mut below = |n: u64| r(n);
    let mut numbers = |n: usize, most: u64| -> Vec<i32> { (0..n).map(|_| below(most) as i32).collect() };
    let small = numbers(rows, 50);
    let long = numbers(rows + CUT, 50);
    let nulls: Vec<bool> = numbers(rows, 5).iter().map(|n| *n > 0).collect();
    let valid = Validity::from_iter(nulls.iter().copied());
    let flags: Vec<bool> = numbers(rows + CUT, 3).iter().map(|n| *n > 0).collect();
    let runs: Vec<i32> = numbers(300, 1000).into_iter().zip(numbers(300, 9)).flat_map(|(value, len)| vec![value; len as usize + 1]).take(rows + CUT).collect();
    let with_nulls = |values: &[i32]| PrimitiveArray::from_option_iter(values.iter().zip(&nulls).map(|(value, valid)| valid.then_some(*value)));
    let words = ["", "a", "short", "exactly 12 b", "one that is longer than that", "and another one that is long as well"];
    let texts: Vec<Option<&str>> = small.iter().zip(&nulls).map(|(n, valid)| valid.then_some(words[*n as usize % words.len()])).collect();
    let views = VarBinViewArray::from_iter_nullable_str(texts.iter().copied()).into_array();
    let all_views = VarBinViewArray::from_iter_str(small.iter().map(|n| words[*n as usize % words.len()])).into_array();
    let prices: Vec<f64> = small.iter().map(|n| *n as f64 / 4.0 + 0.01).collect();
    let mut floats = prices.clone();
    floats[7] = f64::NAN;
    floats[rows - 50] = 1.0 / 3.0;
    let fractions: Vec<f64> = (0..rows).map(|i| 1.0 + small[i] as f64 / 49.7).collect();
    let mut others = fractions.clone();
    others[3] = -1e200;
    others[rows - 60] = 5e-300;
    let halves = |values: &[f64]| RDEncoder::new(&fractions).encode(PrimitiveArray::from_iter(values.iter().copied()).as_view()).into_array();
    let primitive = |values: &[i32]| PrimitiveArray::from_iter(values.iter().copied());
    let packed = |values: &[i32], width: u8, ctx: &mut ExecutionCtx| anyhow::Ok(BitPacked::encode(&PrimitiveArray::from_iter(values.iter().copied()).into_array(), width, ctx)?.into_array());

    // Lists that are in any order, share values, and leave some out.
    let elements = PrimitiveArray::from_iter(0..500i64).into_array();
    let (starts, lengths): (Vec<u32>, Vec<u32>) = small.iter().map(|n| ((n * 7) as u32, (n % 4) as u32)).unzip();
    let ends: Vec<u32> = std::iter::once(0).chain(small.iter().scan(0, |end, n| { *end += (n % 3) as u32; Some(*end) })).collect();
    let values = PrimitiveArray::from_iter((0..*ends.last().unwrap()).map(|n| n as i32 % 17)).into_array();
    let few_lists = ListArray::try_new(PrimitiveArray::from_iter([1i32, 2, 3, 4, 5, 6]).into_array(), PrimitiveArray::from_iter([0u32, 2, 2, 6]).into_array(), Validity::NonNullable, ctx)?.into_array();
    let point = |valid: Validity| -> anyhow::Result<ArrayRef> { Ok(StructArray::try_new(["x", "text"].into(), vec![primitive(&small).into_array(), views.clone()], rows, valid)?.into_array()) };
    let decimal = DecimalDType::new(9, 2);
    let decimals = Buffer::from(small.iter().map(|n| n * 1000 - 20_000).collect::<Vec<i32>>());

    Ok(vec![
        ("bits", BoolArray::from_iter(flags[..rows].iter().copied()).into_array()),
        ("bits_and_nulls", BoolArray::from_iter(flags.iter().zip(&nulls).map(|(flag, valid)| valid.then_some(*flag))).into_array()),
        ("bits_from_the_middle", BoolArray::from_iter(flags.iter().copied()).into_array().slice(CUT..CUT + rows)?),
        ("bytes", ByteBool::from_vec(flags[..rows].to_vec(), Validity::NonNullable).into_array()),
        ("bytes_and_nulls", ByteBool::from_vec(flags[..rows].to_vec(), valid.clone()).into_array()),
        ("masked", MaskedArray::try_new(primitive(&small).into_array(), valid.clone(), ctx)?.into_array()),
        ("plain_and_nulls", with_nulls(&small).into_array()),
        ("packed", packed(&small, 6, ctx)?),
        ("packed_with_patches", packed(&small, 5, ctx)?),
        ("packed_and_nulls", BitPacked::encode(&with_nulls(&small).into_array(), 5, ctx)?.into_array()),
        ("packed_from_the_middle", packed(&long, 5, ctx)?.slice(CUT..CUT + rows)?),
        ("no_bits", packed(&vec![0; rows], 0, ctx)?),
        ("added", FoR::encode(PrimitiveArray::from_iter(small.iter().map(|n| *n as i64 - 1_000_000_000_000)), ctx)?.into_array()),
        ("zigzag", zigzag_encode(PrimitiveArray::from_iter(small.iter().map(|n| *n as i16 - 25)).as_view())?.into_array()),
        ("sequence", Sequence::try_new_typed(5_000i32, -3, Nullability::Nullable, rows)?.into_array()),
        ("sequence_without_sign", Sequence::try_new_typed(u64::MAX - 5 * rows as u64, 5u64, Nullability::NonNullable, rows)?.into_array()),
        ("runs", RunEnd::encode(primitive(&runs[..rows]).into_array(), ctx)?.into_array()),
        ("runs_from_the_middle", RunEnd::encode(primitive(&runs).into_array(), ctx)?.into_array().slice(CUT..CUT + rows)?),
        ("runs_in_blocks", RLEData::encode(primitive(&runs[..rows]).as_view(), ctx)?.into_array()),
        ("runs_in_blocks_from_the_middle", RLEData::encode(primitive(&runs).as_view(), ctx)?.into_array().slice(CUT..CUT + rows)?),
        ("runs_in_blocks_and_nulls", RLEData::encode(with_nulls(&runs).as_view(), ctx)?.into_array()),
        ("sparse", Sparse::try_new(PrimitiveArray::from_iter([3u16, 70, rows as u16 - 1]).into_array(), PrimitiveArray::from_iter([1i64, -2, 3]).into_array(), rows, Scalar::from(77i64), ctx)?.into_array()),
        ("sparse_texts", Sparse::try_new(PrimitiveArray::from_iter([0u16, 105]).into_array(), VarBinViewArray::from_iter_nullable_str([Some("first"), Some("one that is longer than that")]).into_array(), rows, Scalar::null(DType::Utf8(Nullability::Nullable)), ctx)?.into_array()),
        ("sparse_from_the_middle", Sparse::try_new(PrimitiveArray::from_iter([3u16, 20, 70]).into_array(), PrimitiveArray::from_iter([1i64, -2, 3]).into_array(), rows + CUT, Scalar::from(77i64), ctx)?.into_array().slice(CUT..CUT + rows)?),
        ("scaled", alp_encode(PrimitiveArray::from_iter(prices.iter().copied()).as_view(), None, ctx)?.into_array()),
        ("scaled_with_patches", alp_encode(PrimitiveArray::from_iter(floats.iter().copied()).as_view(), None, ctx)?.into_array()),
        ("scaled_short", alp_encode(PrimitiveArray::from_iter(small.iter().map(|n| *n as f32 / 10.0)).as_view(), None, ctx)?.into_array()),
        ("halves", halves(&fractions)),
        ("halves_with_patches", halves(&others)),
        ("texts_with_offsets", VarBinArray::from_nullable_strs(texts.clone()).into_array()),
        ("texts_with_views", views.clone()),
        ("symbols", { let compressor = fsst_train_compressor(&views, ctx)?; fsst_compress(&views, &compressor, ctx)?.into_array() }),
        ("tokens", onpair_compress(&views, DEFAULT_CONFIG, ctx)?),
        ("tokens_without_nulls", onpair_compress(&all_views, DEFAULT_CONFIG, ctx)?),
        ("dictionary", DictArray::try_new(PrimitiveArray::from_iter(small.iter().map(|n| *n as u8 % 6)).into_array(), VarBinViewArray::from_iter_str(words).into_array())?.into_array()),
        ("dictionary_with_null_codes", DictArray::try_new(PrimitiveArray::from_option_iter(small.iter().zip(&nulls).map(|(n, valid)| valid.then_some(*n as u8 % 3))).into_array(), PrimitiveArray::from_iter([10i64, 20, 30]).into_array())?.into_array()),
        ("dictionary_with_null_values", DictArray::try_new(PrimitiveArray::from_iter(small.iter().map(|n| *n as u16 % 3)).into_array(), PrimitiveArray::from_option_iter([Some(10i64), None, Some(30)]).into_array())?.into_array()),
        ("dictionary_of_lists", DictArray::try_new(PrimitiveArray::from_iter(small.iter().map(|n| *n as u8 % 3)).into_array(), few_lists)?.into_array()),
        ("decimals", DecimalArray::try_new(decimals, decimal, valid.clone(), ctx)?.into_array()),
        ("one_text", ConstantArray::new(Scalar::utf8("the same text for each row", Nullability::NonNullable), rows).into_array()),
        ("nothing", NullArray::new(rows).into_array()),
        ("one_null", ConstantArray::new(Scalar::null(DType::Utf8(Nullability::Nullable)), rows).into_array()),
        ("one_decimal", ConstantArray::new(Scalar::decimal((-12345i32).into(), decimal, Nullability::NonNullable), rows).into_array()),
        ("one_list", ConstantArray::new(Scalar::list(Arc::new(DType::from(vortex::dtype::PType::I32)), vec![Scalar::from(1i32), Scalar::from(2i32)], Nullability::NonNullable), rows).into_array()),
        ("chunks", ChunkedArray::from_iter([packed(&small[..rows / 2], 6, ctx)?, primitive(&small[rows / 2..rows / 2 + 1]).into_array(), RunEnd::encode(primitive(&small[rows / 2 + 1..]).into_array(), ctx)?.into_array()]).into_array()),
        ("lists", ListArray::try_new(values.clone(), PrimitiveArray::from_iter(ends).into_array(), valid.clone(), ctx)?.into_array()),
        ("lists_in_any_order", ListViewArray::try_new(elements, PrimitiveArray::from_iter(starts).into_array(), PrimitiveArray::from_iter(lengths).into_array(), valid.clone(), ctx)?.into_array()),
        ("three_each", FixedSizeListArray::new(PrimitiveArray::from_iter((0..3 * rows).map(|i| (i % 11) as i16)).into_array(), 3, valid.clone(), rows).into_array()),
        ("point", point(Validity::NonNullable)?),
        ("maybe_point", point(valid)?),
        ("binary", VarBinArray::from_vec(small.iter().map(|n| ByteBuffer::from(vec![*n as u8; *n as usize % 5])).collect(), DType::Binary(Nullability::NonNullable)).into_array()),
    ])
}
