SELECT c.c_name, COUNT(*) AS n FROM customer c JOIN orders o ON o.o_custkey = c.c_custkey WHERE c.c_nationkey = 4 GROUP BY c.c_name ORDER BY n DESC, c.c_name LIMIT 5;
