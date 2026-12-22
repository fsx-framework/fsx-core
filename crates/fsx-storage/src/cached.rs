// SPDX-License-Identifier: GPL-3.0-only
//! One-shot statements that stay prepared.
//!
//! `Connection::execute` and `query_row` parse and plan their SQL on every
//! call, which costs more than most of this store's statements take to
//! run. These keep the prepared statement in the connection's cache, as
//! `prepare_cached` does. Use them for everything the running core
//! executes; one-off operator and startup work need not.

use rusqlite::{Connection, Params, Row};

pub(crate) trait Cached {
    fn execute_cached<P: Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize>;

    fn query_row_cached<T, P: Params, F: FnOnce(&Row<'_>) -> rusqlite::Result<T>>(
        &self,
        sql: &str,
        params: P,
        read: F,
    ) -> rusqlite::Result<T>;
}

impl Cached for Connection {
    fn execute_cached<P: Params>(&self, sql: &str, params: P) -> rusqlite::Result<usize> {
        self.prepare_cached(sql)?.execute(params)
    }

    fn query_row_cached<T, P: Params, F: FnOnce(&Row<'_>) -> rusqlite::Result<T>>(
        &self,
        sql: &str,
        params: P,
        read: F,
    ) -> rusqlite::Result<T> {
        self.prepare_cached(sql)?.query_row(params, read)
    }
}
