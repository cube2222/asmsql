//! Functions of numbers that came later: angles, roots, divisors and the like. How exact they are is tested where they're calculated.

use crate::common::*;
use runtime::{MemoryColumn, MemoryTable, Type};

fn run(sql: &str) -> Result<String, String> {
    let floats = [Some(0.5), None, Some(-1.0), Some(0.0), Some(-0.25)].map(|number: Option<f64>| number.map(|number| number.to_bits() as i64));
    let mut engine = engine();
    engine.add("t", MemoryTable::new(vec![
        ("x".into(), MemoryColumn::nullable(Type::Float64, &floats)),
        ("i".into(), MemoryColumn::nullable(Type::Int64, &[Some(12), Some(18), None, Some(0), Some(-7)])),
        ("s".into(), MemoryColumn::nullable(Type::Int32, &[Some(8), Some(-27), Some(5), Some(0), None])),
    ]));
    let rows = engine.query(sql).map_err(|error| error.to_string())?.rows;
    Ok(rows.iter().map(|row| row.map(|value| value.map_or("NULL".into(), |value| value.to_string())).collect::<Vec<_>>().join(" ")).collect::<Vec<_>>().join("|"))
}

#[track_caller]
fn check(expr: &str, expected: &str) {
    assert_eq!(run(&format!("SELECT {expr} FROM t")).as_deref(), Ok(expected), "{expr}");
}

#[track_caller]
fn check_error(sql: &str, expected: &str) {
    let result = run(sql);
    assert!(result.as_ref().is_err_and(|error| error.contains(expected)), "{sql}: {result:?}");
}

#[test]
fn angles() {
    check("round(sin(x), 6), round(cos(x), 6), round(tan(x), 6)", "0.479426 0.877583 0.546302|NULL NULL NULL|-0.841471 0.540302 -1.557408|0.0 1.0 0.0|-0.247404 0.968912 -0.255342");
    check("round(asin(x), 6), round(acos(x), 6), round(atan(x), 6)", "0.523599 1.047198 0.463648|NULL NULL NULL|-1.570796 3.141593 -0.785398|0.0 1.570796 0.0|-0.25268 1.823477 -0.244979");
    check("round(sinh(x), 6), round(cosh(x), 6), round(tanh(x), 6)", "0.521095 1.127626 0.462117|NULL NULL NULL|-1.175201 1.543081 -0.761594|0.0 1.0 0.0|-0.252612 1.031413 -0.244919");
    check("round(asinh(x), 6), round(acosh(x + 2), 6), round(atanh(x), 6)", "0.481212 1.566799 0.549306|NULL NULL NULL|-0.881374 0.0 -inf|0.0 1.316958 0.0|-0.247466 1.15881 -0.255413");
    check("round(atan2(x, i), 6), round(atan2(i, x), 6), round(cot(x), 6)", "0.041643 1.529154 1.830488|NULL NULL NULL|NULL NULL -0.642093|0.0 0.0 inf|-3.105894 -1.606495 -3.916317");
    // As exact as the number itself, however large it is.
    assert_eq!(run("SELECT sin(1e300), cos(1e22), tan(-1e10), sin(pi())").unwrap(), "-0.8178819121159085 0.523214785395139 0.5583496378112418 1.2246467991473532e-16");
    // Other types become the same float.
    assert_eq!(run("SELECT sin(1), sin(1.0), sin(1::REAL), sin(1::UBIGINT), sin(NULL)").unwrap(), "0.8414709848078965 0.8414709848078965 0.8414709848078965 0.8414709848078965 NULL");
    assert_eq!(run("SELECT pi(), degrees(pi()), radians(180), degrees(NULL), cos(radians(60)) < 0.5000001").unwrap(), "3.141592653589793 180.0 3.141592653589793 NULL true");
    // What's calculated from constants is a constant.
    check("round(sin(radians(30)), 12) + s", "8.5|-26.5|5.5|0.5|NULL");
}

/// As for the root of -1, there's an error if there's no real result, as in PostgreSQL. DuckDB and DataFusion return NaN.
#[test]
fn angles_without_a_result() {
    for (function, number) in [("sin", "'inf'"), ("cos", "'-inf'"), ("tan", "'inf'"), ("cot", "'inf'")] {
        check_error(&format!("SELECT {function}({number}::DOUBLE)"), "infinity isn't an angle");
        check_error(&format!("SELECT {function}(x + {number}::DOUBLE) FROM t"), "infinity isn't an angle");
    }
    for call in ["asin(x + 1.1)", "acos(x - 1)", "asin(2)", "acos('inf'::DOUBLE)", "acos(-1.0000000001)"] {
        check_error(&format!("SELECT {call} FROM t"), "only work for numbers from -1 to 1");
    }
    check_error("SELECT atanh(x * 3) FROM t", "`atanh` only works for numbers from -1 to 1");
    check_error("SELECT acosh(x) FROM t", "`acosh` only works for numbers from 1 on");
    // NaN stays what it is, and nobody needs the others.
    assert_eq!(run("SELECT sin(n), asin(n), acosh(n), atanh(n), atan2(n, 1), cbrt(n) FROM (SELECT 'nan'::DOUBLE AS n)").unwrap(), "nan nan nan nan nan nan");
    check("CASE WHEN x > 0 THEN round(acosh(x * 4), 6) END", "1.316958|NULL|NULL|NULL|NULL");
    assert_eq!(run("SELECT count(*) FROM t WHERE x >= -0.5 AND asin(x * 2) > 0").unwrap(), "1");
}

#[test]
fn roots_and_logarithms() {
    check("cbrt(s), round(cbrt(x) ^ 3, 12)", "2.0 0.5|-3.0 NULL|1.709975946676697 -1.0|0.0 0.0|NULL -0.25");
    check("log2(s + 28), log(2, 8), log(10, 1000)", "5.169925001442312 3.0 3.0|0.0 3.0 3.0|5.044394119358453 3.0 3.0|4.807354922057604 3.0 3.0|NULL 3.0 3.0");
    assert_eq!(run("SELECT cbrt(27), cbrt(-1000000), cbrt('inf'::DOUBLE), log2(0.125), log2(0)").unwrap(), "3.0 -100.0 inf -3.0 -inf");
    check_error("SELECT log2(x) FROM t", "a negative number has no logarithm");
}

#[test]
fn divisors() {
    check("gcd(i, 8), gcd(i, s), lcm(i, s)", "4 4 24|2 9 54|NULL NULL NULL|8 0 0|1 NULL NULL");
    assert_eq!(run("SELECT gcd(12, 18), gcd(0, 0), gcd(-12, 0), gcd(-9223372036854775808, 6), gcd(NULL, 1), lcm(4, 6), lcm(-4, 6), lcm(0, 5), lcm(0, 0), lcm(2147483647, 2)").unwrap(), "6 0 12 2 NULL 12 12 0 0 4294967294");
    // Also null if the other one is 0.
    check("lcm(i, 0), lcm(0, s), gcd(i, 0)", "0 0 12|0 0 18|NULL 0 NULL|0 0 0|0 NULL 7");
    for call in ["gcd(-9223372036854775808, 0)", "gcd(-9223372036854775808, -9223372036854775808)", "gcd(i + (-9223372036854775807 - 1), 0)"] {
        check_error(&format!("SELECT {call} FROM t WHERE i = 0"), "the result of `gcd` doesn't fit in 64 bits");
    }
    check_error("SELECT lcm(9223372036854775807, 2)", "");
    check_error("SELECT lcm(i, 9223372036854775807) FROM t", "");
    check_error("SELECT gcd(1.5, 2)", "gcd(1.5, 2)");
}

#[test]
fn factorials() {
    assert_eq!(run("SELECT factorial(0), factorial(5), factorial(20), factorial(21), factorial(33), factorial(NULL)").unwrap(), "1 120 2432902008176640000 51090942171709440000 8683317618811886495518194401280000000 NULL");
    check("factorial(CASE WHEN s < 20 THEN abs(s) END)", "40320|10888869450418352160768000000|120|1|NULL");
    check("factorial(5)::BIGINT + s", "128|93|125|120|NULL");
    check_error("SELECT factorial(34)", "the result of `factorial` needs more than 38 digits");
    check_error("SELECT factorial(i * 3) FROM t WHERE i > 0", "the result of `factorial` needs more than 38 digits");
    check_error("SELECT factorial(-1)", "a negative number has no factorial");
    check_error("SELECT factorial(i) FROM t", "a negative number has no factorial");
}

#[test]
fn rows_of_values() {
    let count = |condition: &str| run(&format!("SELECT count(*) FROM t WHERE {condition}")).unwrap();
    assert_eq!([count("(i, s) = (12, 8)"), count("(i, s) IN ((12, 8), (18, 27), (0, 0))"), count("(i, s) <> (12, 8)"), count("(i, s) NOT IN ((12, 8))")], ["1", "2", "4", "4"]);
    // The first two values that are different decide, so the others can be null.
    assert_eq!([count("(i, s) < (0, 0)"), count("(i, s) <= (0, 0)"), count("(i, s) > (0, -5)"), count("(i, s) >= (12, 8)")], ["1", "2", "3", "2"]);
    assert_eq!(run("SELECT (1, 'a') = (1, 'a'), (1, 2, 3) < (1, 2, 4), (1, NULL) = (1, 2), (1, NULL) = (2, 2), (2, NULL) > (1, 5)").unwrap(), "true true NULL false true");
    check_error("SELECT (1, 2) = (1, 2, 3)", "comparing a row of 2 values with one of 3");
}
