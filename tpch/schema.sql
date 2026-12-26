CREATE TABLE region (r_regionkey BIGINT, r_name TEXT, r_comment TEXT);
CREATE TABLE nation (n_nationkey BIGINT, n_name TEXT, n_regionkey BIGINT, n_comment TEXT);
CREATE TABLE supplier (s_suppkey BIGINT, s_name TEXT, s_address TEXT, s_nationkey BIGINT,
    s_phone TEXT, s_acctbal DOUBLE, s_comment TEXT);
CREATE TABLE part (p_partkey BIGINT, p_name TEXT, p_mfgr TEXT, p_brand TEXT, p_type TEXT,
    p_size BIGINT, p_container TEXT, p_retailprice DOUBLE, p_comment TEXT);
CREATE TABLE partsupp (ps_partkey BIGINT, ps_suppkey BIGINT, ps_availqty BIGINT,
    ps_supplycost DOUBLE, ps_comment TEXT);
CREATE TABLE customer (c_custkey BIGINT, c_name TEXT, c_address TEXT, c_nationkey BIGINT,
    c_phone TEXT, c_acctbal DOUBLE, c_mktsegment TEXT, c_comment TEXT);
CREATE TABLE orders (o_orderkey BIGINT, o_custkey BIGINT, o_orderstatus TEXT,
    o_totalprice DOUBLE, o_orderdate DATE, o_orderpriority TEXT, o_clerk TEXT,
    o_shippriority BIGINT, o_comment TEXT);
CREATE TABLE lineitem (l_orderkey BIGINT, l_partkey BIGINT, l_suppkey BIGINT,
    l_linenumber BIGINT, l_quantity DOUBLE, l_extendedprice DOUBLE, l_discount DOUBLE,
    l_tax DOUBLE, l_returnflag TEXT, l_linestatus TEXT, l_shipdate DATE, l_commitdate DATE,
    l_receiptdate DATE, l_shipinstruct TEXT, l_shipmode TEXT, l_comment TEXT);
