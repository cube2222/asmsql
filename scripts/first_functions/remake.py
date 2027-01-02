#!/usr/bin/env python3
"""Finds out which functions of `asmsql` queries need, and writes them to `list.txt`: `scripts/first_functions/remake.py <program> [--check]`

If the program isn't in memory yet, the system reads each part of it once it's needed. A query needs 2 to 3 MB of its 36 MB, but these would be all over it. So `scripts/lld-cc.sh` puts the functions
in the list at the start of the program, in the order in which the queries below call them for the first time. Sorting them by how many queries need them is worse: what only a few need is then all
over them.

The queries are what people do with any data, over tables of a shop that are made here. None of them comes from a benchmark, and none should: then these would only say how fast their own queries start.

The program comes from `cargo build --release`. Only Linux can do this, but the list is the same everywhere. It's fine if it's a bit old: a function that isn't in it is only further away. After a day
with very many changes, 6% of them were missing. `--check` only says how many that are now.

The list has a number for each function, which `stable_names.awk` makes of its name. The names themselves would take 800 KB."""
import os, subprocess, sys, tempfile

here = os.path.dirname(os.path.abspath(__file__))
if len(sys.argv) < 2:
    sys.exit(__doc__)
program = os.path.abspath(sys.argv[1])

# Enough rows for several row groups and threads.
TABLES = """
COPY (SELECT i AS id, 'Customer ' || i AS name, ['Berlin', 'Warsaw', 'Paris', 'Madrid', 'Oslo'][i * 7 % 5 + 1] AS city, CASE WHEN i % 10 = 0 THEN NULL ELSE 'user' || i || '@example.com' END AS email,
    DATE '2020-01-01' + (i * 13 % 1500)::INTEGER AS joined FROM generate_series(1, 50000) AS s(i)) TO 'customers.parquet';
COPY (SELECT i AS id, 'Product ' || i AS name, ['books', 'games', 'garden', 'kitchen', 'music', 'sports'][i % 6 + 1] AS category, (i * 37 % 20000 / 100)::DECIMAL(10, 2) AS price
    FROM generate_series(1, 2000) AS s(i)) TO 'products.parquet';
CREATE TEMP TABLE all_orders AS SELECT i AS id, i * 7919 % 50000 + 1 AS customer_id, i * 104729 % 2000 + 1 AS product_id, TIMESTAMP '2024-01-01' + INTERVAL '1 second' * (i * 50) AS ordered_at, i * 31 % 9 + 1 AS quantity,
    (i * 7907 % 50000 / 100)::DECIMAL(15, 2) AS amount, i // 12 % 40 + 1 AS store_id, ['new', 'paid', 'sent', 'returned'][i * 17 % 4 + 1] AS status, 'order ' || i * 48271 % 2147483647 || CASE WHEN i % 50 = 0 THEN ' is urgent' ELSE ' is fine' END AS note,
    CASE WHEN i % 4 = 1 THEN i % 30 END AS discount FROM generate_series(1, 1000000) AS s(i);
COPY (SELECT * FROM all_orders WHERE ordered_at < '2025-01-01') TO 'orders_2024.parquet' (COMPRESSION snappy);
COPY (SELECT * FROM all_orders WHERE ordered_at >= '2025-01-01') TO 'orders_2025.parquet' (COMPRESSION snappy);
COPY (SELECT i AS id, 'Store ' || i AS name, ['north', 'south', 'east', 'west'][i % 4 + 1] AS region FROM generate_series(1, 40) AS s(i)) TO 'stores.parquet';
COPY (SELECT i AS id, i * 6133 % 50000 + 1 AS customer_id, TIMESTAMP '2024-06-01' + INTERVAL '1 second' * i AS at, ['view', 'search', 'click', 'buy'][i * 11 % 4 + 1] AS kind,
    'https://shop.example.com/' || ['books', 'games', 'music'][i % 3 + 1] || '/' || i % 5000 || '?ref=mail' AS url, i * 97 % 3000 / 10.0 AS seconds FROM generate_series(1, 200000) AS s(i)) TO 'events.json';
COPY (SELECT * FROM 'events.json' WHERE id <= 100000) TO 'events_1.csv';
COPY (SELECT * FROM 'events.json' WHERE id > 100000) TO 'events_2.csv';
COPY (SELECT * FROM 'events.json') TO 'events.csv.gz';
"""

# Simple and common ones come first. Some read files right away, and others have views for them.
ORDERS, PRODUCTS, CUSTOMERS, STORES = [f"CREATE VIEW {name} AS SELECT * FROM 'FOLDER/{files}.parquet';" for name, files in [("orders", "orders_*"), ("products", "products"), ("customers", "customers"), ("stores", "stores")]]
QUERIES = [
    "SELECT 1",
    "SELECT * FROM 'orders_2025.parquet' LIMIT 10",
    """SELECT count(*), sum(amount), avg(quantity), min(ordered_at), max(ordered_at) FROM 'orders_*.parquet'
        WHERE status = 'paid' AND ordered_at >= '2024-03-01'""",
    f"{ORDERS} SELECT status, count(*) AS orders, sum(amount * quantity) AS total, avg(discount) FROM orders GROUP BY status ORDER BY total DESC",
    f"""{ORDERS} SELECT customer_id, count(*) AS orders, max(amount), min(store_id) FROM orders WHERE amount > 20 AND store_id <> 5 GROUP BY customer_id
        ORDER BY orders DESC, customer_id LIMIT 20""",
    f"{ORDERS} SELECT * FROM orders WHERE note LIKE '%urgent%' ORDER BY ordered_at DESC LIMIT 20",
    f"""{ORDERS} {PRODUCTS} {CUSTOMERS} {STORES}
        SELECT date_trunc('month', o.ordered_at) AS month, p.category, count(DISTINCT o.customer_id) AS customers, sum(o.amount * o.quantity)
        FROM orders AS o JOIN products AS p ON o.product_id = p.id JOIN customers AS c ON o.customer_id = c.id JOIN stores AS s ON o.store_id = s.id
        WHERE c.city IN ('Berlin', 'Paris') AND s.region = 'north' GROUP BY month, p.category ORDER BY month, customers DESC""",
    f"""{ORDERS} {CUSTOMERS}
        SELECT c.name, c.city, count(o.id) AS orders, coalesce(sum(o.amount), 0) AS total
        FROM customers AS c LEFT JOIN orders AS o ON o.customer_id = c.id AND o.status <> 'returned'
        GROUP BY c.name, c.city HAVING count(o.id) < 30 ORDER BY total DESC LIMIT 10""",
    f"""{ORDERS} {CUSTOMERS}
        WITH spent AS (SELECT customer_id, sum(amount) AS total FROM orders GROUP BY customer_id)
        SELECT CASE WHEN total > 6000 THEN 'large' WHEN total > 3000 THEN 'medium' ELSE 'small' END AS size, count(*), avg(total)
        FROM spent WHERE customer_id IN (SELECT id FROM customers WHERE email IS NOT NULL AND joined < DATE '2023-01-01')
        GROUP BY size ORDER BY size""",
    f"""{ORDERS}
        WITH firsts AS (SELECT customer_id, min(ordered_at) AS ordered_at FROM orders GROUP BY customer_id)
        SELECT extract(year FROM o.ordered_at) AS year, count(*), sum(o.amount * (1 - coalesce(o.discount, 0) / 100.0)) AS paid
        FROM orders AS o JOIN firsts AS f ON o.customer_id = f.customer_id AND o.ordered_at = f.ordered_at
        WHERE o.amount > (SELECT avg(amount) FROM orders) GROUP BY year ORDER BY year""",
    """SELECT * FROM (
            SELECT customer_id, ordered_at, amount, row_number() OVER (PARTITION BY customer_id ORDER BY ordered_at DESC) AS place,
                sum(amount) OVER (PARTITION BY customer_id ORDER BY ordered_at) AS so_far
            FROM 'orders_*.parquet' WHERE customer_id BETWEEN 100 AND 5000)
        WHERE place <= 3 ORDER BY customer_id, place LIMIT 50""",
    "SELECT kind, count(*), round(avg(seconds), 1) AS seconds FROM 'events_*.csv' GROUP BY kind ORDER BY kind",
    """SELECT split_part(url, '/', 4) AS section, regexp_extract(url, 'ref=([a-z]+)', 1) AS ref, count(*) AS views, count(DISTINCT customer_id)
        FROM 'events.json' WHERE kind = 'view' GROUP BY section, ref ORDER BY views DESC""",
    f"""{CUSTOMERS} CREATE VIEW events AS SELECT * FROM 'events.csv.gz';
        SELECT upper(name), length(city) FROM customers AS c
        WHERE NOT EXISTS (SELECT 1 FROM events AS e WHERE e.customer_id = c.id AND e.kind = 'buy') AND lower(name) LIKE 'customer 1%'
        ORDER BY name LIMIT 20""",
    "COPY (SELECT *, extract(year FROM ordered_at) AS year FROM 'orders_*.parquet' WHERE status = 'sent') TO 'sent.parquet'",
]


def output(*command, **options):
    return subprocess.run(command, check=True, capture_output=True, text=True, **options).stdout


functions = [line.split() for line in output("nm", "-S", "--defined-only", program).splitlines()]
functions = {int(at, 16): (int(size, 16), name) for at, size, kind, name in (line for line in functions if len(line) == 4) if kind in "tTwW"}
names = output("awk", "-f", f"{here}/stable_names.awk", input="".join(f"{name}\n" for _, name in functions.values()))
numbers = dict(zip(functions, (line.split()[0] for line in names.splitlines())))
first = {}
with tempfile.TemporaryDirectory() as folder:
    subprocess.run(["cc", "-O1", "-shared", "-fPIC", "-o", f"{folder}/called.so", f"{here}/called.c"], check=True)
    with open(f"{folder}/functions", "w") as file:
        file.writelines(f"{at:x}\n" for at in functions)
    output(program, "--no-init", TABLES, cwd=folder)
    traced = {**os.environ, "FUNCTIONS": f"{folder}/functions", "CALLED": f"{folder}/called", "LD_PRELOAD": f"{folder}/called.so"}
    for sql in QUERIES:
        output(program, "--no-init", sql.replace("FOLDER", folder), cwd=folder, env=traced)
        for line in open(f"{folder}/called"):
            first.setdefault(numbers[int(line, 16)], len(first))

size = sum(size for at, (size, _) in functions.items() if numbers[at] in first) / 1e6
before = set(open(f"{here}/list.txt").read().split()) if os.path.exists(f"{here}/list.txt") else set()
print(f"The queries need {len(first)} functions with {size:.1f} MB. {len(set(first) - before)} of these aren't in the list yet.")
if "--check" not in sys.argv:
    with open(f"{here}/list.txt", "w") as file:
        file.writelines(f"{number}\n" for number in first)
