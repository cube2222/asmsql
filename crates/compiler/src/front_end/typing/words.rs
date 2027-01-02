//! The words that the tab key completes.

/// In capital letters. `current_date` and the like are here as well, because they have no brackets.
pub const KEYWORDS: &[&str] = &[
    "ALL", "ANALYZE", "AND", "ANTI", "ANY", "AS", "ASC", "ASOF", "AT", "ATTACH", "BETWEEN", "BIGINT", "BLOB", "BOOLEAN", "BY", "CASE", "CAST", "COLUMNS", "COPY", "CREATE", "CROSS", "CUBE", "CURRENT",
    "CURRENT_DATE", "CURRENT_TIME", "CURRENT_TIMESTAMP", "DATE", "DECIMAL", "DESC", "DESCRIBE", "DETACH", "DISTINCT", "DOUBLE", "DROP", "ELSE", "END", "ESCAPE", "EXCEPT", "EXCLUDE", "EXISTS", "EXPLAIN",
    "FALSE", "FILTER", "FIRST", "FLOAT", "FOLLOWING", "FOR", "FROM", "FULL", "GROUP", "GROUPING", "GROUPS", "HAVING", "IGNORE", "ILIKE", "IN", "INNER", "INTEGER", "INTERSECT", "INTERVAL", "IS", "JOIN",
    "JSON", "LAST", "LATERAL", "LEFT", "LIKE", "LIMIT", "MATERIALIZED", "NATURAL", "NOT", "NULL", "NULLS", "OFFSET", "ON", "OR", "ORDER", "ORDINALITY", "OUTER", "OVER", "PARTITION", "PIVOT",
    "PRECEDING", "QUALIFY", "RANGE", "RECURSIVE", "REPLACE", "RESPECT", "RIGHT", "ROLLUP", "ROW", "ROWS", "SELECT", "SEMI", "SETS", "SHOW", "SIMILAR", "SMALLINT", "SUMMARIZE", "TABLE", "TABLES",
    "TABLESAMPLE", "TEMP", "THEN", "TIES", "TIME", "TIMESTAMP", "TIMESTAMPTZ", "TO", "TRUE", "TRY_CAST", "UNBOUNDED", "UNION", "UNPIVOT", "USING", "UUID", "VALUES", "VARCHAR", "VIEW", "WHEN", "WHERE",
    "WINDOW", "WITH", "WITHIN", "ZONE",
];

/// Those that `FROM` takes, besides the ones of file formats.
pub const TABLE_FUNCTIONS: &[&str] = &["generate_series", "json_array_elements", "json_each", "jsonb_to_recordset", "range", "unnest"];

/// In the order of the alphabet. `runtime/tests/queries/words.rs` looks for missing ones.
pub const FUNCTIONS: &[&str] = &[
    "abs", "acos", "acosh", "add_months", "age", "any_value", "apply", "approx_count_distinct", "approx_distinct", "approx_median", "approx_percentile", "approx_percentile_cont",
    "approx_quantile", "approx_top_k", "arbitrary", "arg_max", "arg_min", "argmax", "argmin", "array_agg", "array_aggregate", "array_any_value", "array_append", "array_apply", "array_avg",
    "array_cat", "array_concat", "array_contains", "array_cosine_distance", "array_cosine_similarity", "array_count", "array_distance", "array_distinct", "array_dot_product", "array_element",
    "array_except", "array_extract", "array_filter", "array_first", "array_grade_up", "array_has", "array_has_all", "array_has_any", "array_indexof", "array_inner_product", "array_intersect",
    "array_last", "array_length", "array_max", "array_median", "array_min", "array_mode", "array_negative_dot_product", "array_negative_inner_product", "array_pop_back", "array_pop_front",
    "array_position", "array_positions", "array_prepend", "array_product", "array_push_back", "array_reduce", "array_remove", "array_replace", "array_resize", "array_reverse",
    "array_reverse_sort", "array_size", "array_slice", "array_sort", "array_stddev", "array_stddev_pop", "array_stddev_samp", "array_string_agg", "array_sum", "array_to_json", "array_to_string",
    "array_transform", "array_union", "array_unique", "array_var_pop", "array_var_samp", "array_variance", "array_where", "array_zip", "ascii", "asin", "asinh", "atan", "atan2", "atanh", "avg",
    "base64", "bin", "bit_and", "bit_count", "bit_length", "bit_or", "bit_xor", "bool_and", "bool_or", "booland_agg", "boolor_agg", "btrim", "cardinality", "cbrt", "ceil", "ceiling", "century",
    "char", "char_length", "character_length", "charindex", "chr", "coalesce", "concat", "concat_ws", "contains", "corr", "cos", "cosh", "cosine_distance", "cot", "count", "count_if", "countif",
    "covar_pop", "covar_samp", "cume_dist", "curdate", "date", "date_add", "date_bin", "date_diff", "date_format", "date_from_parts", "date_part", "date_sub", "date_trunc", "dateadd",
    "datediff", "datefromparts", "datepart", "datesub", "datetrunc", "day", "dayname", "dayofmonth", "dayofweek", "dayofyear", "decade", "decode", "degrees", "dense_rank", "div0", "element_at",
    "encode", "ends_with", "endswith", "entropy", "eomonth", "epoch", "epoch_ms", "epoch_ns", "epoch_us", "every", "exp", "extract", "factorial", "favg", "filter", "first", "first_value",
    "floor", "format", "format_date", "from_unixtime", "fsum", "gcd", "gen_random_uuid", "generate_series", "generate_uuid", "geomean", "geometric_mean", "get_json_object", "getdate", "glob",
    "greatest", "group_concat", "hash", "hex", "histogram", "hour", "if", "ifnull", "iif", "initcap", "inner_product", "instr", "isfinite", "isinf", "isnan", "isnotnull", "isnull", "isodow",
    "isoyear", "json_agg", "json_array", "json_array_elements", "json_array_elements_text", "json_array_length", "json_build_array", "json_build_object", "json_contains", "json_exists",
    "json_extract", "json_extract_path", "json_extract_path_text", "json_extract_scalar", "json_extract_string", "json_group_array", "json_group_object", "json_insert", "json_keys",
    "json_merge_patch", "json_object", "json_object_agg", "json_object_keys", "json_path_exists", "json_path_query", "json_path_query_array", "json_path_query_first", "json_pretty",
    "json_query", "json_quote", "json_remove", "json_replace", "json_set", "json_strip_nulls", "json_type", "json_typeof", "json_valid", "json_value", "jsonb_agg", "jsonb_array_elements",
    "jsonb_array_elements_text", "jsonb_array_length", "jsonb_build_array", "jsonb_build_object", "jsonb_extract_path", "jsonb_extract_path_text", "jsonb_object_agg", "jsonb_object_keys",
    "jsonb_path_exists", "jsonb_path_query", "jsonb_path_query_array", "jsonb_path_query_first", "jsonb_pretty", "jsonb_strip_nulls", "jsonb_typeof", "kurtosis", "kurtosis_pop", "lag", "last",
    "last_day", "last_value", "lcase", "lcm", "lead", "least", "left", "len", "length", "levenshtein", "list", "list_aggregate", "list_any_value", "list_append", "list_apply", "list_avg",
    "list_cat", "list_concat", "list_contains", "list_cosine_distance", "list_cosine_similarity", "list_count", "list_distance", "list_distinct", "list_dot_product", "list_element",
    "list_extract", "list_filter", "list_first", "list_grade_up", "list_has", "list_has_all", "list_has_any", "list_indexof", "list_inner_product", "list_intersect", "list_last", "list_length",
    "list_max", "list_median", "list_min", "list_mode", "list_negative_dot_product", "list_negative_inner_product", "list_pop_back", "list_pop_front", "list_position", "list_prepend",
    "list_product", "list_reduce", "list_resize", "list_reverse", "list_reverse_sort", "list_slice", "list_sort", "list_stddev", "list_stddev_pop", "list_stddev_samp", "list_string_agg",
    "list_sum", "list_transform", "list_unique", "list_var_pop", "list_var_samp", "list_variance", "list_where", "list_zip", "listagg", "ln", "locate", "log", "log10", "log2", "logical_and",
    "logical_or", "lower", "lpad", "ltrim", "make_date", "make_interval", "make_time", "make_timestamp", "make_timestamp_ns", "make_timestamptz", "map", "map_concat", "map_contains",
    "map_entries", "map_extract", "map_extract_value", "map_keys", "map_values", "max", "max_by", "md5", "median", "microsecond", "mid", "millennium", "millisecond", "min", "min_by", "minute",
    "mod", "mode", "month", "monthname", "named_struct", "newid", "now", "nth_value", "ntile", "nullif", "nullifzero", "nvl", "nvl2", "octet_length", "overlay", "parse_json", "percent_rank",
    "percentile", "percentile_approx", "percentile_cont", "percentile_disc", "pi", "position", "pow", "power", "prefix", "printf", "product", "quantile", "quantile_cont", "quantile_disc",
    "quarter", "radians", "rand", "random", "range", "rank", "reduce", "regexp_contains", "regexp_count", "regexp_extract", "regexp_extract_all", "regexp_like", "regexp_match", "regexp_matches",
    "regexp_replace", "regexp_split", "regexp_split_to_array", "regexp_split_to_table", "regexp_substr", "regr_avgx", "regr_avgy", "regr_count", "regr_intercept", "regr_r2", "regr_slope",
    "regr_sxx", "regr_sxy", "regr_syy", "repeat", "replace", "replicate", "reverse", "right", "round", "row_number", "row_to_json", "rpad", "rtrim", "safe_divide", "second", "sha1", "sha224",
    "sha256", "sha384", "sha512", "sign", "sin", "sinh", "skewness", "space", "split", "split_part", "sqrt", "square", "starts_with", "startswith", "stddev", "stddev_pop", "stddev_samp",
    "stdev", "stdevp", "str_split", "str_split_regex", "strftime", "string_agg", "string_split", "string_split_regex", "string_to_array", "string_to_table", "strip_accents", "strlen", "strpos",
    "strptime", "struct_concat", "struct_keys", "struct_pack", "struct_update", "struct_values", "substr", "substring", "suffix", "sum", "tan", "tanh", "time_bucket", "timestampadd", "timezone",
    "timezone_hour", "timezone_minute", "to_base64", "to_bin", "to_binary", "to_char", "to_date", "to_days", "to_hex", "to_hours", "to_json", "to_json_string", "to_jsonb", "to_microseconds",
    "to_milliseconds", "to_minutes", "to_months", "to_seconds", "to_timestamp", "to_varchar", "to_years", "today", "transform", "translate", "trim", "trunc", "truncate", "try", "try_divide",
    "try_strptime", "typeof", "ucase", "unix_timestamp", "unnest", "upper", "uuid", "uuid_generate_v4", "uuid_string", "uuidv4", "var", "var_pop", "var_samp", "variance", "varp", "version",
    "week", "weekday", "weekofyear", "xor", "year", "zeroifnull",
];
