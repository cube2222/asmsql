SELECT l_returnflag, l_linestatus, sum(l_quantity), sum(l_extendedprice) AS price, sum(l_extendedprice * (1 - l_discount)), sum(l_extendedprice * 100 * (1 - l_discount) * (1 + l_tax)) AS charge, avg(l_quantity), avg(l_extendedprice * 100 * (1 - l_discount) * (1 + l_tax)), count(*) FROM lineitem WHERE l_shipdate <= DATE '1998-09-02' GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus
;
SELECT sum(l_extendedprice * 1000 * l_discount * l_tax * l_quantity) FROM lineitem
;
SELECT l_shipmode, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS charge FROM lineitem GROUP BY l_shipmode ORDER BY charge DESC LIMIT 3
;
SELECT o_custkey, sum(o_totalprice * 100 * o_totalprice) AS total FROM orders GROUP BY o_custkey ORDER BY total DESC, o_custkey LIMIT 20
;
SELECT ps_partkey, sum(ps_supplycost * ps_availqty) AS value FROM partsupp JOIN supplier ON ps_suppkey = s_suppkey GROUP BY ps_partkey HAVING sum(ps_supplycost * ps_availqty) > (SELECT sum(ps_supplycost * ps_availqty) * 0.0000100000 FROM partsupp) ORDER BY value DESC LIMIT 20
;
SELECT sum(ps_supplycost * ps_availqty) * 0.0001000000, sum(ps_supplycost * ps_availqty) * 0.00000001 + 5 FROM partsupp
;
SELECT 100.00 * sum(CASE WHEN p_type LIKE 'PROMO%' THEN l_extendedprice * (1 - l_discount) ELSE 0 END) / sum(l_extendedprice * (1 - l_discount)) AS promo_revenue FROM lineitem JOIN part ON l_partkey = p_partkey
;
SELECT flag, max(charge), min(charge), count(charge) FROM (SELECT l_returnflag AS flag, l_shipmode, sum(l_extendedprice * 1000 * (1 - l_discount) * (1 + l_tax)) AS charge FROM lineitem GROUP BY l_returnflag, l_shipmode) GROUP BY flag ORDER BY flag
