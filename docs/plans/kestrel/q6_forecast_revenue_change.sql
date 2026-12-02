SELECT SUM(l.l_extendedprice * (1 - l.l_discount)) AS revenue FROM lineitem l WHERE l.l_shipdate BETWEEN '1994-01-01' AND '1994-12-31' AND l.l_discount BETWEEN 0.02 AND 0.06 AND l.l_quantity < 30;
