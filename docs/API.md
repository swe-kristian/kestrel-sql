# SQL reference

## Types

| Type | Notes |
| --- | --- |
| INT | 64-bit signed integer |
| BIGINT | Alias for INT |
| TEXT | UTF-8 string, no length limit |
| VARCHAR(n) | UTF-8 string with a declared maximum |
| DOUBLE | IEEE 754 double |
| BOOL | TRUE or FALSE |

## DDL

```sql
CREATE TABLE [IF NOT EXISTS] name (
  column type [PRIMARY KEY] [NOT NULL],
  ...
);
CREATE INDEX [IF NOT EXISTS] index_name ON table (column [ASC|DESC], ...);
DROP TABLE [IF EXISTS] name;
```

Primary keys create a unique index. Secondary indexes are non-unique unless
the column is declared unique. The engine does not support foreign keys,
checks, or defaults in 1.0.0.

## DML

```sql
INSERT INTO table [(column, ...)] VALUES (expr, ...), (expr, ...);
UPDATE table SET column = expr [, column = expr] [WHERE condition];
DELETE FROM table [WHERE condition];
```

`INSERT` without a column list fills every column in declaration order. The
number of values must match the table's arity.

## SELECT

```sql
SELECT [DISTINCT] select_list
FROM table [alias]
  [JOIN table [alias] ON condition]
  [LEFT JOIN table [alias] ON condition]
[WHERE condition]
[GROUP BY expression, ...]
[HAVING condition]
[ORDER BY expression [ASC|DESC], ...]
[LIMIT n [OFFSET m]];
```

`select_list` is `*`, `table.*`, or a comma-separated list of expressions with
optional aliases. Expressions support:

- arithmetic `+ - * / %`;
- comparison `= <> != < <= > >=`;
- logic `AND OR NOT`;
- `IN (list)`, `NOT IN`, `BETWEEN a AND b`, `LIKE pattern`, `IS NULL`,
  `IS NOT NULL`;
- `CASE WHEN ... THEN ... ELSE ... END`;
- `ABS`, `LENGTH`, `UPPER`, `LOWER`, `COALESCE`;
- scalar subqueries `(SELECT ...)`.

Aggregates: `COUNT(*)`, `COUNT(expr)`, `SUM`, `AVG`, `MIN`, `MAX`. `AVG`
returns a DOUBLE for integer inputs.

Joins: inner and left. The `ON` condition must be an equality or a conjunction
of equalities for the hash join path; other conditions use a nested loop.

## Transactions

The engine supports snapshot isolation through the library API. The shell
autocommits each statement. `BEGIN`, `COMMIT`, and `ROLLBACK` are not exposed
as SQL statements in 1.0.0; use the `Session` API from Rust.

```rust
use kestrel_sql::{Database, Session};

let mut db = Database::open(Some("app.db"))?;
let mut session = Session::new();
session.begin()?;
db.execute(&mut session, "INSERT INTO t VALUES (1)")?;
session.commit()?;
```

## EXPLAIN

```sql
EXPLAIN SELECT ...;
EXPLAIN ANALYZE SELECT ...;
```

EXPLAIN prints the logical plan and the physical plan with estimated rows,
estimated cost, width, and, with ANALYZE, actual rows and time per node.

## Errors

| Error | Meaning |
| --- | --- |
| `syntax error at line L, column C` | The parser could not read the statement. |
| `unknown table 't'` | The table is not in the catalog. |
| `unknown column 'c'` | The column is not in the table or alias. |
| `ambiguous column 'c'` | The column exists in more than one table. |
| `type mismatch` | An operand has the wrong type. |
| `write-write conflict` | Another transaction committed a newer version. |
| `deadlock detected` | The wait-for graph found a cycle. |
| `page checksum mismatch` | A page failed its checksum. |
| `database is locked` | Another process has the database open. |

## Shell output modes

- `table`: aligned columns with a header and a row count.
- `lines`: one `column = value` pair per line.
- `csv`: comma-separated values with a header row.
