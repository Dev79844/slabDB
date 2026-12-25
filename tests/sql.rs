//! Behaviour of SQL statements through the public interface.

use slabdb::db::{Database, QueryResult};
use slabdb::storage::page::MAX_PAGE_SIZE;

struct Db {
    db: Database,
    dir: tempfile::TempDir,
}

fn open(dir: &tempfile::TempDir) -> Database {
    Database::open(dir.path().join("db"), 4 * MAX_PAGE_SIZE).unwrap()
}

fn db(setup: &str) -> Db {
    let dir = tempfile::tempdir().unwrap();
    let mut db = open(&dir);
    db.execute(setup).unwrap();
    Db { db, dir }
}

/// Rows as text, with `,` between values and a space between rows.
fn text(result: &QueryResult) -> String {
    let row = |r: &Vec<_>| r.iter().map(|d| format!("{d}")).collect::<Vec<_>>().join(",");
    result.rows.iter().map(row).collect::<Vec<_>>().join(" ")
}

impl Db {
    fn query(&mut self, sql: &str) -> String {
        text(&self.db.execute(sql).unwrap_or_else(|e| panic!("{sql}: {e}")))
    }

    fn error(&mut self, sql: &str) -> String {
        match self.db.execute(sql) {
            Ok(r) => panic!("{sql} must fail, but returned {}", text(&r)),
            Err(e) => e.to_string(),
        }
    }

    fn copy(&mut self, table: &str, content: &str, options: &str) -> Result<usize, String> {
        let path = self.dir.path().join("input.csv");
        std::fs::write(&path, content).unwrap();
        let sql = format!("COPY {table} FROM '{}' {options}", path.display());
        self.db.execute(&sql).map(|r| r.inserted).map_err(|e| e.to_string())
    }
}

fn one_row() -> Db {
    db("CREATE TABLE one (x BIGINT); INSERT INTO one VALUES (1)")
}

#[test]
fn expressions_follow_sql_rules() {
    let mut db = one_row();
    for (expr, expected) in [
        ("1 + 2 * 3 - 4", "3"),
        ("(1 + 2) * 3", "9"),
        ("10 - 3 - 2", "5"),
        ("-x + 3", "2"),
        ("7 / 2", "3"),
        ("7 / 2.0", "3.5"),
        ("date '2024-02-28' + 2", "2024-03-01"),
        ("date '2024-03-01' - date '2024-02-01'", "29"),
        ("true OR false AND false", "true"),
        ("NOT x = 2 AND x < 5", "true"),
        ("x BETWEEN 1 AND 1 AND x IN (3, 1)", "true"),
        ("x NOT BETWEEN 0 AND 5", "false"),
        ("x NOT IN (2, 3)", "true"),
        ("'it''s'", "it's"),
        // Three-valued logic.
        ("NULL = NULL", "NULL"),
        ("NULL AND false", "false"),
        ("false AND NULL", "false"),
        ("NULL AND true", "NULL"),
        ("true AND NULL", "NULL"),
        ("NULL OR true", "true"),
        ("NULL OR false", "NULL"),
        ("false OR NULL", "NULL"),
        ("NOT NULL", "NULL"),
        ("x + NULL IS NULL", "true"),
        ("x NOT IN (2, NULL)", "NULL"),
        ("x IS NOT NULL", "true"),
    ] {
        assert_eq!(db.query(&format!("SELECT {expr} FROM one")), expected, "{expr}");
    }
}

#[test]
fn null_never_passes_a_filter_or_an_equi_join() {
    let mut db = db("CREATE TABLE a (x BIGINT); INSERT INTO a VALUES (1), (NULL), (3);
                     CREATE TABLE b (y BIGINT); INSERT INTO b VALUES (NULL), (3), (3), (4)");
    assert_eq!(db.query("SELECT x FROM a WHERE x <> 1"), "3");
    assert_eq!(db.query("SELECT x FROM a WHERE NOT x = 1"), "3");
    assert_eq!(db.query("SELECT x FROM a WHERE x IS NULL"), "NULL");
    assert_eq!(db.query("SELECT x, y FROM a, b WHERE x = y"), "3,3 3,3");
}

#[test]
fn joins_combine_keys_residuals_and_types() {
    let mut db = db("CREATE TABLE a (k BIGINT, t TEXT);
                     INSERT INTO a VALUES (1, 'one'), (2, 'a string that is not inline'), (3, 'three');
                     CREATE TABLE b (k DOUBLE, v BIGINT);
                     INSERT INTO b VALUES (1.0, 10), (2.0, 20), (2.0, 21), (9.0, 90);
                     CREATE TABLE c (v BIGINT, name TEXT);
                     INSERT INTO c VALUES (10, 'x'), (21, 'y')");
    // BIGINT = DOUBLE.
    assert_eq!(
        db.query("SELECT a.t, v FROM a JOIN b ON a.k = b.k ORDER BY v"),
        "one,10 a string that is not inline,20 a string that is not inline,21"
    );
    // Three tables, and a condition that is not an equality.
    assert_eq!(
        db.query("SELECT a.k, name FROM a JOIN b ON a.k = b.k JOIN c ON b.v = c.v AND c.v > a.k * 10"),
        "2,y"
    );
    // No join key, and no column in use.
    assert_eq!(db.query("SELECT count(*) FROM a, b"), "12");
    assert_eq!(db.query("SELECT count(*) FROM a, b WHERE a.k < b.k"), "5");
    // A self join needs an alias.
    assert_eq!(db.query("SELECT x.k, y.k FROM a x, a AS y WHERE x.k = y.k + 2"), "3,1");
    assert_eq!(db.query("SELECT * FROM c, c d WHERE c.v = d.v AND d.name = 'y'"), "21,y,21,y");
}

#[test]
fn aggregates_skip_null_and_group_null() {
    let mut db = db("CREATE TABLE t (g TEXT, x BIGINT);
        INSERT INTO t VALUES ('a', 1), ('a', NULL), (NULL, 5), (NULL, 7), ('b', NULL)");
    assert_eq!(
        db.query("SELECT g, count(*), count(x), sum(x), avg(x), min(x), max(x)
                  FROM t GROUP BY g ORDER BY g"),
        "a,2,1,1,1,1,1 b,1,0,NULL,NULL,NULL,NULL NULL,2,2,12,6,5,7"
    );
    assert_eq!(db.query("SELECT min(g), max(g) FROM t"), "a,b");
}

#[test]
fn aggregates_of_no_rows() {
    let mut db = db("CREATE TABLE t (g BIGINT, x BIGINT)");
    assert_eq!(db.query("SELECT count(*), sum(x), min(x) FROM t"), "0,NULL,NULL");
    assert_eq!(db.query("SELECT g, count(*) FROM t GROUP BY g"), "");
    assert_eq!(db.query("SELECT * FROM t"), "");
}

#[test]
fn expressions_over_groups_and_aggregates() {
    let mut db = db("CREATE TABLE t (x BIGINT); INSERT INTO t VALUES (1), (2), (3), (4)");
    assert_eq!(
        db.query("SELECT x / 2 AS half, sum(x) * 10 + count(*) FROM t
                  GROUP BY x / 2 ORDER BY sum(x) DESC"),
        "1,52 2,41 0,11"
    );
    // A qualified and an unqualified name are the same column.
    assert_eq!(db.query("SELECT t.x FROM t GROUP BY x ORDER BY t.x LIMIT 1"), "1");
}

#[test]
fn sort_and_limit() {
    let mut db = db("CREATE TABLE t (x BIGINT, s TEXT);
        INSERT INTO t VALUES (2, 'b'), (NULL, 'n'), (1, 'z'), (2, 'a')");
    assert_eq!(db.query("SELECT x, s FROM t ORDER BY x, s"), "1,z 2,a 2,b NULL,n");
    assert_eq!(db.query("SELECT x, s FROM t ORDER BY x DESC, s"), "NULL,n 2,a 2,b 1,z");
    assert_eq!(db.query("SELECT s FROM t ORDER BY x, s LIMIT 2"), "z a");
    assert_eq!(db.query("SELECT -x AS y FROM t ORDER BY y LIMIT 1"), "-2");
    assert_eq!(db.query("SELECT s FROM t ORDER BY 1 DESC LIMIT 1"), "z");
    assert_eq!(db.query("SELECT s FROM t ORDER BY s LIMIT 0"), "");
    assert_eq!(db.db.execute("SELECT s FROM t LIMIT 3").unwrap().rows.len(), 3);
}

#[test]
fn many_blocks_with_parallel_workers() {
    let mut db = db("CREATE TABLE t (id BIGINT, bucket BIGINT, s TEXT)");
    let n = 300_000i64;
    let rows: String = (0..n)
        .map(|i| format!("{i},{},a string that is not inline {}\n", i % 50_000, i % 1000))
        .collect();
    assert_eq!(db.copy("t", &rows, ""), Ok(n as usize));

    assert_eq!(db.query("SELECT count(*), sum(id) FROM t"), format!("{n},{}", n * (n - 1) / 2));
    // Many groups, in every worker.
    let groups = db.db.execute("SELECT bucket, count(*), min(id) FROM t GROUP BY bucket").unwrap();
    assert_eq!(groups.rows.len(), 50_000);
    assert_eq!(
        db.query("SELECT bucket, count(*), min(id) FROM t GROUP BY bucket ORDER BY bucket DESC LIMIT 1"),
        "49999,6,49999"
    );
    // Top-k over more rows than one worker keeps.
    assert_eq!(db.query("SELECT id FROM t ORDER BY id DESC LIMIT 3"), "299999 299998 299997");
    assert_eq!(
        db.query("SELECT count(*) FROM t a, t b WHERE a.id = b.id AND a.s = b.s"),
        n.to_string()
    );
    // An error in a worker stops the query and leaves the database usable.
    assert!(db.error("SELECT 1 / (id - 200000) FROM t").contains("zero"));
    assert_eq!(db.query("SELECT count(*) FROM t"), n.to_string());
}

#[test]
fn scans_skip_blocks_that_cannot_match() {
    let mut db = db("CREATE TABLE t (id BIGINT, d DOUBLE, s TEXT, n BIGINT)");
    let rows: String =
        (0..200_000).map(|i| format!("{i},{},key-{i:06},\n", i as f64 - 1e5)).collect();
    db.copy("t", &rows, "").unwrap();
    db.db.checkpoint().unwrap();

    for (filter, matches) in [
        ("id = 150000", 1),
        ("id < 100", 100),
        ("199990 <= id", 10),
        ("d < -99990.0", 10),
        ("s >= 'key-199990'", 10),
        ("id = 5 AND s = 'key-000005'", 1),
        ("n = 1", 0),
        ("id > 200000", 0),
    ] {
        let sql = format!("SELECT count(*) FROM t WHERE {filter}");
        let result = db.db.execute(&sql).unwrap();
        assert_eq!(text(&result), matches.to_string(), "{filter}");
        assert!(result.stats.blocks_pruned > 0, "{filter}: {:?}", result.stats);
    }
    // Pruning also works with the statistics that a restart reads from disk.
    let Db { db, dir } = db;
    drop(db);
    let result = open(&dir).execute("SELECT count(*) FROM t WHERE id = 150000").unwrap();
    assert_eq!(text(&result), "1");
    assert_eq!(result.stats.blocks_scanned, 1);
}

#[test]
fn data_survives_restarts() {
    let Db { db, dir } = db("CREATE TABLE empty (x BIGINT);
        CREATE TABLE t (i BIGINT, f DOUBLE, b BOOL, d DATE, s TEXT);
        INSERT INTO t VALUES (1, 2, true, date '2024-02-29', 'a string that is not inline')");
    drop(db);
    let mut db = open(&dir);
    db.execute("INSERT INTO t VALUES (NULL, NULL, NULL, NULL, NULL)").unwrap();
    drop(db);
    let mut db = Db { db: open(&dir), dir };
    assert_eq!(
        db.query("SELECT * FROM t ORDER BY i"),
        "1,2,true,2024-02-29,a string that is not inline NULL,NULL,NULL,NULL,NULL"
    );
    assert_eq!(db.query("SELECT count(*) FROM empty"), "0");
}

#[test]
fn copy_reads_quotes_nulls_and_headers() {
    let mut db = db("CREATE TABLE t (a BIGINT, b TEXT)");
    let csv = "a,b\n1,\"x, \"\"y\"\"\"\n,\"\"\r\n3,\n";
    assert_eq!(db.copy("t", csv, "HEADER"), Ok(3));
    assert_eq!(db.query("SELECT a, b, b IS NULL FROM t"), "1,x, \"y\",false NULL,,false 3,NULL,true");
}

#[test]
fn a_failed_load_adds_no_rows() {
    let mut db = db("CREATE TABLE t (a BIGINT, b TEXT); INSERT INTO t VALUES (7, 'kept')");
    // Enough rows to seal blocks before the error.
    let mut csv: String = (0..150_000).map(|i| format!("{i},text\n")).collect();
    csv.push_str("oops,text\n");
    let error = db.copy("t", &csv, "").unwrap_err();
    assert!(error.contains("line 150001") && error.contains("oops"), "{error}");
    assert!(db.copy("t", "1\n", "").is_err());
    assert!(db.copy("t", "1,\"open\n", "").is_err());
    assert!(db.error("INSERT INTO t VALUES (1, 'x'), (2)").contains("2 columns"));
    assert_eq!(db.query("SELECT * FROM t"), "7,kept");
    // The table still accepts rows.
    assert_eq!(db.copy("t", "8,new\n", ""), Ok(1));
    assert_eq!(db.query("SELECT * FROM t"), "7,kept 8,new");
}

#[test]
fn a_row_that_is_larger_than_a_block_is_rejected() {
    let mut db = db("CREATE TABLE t (s TEXT)");
    let (fits, too_large) = ("x".repeat(MAX_PAGE_SIZE - 1000), "x".repeat(MAX_PAGE_SIZE));
    assert_eq!(db.copy("t", &format!("{fits}\nsmall\n{fits}\n"), ""), Ok(3));
    assert!(db.copy("t", &too_large, "").unwrap_err().contains("larger"));
    assert_eq!(db.query("SELECT count(*) FROM t"), "3");
}

#[test]
fn wrong_statements_are_rejected() {
    let mut db = db("CREATE TABLE t (x BIGINT, s TEXT, d DATE);
        INSERT INTO t VALUES (9223372036854775807, 's', date '2024-01-01')");
    for (sql, reason) in [
        ("SELECT y FROM t", "\"y\" does not exist"),
        ("SELECT u.x FROM t", "\"u.x\" does not exist"),
        ("SELECT x FROM nope", "\"nope\" does not exist"),
        ("SELECT x FROM t, t", "more than once"),
        ("SELECT x FROM t a, t b", "ambiguous"),
        ("SELECT x FROM t WHERE x", "BOOL"),
        ("SELECT x FROM t WHERE x = s", "compare"),
        ("SELECT x + s FROM t", "calculate"),
        ("SELECT d * 2 FROM t", "calculate"),
        ("SELECT sum(s) FROM t", "number"),
        ("SELECT x, count(*) FROM t", "GROUP BY"),
        ("SELECT x FROM t WHERE count(*) > 1", "aggregate"),
        ("SELECT sum(sum(x)) FROM t", "aggregate"),
        ("SELECT x FROM t ORDER BY 2", "position"),
        ("SELECT x + 1 FROM t", "out of range"),
        ("SELECT x / 0 FROM t", "zero"),
        ("SELECT x FROM t LEFT JOIN t u ON true", "expected"),
        ("SELECT DISTINCT x FROM t", "expected"),
        ("SELECT 1e5 FROM t", "number"),
        ("SELECT 'open FROM t", "closing"),
        ("SELECT date '2023-02-29' FROM t", "invalid date"),
        ("INSERT INTO t VALUES ('a', 's', NULL)", "expected BIGINT"),
        ("CREATE TABLE t (x BIGINT)", "exists already"),
        ("CREATE TABLE u (x BIGINT, x TEXT)", "not unique"),
        ("DROP TABLE t", "expected a statement"),
        ("COPY t FROM '/does/not/exist'", "cannot open"),
    ] {
        let error = db.error(sql);
        assert!(error.contains(reason), "{sql}: {error}");
    }
    assert_eq!(db.query("SELECT count(*) FROM t"), "1");
}
