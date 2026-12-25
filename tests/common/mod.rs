//! TPC-H-shaped data and queries, shared by the tests and the benchmark.
//! The data is small and random, but it is the same for each run.

use std::io::Write;
use std::path::Path;

use slabdb::db::Database;

/// TPC-H Q1, Q3 and Q6. Two changes from the specification: `date - interval`
/// is a date literal, and `0.06 - 0.01` and `0.06 + 0.01` are written as 0.05
/// and 0.07, because SlabDB has DOUBLE but no DECIMAL, and in binary
/// floating point 0.06 + 0.01 is less than 0.07.
pub const Q1: &str = "
    SELECT l_returnflag, l_linestatus, sum(l_quantity) AS sum_qty,
           sum(l_extendedprice) AS sum_base_price,
           sum(l_extendedprice * (1 - l_discount)) AS sum_disc_price,
           sum(l_extendedprice * (1 - l_discount) * (1 + l_tax)) AS sum_charge,
           avg(l_quantity) AS avg_qty, avg(l_extendedprice) AS avg_price,
           avg(l_discount) AS avg_disc, count(*) AS count_order
    FROM lineitem WHERE l_shipdate <= date '1998-09-02'
    GROUP BY l_returnflag, l_linestatus ORDER BY l_returnflag, l_linestatus";

pub const Q3: &str = "
    SELECT l_orderkey, sum(l_extendedprice * (1 - l_discount)) AS revenue,
           o_orderdate, o_shippriority
    FROM customer, orders, lineitem
    WHERE c_mktsegment = 'BUILDING' AND c_custkey = o_custkey AND l_orderkey = o_orderkey
      AND o_orderdate < date '1995-03-15' AND l_shipdate > date '1995-03-15'
    GROUP BY l_orderkey, o_orderdate, o_shippriority
    ORDER BY revenue DESC, o_orderdate LIMIT 10";

pub const Q6: &str = "
    SELECT sum(l_extendedprice * l_discount) AS revenue FROM lineitem
    WHERE l_shipdate >= date '1994-01-01' AND l_shipdate < date '1995-01-01'
      AND l_discount BETWEEN 0.05 AND 0.07 AND l_quantity < 24";

pub const SCHEMA: &str = "
    CREATE TABLE customer (c_custkey BIGINT, c_name TEXT, c_mktsegment TEXT);
    CREATE TABLE orders (o_orderkey BIGINT, o_custkey BIGINT, o_orderdate DATE,
        o_shippriority BIGINT);
    CREATE TABLE lineitem (l_orderkey BIGINT, l_quantity DOUBLE, l_extendedprice DOUBLE,
        l_discount DOUBLE, l_tax DOUBLE, l_returnflag TEXT, l_linestatus TEXT,
        l_shipdate DATE, l_comment TEXT);";

/// SplitMix64.
pub struct Rng(pub u64);

impl Rng {
    pub fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }
}

pub struct Order {
    pub building: bool,
    pub date: String,
    pub priority: i64,
}

pub struct Line {
    /// Index of the order; the order key is one more.
    pub order: usize,
    pub quantity: f64,
    pub price: f64,
    pub discount: f64,
    pub tax: f64,
    pub flag: &'static str,
    pub status: &'static str,
    pub shipped: String,
}

pub struct Data {
    pub orders: Vec<Order>,
    pub lines: Vec<Line>,
}

fn date(rng: &mut Rng) -> String {
    format!("{}-{:02}-{:02}", 1992 + rng.below(7), 1 + rng.below(12), 1 + rng.below(28))
}

/// Creates the tables and loads them with `COPY`.
pub fn load(db: &mut Database, dir: &Path, orders: usize) -> Data {
    let mut rng = Rng(42);
    let file = |name: &str| {
        let path = dir.join(name);
        (std::io::BufWriter::new(std::fs::File::create(&path).unwrap()), path)
    };
    let (mut c_file, c_path) = file("customer.tbl");
    let (mut o_file, o_path) = file("orders.tbl");
    let (mut l_file, l_path) = file("lineitem.tbl");

    let segments = ["BUILDING", "AUTOMOBILE", "MACHINERY", "HOUSEHOLD", "FURNITURE"];
    let customers: Vec<bool> = (0..orders / 10 + 1)
        .map(|key| {
            let segment = segments[rng.below(5) as usize];
            writeln!(c_file, "{key}|Customer#{key:09}|{segment}|").unwrap();
            segment == "BUILDING"
        })
        .collect();

    let mut data = Data { orders: Vec::new(), lines: Vec::new() };
    for order in 0..orders {
        let customer = rng.below(customers.len() as u64) as usize;
        let o = Order {
            building: customers[customer],
            date: date(&mut rng),
            priority: rng.below(3) as i64,
        };
        writeln!(o_file, "{}|{customer}|{}|{}|", order + 1, o.date, o.priority).unwrap();
        data.orders.push(o);
        for _ in 0..1 + rng.below(7) {
            let l = Line {
                order,
                quantity: (1 + rng.below(50)) as f64,
                price: rng.below(10_000_000) as f64 / 100.0,
                discount: rng.below(11) as f64 / 100.0,
                tax: rng.below(9) as f64 / 100.0,
                flag: ["A", "N", "R"][rng.below(3) as usize],
                status: ["F", "O"][rng.below(2) as usize],
                shipped: date(&mut rng),
            };
            writeln!(
                l_file,
                "{}|{}|{}|{}|{}|{}|{}|{}|a comment that is too long to be inline {}|",
                order + 1, l.quantity, l.price, l.discount, l.tax, l.flag, l.status, l.shipped,
                rng.below(1000),
            )
            .unwrap();
            data.lines.push(l);
        }
    }
    for f in [&mut c_file, &mut o_file, &mut l_file] {
        f.flush().unwrap();
    }

    db.execute(SCHEMA).unwrap();
    for (table, path) in [("customer", c_path), ("orders", o_path), ("lineitem", l_path)] {
        db.execute(&format!("COPY {table} FROM '{}' DELIMITER '|'", path.display())).unwrap();
    }
    data
}
