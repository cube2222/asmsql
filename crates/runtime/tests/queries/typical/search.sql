-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, title FROM articles WHERE lower(title || ' ' || body) LIKE '%clean%' ORDER BY id
-- id | title
-- 1 | How to clean a mug
-- 3 | Clean code, clean desk
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, title, (length(lower(body)) - length(replace(lower(body), 'clean', ''))) / length('clean') AS hits FROM articles ORDER BY hits DESC NULLS LAST, id
-- id | title | hits
-- 3 | Clean code, clean desk | 3.0
-- 1 | How to clean a mug | 1.0
-- 2 | Lamps for small desks | 0.0
-- 4 | Über Tee und Kaffee | 0.0
-- 5 | Untitled | NULL
;
-- As in PostgreSQL
SELECT id, body ILIKE '%tee%' AS in_body, title ~* '\mtee\M' AS as_word FROM articles ORDER BY id
-- id | in_body | as_word
-- 1 | false | false
-- 2 | false | false
-- 3 | false | false
-- 4 | true | true
-- 5 | NULL | false
;
-- As in PostgreSQL and DuckDB
SELECT word, count(DISTINCT id) AS documents, count(*) AS total FROM (SELECT id, regexp_split_to_table(lower(title || ' ' || body), '[^a-z]+') AS word FROM articles) w WHERE word <> '' AND length(word) > 3 GROUP BY word HAVING count(*) > 1 ORDER BY total DESC, word
-- word | documents | total
-- clean | 2 | 7
-- desk | 2 | 3
-- code | 1 | 2
-- kaffee | 1 | 2
-- lamps | 1 | 2
-- your | 1 | 2
;
-- As in PostgreSQL and DuckDB
WITH words AS (SELECT id, regexp_split_to_table(lower(title || ' ' || coalesce(body, '')), '\W+') AS word FROM articles),
tf AS (SELECT id, word, count(*) AS n FROM words WHERE word <> '' GROUP BY id, word), df AS (SELECT word, count(*) AS d FROM tf GROUP BY word)
SELECT tf.id, round(sum(n * ln(5.0 / d))::numeric, 3) AS score FROM tf JOIN df USING (word) WHERE word IN ('clean', 'desk', 'lamp') GROUP BY tf.id ORDER BY score DESC, tf.id
-- id | score
-- 3 | 6.414
-- 2 | 2.526
-- 1 | 1.833
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT a.id, b.id AS similar_to, count(*) AS shared FROM (SELECT id, unnest(string_to_array(topics, ',')) AS topic FROM articles) a JOIN (SELECT id, unnest(string_to_array(topics, ',')) AS topic FROM articles) b ON a.topic = b.topic AND a.id < b.id GROUP BY 1, 2 ORDER BY shared DESC, 1, 2
-- id | similar_to | shared
-- 1 | 3 | 1
-- 1 | 4 | 1
-- 2 | 3 | 1
;
-- As in PostgreSQL and DataFusion
SELECT id, title, topics, 'office' = ANY(string_to_array(topics, ',')) AS is_office FROM articles ORDER BY id
-- id | title | topics | is_office
-- 1 | How to clean a mug | cleaning,kitchen | false
-- 2 | Lamps for small desks | office | true
-- 3 | Clean code, clean desk | office,cleaning | true
-- 4 | Über Tee und Kaffee | kitchen | false
-- 5 | Untitled | NULL | NULL
;
-- As in PostgreSQL and DataFusion
SELECT id, left(body, 20) || '...' AS teaser, length(body) AS characters, octet_length(body) AS bytes, array_length(string_to_array(body, ' '), 1) AS words FROM articles WHERE body IS NOT NULL ORDER BY id
-- id | teaser | characters | bytes | words
-- 1 | A mug is easy to cle... | 75 | 75 | 16
-- 2 | The best lamp is one... | 63 | 63 | 13
-- 3 | Clean up your desk, ... | 55 | 55 | 11
-- 4 | Tee trinkt man aus e... | 44 | 44 | 8
;
-- As in PostgreSQL
SELECT id, substring(body FROM '[^.!?]*[.!?]') AS first_sentence FROM articles ORDER BY id
-- id | first_sentence
-- 1 | A mug is easy to clean.
-- 2 | The best lamp is one that fits.
-- 3 | Clean up your desk, and then clean up your code.
-- 4 | Tee trinkt man aus einer Tasse.
-- 5 | NULL
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, regexp_replace(lower(title), '[^a-z0-9]+', '-', 'g') AS slug FROM articles ORDER BY id
-- id | slug
-- 1 | how-to-clean-a-mug
-- 2 | lamps-for-small-desks
-- 3 | clean-code-clean-desk
-- 4 | -ber-tee-und-kaffee
-- 5 | untitled
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, regexp_replace(body, '(clean)', '<b>\1</b>', 'gi') AS marked FROM articles WHERE body ~* 'clean' ORDER BY id
-- id | marked
-- 1 | A mug is easy to <b>clean</b>. Use warm water, soap and a brush. Never use bleach!
-- 3 | <b>Clean</b> up your desk, and then <b>clean</b> up your code. <b>Clean</b>!
;
-- As in PostgreSQL and DataFusion
SELECT id, upper(title), initcap(title), reverse(title) FROM articles WHERE id IN (2, 4) ORDER BY id
-- id | upper(title) | initcap(title) | reverse(title)
-- 2 | LAMPS FOR SMALL DESKS | Lamps For Small Desks | sksed llams rof spmaL
-- 4 | ÜBER TEE UND KAFFEE | Über Tee Und Kaffee | eeffaK dnu eeT rebÜ
;
-- As in DuckDB and DataFusion
SELECT id, title, levenshtein(lower(title), 'lamp for small desk') AS distance FROM articles ORDER BY distance, id LIMIT 2
-- id | title | distance
-- 2 | Lamps for small desks | 2
-- 3 | Clean code, clean desk | 13
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, translate(lower(title), 'üöäß', 'uoas') AS plain FROM articles ORDER BY id
-- id | plain
-- 1 | how to clean a mug
-- 2 | lamps for small desks
-- 3 | clean code, clean desk
-- 4 | uber tee und kaffee
-- 5 | untitled
;
-- As in PostgreSQL
SELECT id, substring(body FROM '\$([0-9.]+[0-9])')::numeric AS price FROM articles WHERE body LIKE '%$%'
-- id | price
-- 2 | 49.900
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, position('mug' IN title) AS at, strpos(body, 'mug') AS first_in_body, starts_with(title, 'How') AS is_howto FROM articles ORDER BY id
-- id | at | first_in_body | is_howto
-- 1 | 16 | 3 | true
-- 2 | 0 | 0 | false
-- 3 | 0 | 0 | false
-- 4 | 0 | 0 | false
-- 5 | 0 | NULL | false
;
-- As in DuckDB
SELECT topic, count(*) AS n, min(published) AS first, array_agg(title ORDER BY published) AS titles FROM articles, unnest(string_to_array(topics, ',')) AS t(topic) GROUP BY topic ORDER BY n DESC, topic
-- topic | n | first | titles
-- cleaning | 2 | 2024-01-10 | [How to clean a mug, 'Clean code, clean desk']
-- kitchen | 2 | 2024-01-10 | [How to clean a mug, Über Tee und Kaffee]
-- office | 2 | 2024-02-01 | [Lamps for small desks, 'Clean code, clean desk']
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT author, count(*) AS n, string_agg(title, ' | ' ORDER BY published DESC) AS titles FROM articles GROUP BY author ORDER BY n DESC, author NULLS LAST
-- author | n | titles
-- Ann | 2 | Clean code, clean desk | How to clean a mug
-- Bob | 1 | Lamps for small desks
-- Cid | 1 | Über Tee und Kaffee
-- NULL | 1 | Untitled
;
-- As in PostgreSQL, DuckDB and DataFusion
SELECT id, title, ts, next FROM (SELECT id, title, published AS ts, lead(title) OVER (ORDER BY published) AS next FROM articles) t WHERE next LIKE '%Untitled%'
-- id | title | ts | next
-- 4 | Über Tee und Kaffee | 2024-03-01 | Untitled
;
-- As in PostgreSQL and DataFusion
SELECT regexp_count(body, '[A-Z]') AS capitals, regexp_count(body, '\w+') AS words, id FROM articles WHERE body IS NOT NULL ORDER BY id
-- capitals | words | id
-- 3 | 16 | 1
-- 2 | 14 | 2
-- 2 | 11 | 3
-- 3 | 8 | 4
;
-- As in PostgreSQL and DuckDB
SELECT id, array_to_string(ARRAY(SELECT w FROM unnest(string_to_array(title, ' ')) AS u(w) ORDER BY length(w) DESC, w LIMIT 2), ' ') AS longest FROM articles ORDER BY id
-- id | longest
-- 1 | clean How
-- 2 | Lamps desks
-- 3 | Clean clean
-- 4 | Kaffee Über
-- 5 | Untitled
