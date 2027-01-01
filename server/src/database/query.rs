// CONSTRAINT: Portable subset of SQL parameters and result types used by the server.
use anyhow::{Context, Result, ensure};
use rusqlite::types::{Assign, FromSql, ToSql};
use sqlx_core::{decode::Decode, query::query, row::Row as _, types::Type};
use sqlx_postgres::{PgArguments, PgRow, Postgres};

use super::{Connection, postgres};

#[derive(Clone, Copy)]
pub(crate) enum Row<'a> {
    Sqlite(&'a rusqlite::Row<'a>),
    Postgres(&'a PgRow),
}

impl Row<'_> {
    pub(crate) fn get<T>(&self, index: usize) -> Result<T>
    where
        T: FromSql + Type<Postgres> + for<'r> Decode<'r, Postgres>,
    {
        match self {
            Self::Sqlite(row) => Ok(row.get(index)?),
            Self::Postgres(row) => Ok(row.try_get(index)?),
        }
    }
}

pub(crate) enum Parameter<'a> {
    Text(&'a str),
    Integer(i64),
    Bytes(&'a [u8]),
}
impl<'a> From<&'a str> for Parameter<'a> {
    fn from(value: &'a str) -> Self {
        Self::Text(value)
    }
}
impl<'a> From<&'a String> for Parameter<'a> {
    fn from(value: &'a String) -> Self {
        Self::Text(value)
    }
}
impl<'a> From<&'a [u8]> for Parameter<'a> {
    fn from(value: &'a [u8]) -> Self {
        Self::Bytes(value)
    }
}
impl From<&i64> for Parameter<'_> {
    fn from(value: &i64) -> Self {
        Self::Integer(*value)
    }
}
impl<'a> From<&&'a str> for Parameter<'a> {
    fn from(value: &&'a str) -> Self {
        Self::Text(value)
    }
}
impl<'a> From<&&'a [u8]> for Parameter<'a> {
    fn from(value: &&'a [u8]) -> Self {
        Self::Bytes(value)
    }
}
impl<'a> From<&&'a String> for Parameter<'a> {
    fn from(value: &&'a String) -> Self {
        Self::Text(value)
    }
}
macro_rules! params {
    ($($value:expr),* $(,)?) => {
        &[$($crate::database::query::Parameter::from(&$value)),*]
    }
}
pub(crate) use params;

impl ToSql for Parameter<'_> {
    fn to_sql(&self, assign: Assign<'_>) -> rusqlite::Result<()> {
        match self {
            Self::Text(value) => value.to_sql(assign),
            Self::Integer(value) => value.to_sql(assign),
            Self::Bytes(value) => value.to_sql(assign),
        }
    }
}

fn bound_query<'a>(
    statement: &'static str,
    arguments: &[Parameter<'a>],
) -> sqlx_core::query::Query<'a, Postgres, PgArguments> {
    let mut query = query(statement);
    for argument in arguments {
        query = match argument {
            Parameter::Text(value) => query.bind(*value),
            Parameter::Integer(value) => query.bind(*value),
            Parameter::Bytes(value) => query.bind(*value),
        };
    }
    query
}

impl Connection<'_> {
    pub(crate) fn execute(&self, sql: &'static str, parameters: &[Parameter<'_>]) -> Result<usize> {
        match self {
            Self::Sqlite(connection) => {
                Ok(connection.execute(sql, rusqlite::params_from_iter(parameters))?)
            }
            Self::Postgres(transaction, _) => {
                let mut connection = transaction.borrow_mut();
                let changed =
                    postgres::wait(bound_query(sql, parameters).execute(&mut **connection))?;
                Ok(usize::try_from(changed.rows_affected())?)
            }
        }
    }

    pub(crate) fn query_all<T>(
        &self,
        sql: &'static str,
        parameters: &[Parameter<'_>],
        decode: impl Fn(Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        match self {
            Self::Sqlite(connection) => {
                let mut statement = connection.prepare(sql)?;
                let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
                let mut results = Vec::new();
                while let Some(row) = rows.next()? {
                    results.push(decode(Row::Sqlite(row))?);
                }
                Ok(results)
            }
            Self::Postgres(transaction, _) => {
                let mut connection = transaction.borrow_mut();
                let rows =
                    postgres::wait(bound_query(sql, parameters).fetch_all(&mut **connection))?;
                rows.iter().map(|row| decode(Row::Postgres(row))).collect()
            }
        }
    }

    pub(crate) fn query_optional<T>(
        &self,
        sql: &'static str,
        parameters: &[Parameter<'_>],
        decode: impl Fn(Row<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        let mut rows = self.query_all(sql, parameters, decode)?;
        ensure!(rows.len() <= 1, "Expected at most one database record");
        Ok(rows.pop())
    }

    pub(crate) fn query_row<T>(
        &self,
        sql: &'static str,
        parameters: &[Parameter<'_>],
        decode: impl Fn(Row<'_>) -> Result<T>,
    ) -> Result<T> {
        self.query_optional(sql, parameters, decode)?
            .context("Missing database record")
    }
}
