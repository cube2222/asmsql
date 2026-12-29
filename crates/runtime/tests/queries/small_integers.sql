-- Expressions over a table with small integers, whose values are compared with DuckDB. The same goes for their types, unless there's another one at the end of the line.
--   s is a SMALLINT, b a TINYINT, u a UTINYINT, w a USMALLINT, and i a UINTEGER. n has the values of s as an INTEGER, g as a BIGINT, and d is a DATE.
--   l and li are lists of a SMALLINT and a UINTEGER, r is a struct with a SMALLINT, a text and a list of a TINYINT, and lr is a list of structs with a SMALLINT.
s
b
u
w
i
l
li
r
lr
s + s
s - s
s * s
s % s
s // s
s / s
-s
- - s
+s
abs(s)
~s
s & s
s | s
s >> 1::SMALLINT
xor(s, s)
b + b
b + s
s + n
s + g
s + 1 -- INTEGER
1 + s -- INTEGER
s * 2 -- INTEGER
s % 2 -- INTEGER
s | 1 -- INTEGER
s + 1.5 -- DECIMAL(12,1)
s + u -- INTEGER
u - u -- INTEGER
i - i -- BIGINT
i + 1 -- BIGINT
u & u -- INTEGER
s + d
d + s
d - s
s = 5
s = n
s IN (5, 6)
s IN (n, 6)
s BETWEEN 1 AND 6
s IS NULL
greatest(s, s)
greatest(s, b)
greatest(s, 1) -- INTEGER
least(s, u)
least(s, w)
least(i, s)
greatest(u, w)
coalesce(s, s)
coalesce(s, 0) -- INTEGER
coalesce(s, 0::SMALLINT)
coalesce(s, n)
nullif(s, 5)
nullif(s, 5::SMALLINT)
if(s > 0, s, b)
CASE WHEN s > 0 THEN s END
CASE WHEN s > 0 THEN s ELSE 1 END -- INTEGER
CASE WHEN s > 0 THEN s ELSE NULL END
CASE s WHEN 5 THEN u WHEN -3 THEN w END
CASE WHEN s > 0 THEN 'x' ELSE s::VARCHAR END
s::VARCHAR
s::DOUBLE
s::BOOLEAN
s::DECIMAL(10, 2)
s::TINYINT
s::BIGINT
TRY_CAST(s AS UTINYINT)
TRY_CAST(i AS SMALLINT)
TRY_CAST(i AS INTEGER)
TRY_CAST('70000' AS SMALLINT)
TRY_CAST('abc' AS SMALLINT)
TRY_CAST(s::VARCHAR AS TINYINT)
'12'::SMALLINT
12.6::SMALLINT
1e3::SMALLINT
true::SMALLINT
SMALLINT '5'
TINYINT '-5'
l[1]
l[1:2]
l[-1]
li[1]
li[1:1]
r.a
r.c
r.c[1]
lr[1].a
lr[1]
len(l)
length(l)
cardinality(l) -- BIGINT
[s, s]
[s, n]
[s, 1] -- INTEGER[]
[s, b]
[u, i]
ARRAY[s, NULL]
l || l
list_append(l, s)
list_append(l, 1)
list_append(l, 1::SMALLINT)
list_prepend(s, l)
list_concat(l, l)
list_concat(l, [1])
list_sort(l)
list_reverse_sort(l)
list_reverse(l)
list_unique(l) -- BIGINT
list_min(l)
list_max(l)
list_sum(l) -- BIGINT
list_avg(l)
list_first(l)
list_last(l)
list_any_value(l)
list_mode(list_append(l, 7::SMALLINT))
list_median(l)
list_count(l)
list_position(l, 7) -- BIGINT
list_contains(l, 7)
list_contains(l, 70000)
list_contains(l, s)
7 = ANY(l)
list_slice(l, 1, 2)
list_extract(l, 1)
list_sort(list_intersect(l, l))
list_has_any(l, l)
list_has_any(l, [7])
list_resize(l, 4)
list_resize(l, 4, 1::SMALLINT)
list_aggregate(l, 'min')
list_aggregate(l, 'count')
list_transform(l, lambda x: x)
list_transform(l, lambda x: x * x)
list_transform(l, lambda x: x + 1) -- INTEGER[]
list_filter(l, lambda x: x > 5)
list_reduce(l, lambda a, b: a + b) -- INTEGER
list_zip(l, l)
list_filter(l, lambda x: x IS DISTINCT FROM 7)
flatten([l, l])
list_sort(li)
list_min(li)
len(li)
list_count(li)
array_to_string(l, ',')
l::VARCHAR
l::INTEGER[]
l::BIGINT[]
l::TINYINT[]
[1, 2]::SMALLINT[]
['1', '2']::SMALLINT[]
'[1, 2]'::JSON::SMALLINT[]
'{"a": 5}'::JSON::STRUCT(a SMALLINT)
{'a': s, 'b': s + s}
{'a': 1}::STRUCT(a SMALLINT)
r::STRUCT(a INTEGER, b VARCHAR, c INTEGER[])
row(s, b)
struct_pack(x := s, y := u)
struct_insert(r, z := s)
struct_extract(r, 'a')
to_json(s)
to_json(l)
to_json(r)
l = l
l < l
l = [5, NULL, 7]
r = r
r < r
round(s) -- INTEGER
round(s, 0) -- INTEGER
round(s, -1) -- INTEGER
trunc(s) -- INTEGER
floor(s)
ceil(s)
sign(s) -- INTEGER
sqrt(abs(s))
power(s, 2)
s ^ 2
mod(s, s)
mod(s, 2) -- INTEGER
bit_count(s) -- INTEGER
bit_count(b) -- INTEGER
bit_count(u) -- INTEGER
bit_count(i) -- INTEGER
bin(s)
s || 'x'
concat(s, 'x')
repeat('x', abs(s))
left('abcdefgh', s)
substring('abcdefgh', 2, abs(s))
lpad('a', abs(s), 'b')
range(abs(s))
make_date(2024, abs(b) % 12::TINYINT + 1::TINYINT, 1)
to_days(s)
s * INTERVAL '1 day'
INTERVAL '1 day' * s
INTERVAL '10 days' / abs(s)
to_timestamp(s)
chr(abs(s) + 60)
min(s)
max(s)
sum(s) -- BIGINT
avg(s)
count(s)
count(DISTINCT s)
sum(i) -- BIGINT
min(i)
max(i)
min(u)
bit_and(s)
bit_or(s)
bit_xor(s)
bit_and(u)
first(s)
last(s)
any_value(s)
arg_max(s, n)
arg_min(n, s)
arg_max(b, s)
mode(s // 30::SMALLINT)
median(s)
quantile_disc(s, 0.5)
quantile_cont(s, 0.5)
percentile_disc(0.5) WITHIN GROUP (ORDER BY s)
quantile_disc(s, [0.1, 0.9])
stddev(s)
product(s)
string_agg(s, ',')
array_agg(s)
array_agg(s ORDER BY s DESC)
array_agg(DISTINCT s ORDER BY s)
min(s) FILTER (WHERE s > 0)
max(r)
array_agg(l)
array_agg(r)
approx_count_distinct(s) > 90
bool_or(s > 0)
corr(s, n)
lag(s) OVER (ORDER BY n)
lead(s, 1, 0::SMALLINT) OVER (ORDER BY n)
lead(s, 1, 0) OVER (ORDER BY n) -- INTEGER
first_value(s) OVER (ORDER BY n)
last_value(s) OVER (ORDER BY n)
nth_value(s, 2) OVER (ORDER BY n)
first_value(s IGNORE NULLS) OVER (ORDER BY n)
lag(s IGNORE NULLS) OVER (ORDER BY n)
min(s) OVER (ORDER BY n)
array_agg(s) OVER (ORDER BY n)
max(s) OVER ()
sum(s) OVER (ORDER BY n) -- BIGINT
row_number() OVER (ORDER BY s)
rank() OVER (PARTITION BY s ORDER BY b)
min(s) OVER (ORDER BY s RANGE BETWEEN 3 PRECEDING AND CURRENT ROW)
min(s) OVER (ORDER BY s RANGE BETWEEN 3::SMALLINT PRECEDING AND CURRENT ROW)
(SELECT s)
(SELECT max(s) FROM (VALUES (1)) z)
s IN (SELECT 5)
s IN (SELECT 5::SMALLINT)
s = ANY(SELECT 5)
EXISTS (SELECT 1 WHERE s = 5)
greatest(i, u)
least(i, u)
min(l)
CASE WHEN n > 0 THEN u ELSE i END
CASE WHEN n > 0 THEN u ELSE w END
CASE WHEN n > 0 THEN b ELSE u END
CASE WHEN n > 0 THEN s ELSE w END
CASE WHEN n > 0 THEN s ELSE i END
CASE WHEN n > 0 THEN s ELSE g END
