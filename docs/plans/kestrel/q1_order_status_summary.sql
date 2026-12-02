SELECT o_orderstatus, COUNT(*) AS order_count, SUM(o_totalprice) AS revenue FROM orders WHERE o_orderdate BETWEEN '1994-01-01' AND '1997-12-31' GROUP BY o_orderstatus ORDER BY o_orderstatus;
