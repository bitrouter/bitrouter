//! Permanent claims for caller-addressed execution identities.
use bitrouter_ai::tenancy::identity::{ExecutionId, InstallationId, PrincipalId, TenantId};
use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectionTrait, DbErr, QueryResult,
    sea_query::{Alias, Condition, Expr, OnConflict, Query, SimpleExpr},
};

use super::identity::Fingerprint;

use crate::db::migration::named_executions::TABLE;

const KEY: [&str; 4] = ["installation_id", "tenant_id", "principal_id", "caller_id"];

/// The installation and stable owner are resolved from the authenticated credential.
pub(super) struct Key<'a> {
    pub(super) installation: &'a InstallationId,
    pub(super) tenant: &'a TenantId,
    pub(super) principal: &'a PrincipalId,
    pub(super) id: &'a str,
}

#[derive(Debug, PartialEq, Eq)]
pub(in crate::tenancy) enum Claim {
    /// A frozen original request, with its existing tenant execution.
    Admitted {
        fingerprint: Fingerprint,
        execution: ExecutionId,
        accepted_at: DateTime<Utc>,
        first_output_at: Option<DateTime<Utc>>,
    },
    /// A durable prohibition on first submission.
    Fenced { fenced_at: DateTime<Utc> },
    /// A permanent reservation after the record's other facts were retired.
    Retired,
}

impl Key<'_> {
    fn values(&self) -> [&str; 4] {
        [
            self.installation.as_str(),
            self.tenant.as_str(),
            self.principal.as_str(),
            self.id,
        ]
    }

    fn condition(&self) -> Condition {
        KEY.into_iter()
            .zip(self.values())
            .fold(Condition::all(), |condition, (column, value)| {
                condition.add(Expr::col(Alias::new(column)).eq(value))
            })
    }
}

pub(super) async fn get(db: &impl ConnectionTrait, key: &Key<'_>) -> Result<Option<Claim>, DbErr> {
    let query = Query::select()
        .from(Alias::new(TABLE))
        .columns(
            [
                "state",
                "fingerprint",
                "internal_id",
                "observed_at",
                "first_output_at",
            ]
            .map(Alias::new),
        )
        .cond_where(key.condition())
        .to_owned();
    db.query_one(db.get_database_backend().build(&query))
        .await?
        .map(decode)
        .transpose()
}

/// Atomically acquire a fresh ID. A pre-existing admission, fence or tombstone
/// remains untouched. The caller must do this before any possible upstream send.
pub(super) async fn insert(
    db: &impl ConnectionTrait,
    key: &Key<'_>,
    value: &Claim,
) -> Result<bool, DbErr> {
    let (state, fingerprint, execution, at) = match value {
        Claim::Admitted {
            fingerprint,
            execution,
            accepted_at,
            ..
        } => (
            0,
            Some(hex::encode(fingerprint)),
            Some(execution.as_str()),
            Some(*accepted_at),
        ),
        Claim::Fenced { fenced_at } => (1, None, None, Some(*fenced_at)),
        Claim::Retired => (2, None, None, None),
    };
    let values = key
        .values()
        .map(|v| SimpleExpr::Value(v.into()))
        .into_iter()
        .chain([
            state.into(),
            fingerprint.into(),
            execution.into(),
            at.map(|at| at.to_rfc3339()).into(),
        ]);
    let statement = Query::insert()
        .into_table(Alias::new(TABLE))
        .columns(
            KEY.into_iter()
                .chain(["state", "fingerprint", "internal_id", "observed_at"])
                .map(Alias::new),
        )
        .values(values)
        .map_err(|error| DbErr::Custom(error.to_string()))?
        .on_conflict(
            OnConflict::columns(KEY.map(Alias::new))
                .do_nothing()
                .to_owned(),
        )
        .to_owned();
    Ok(db
        .execute(db.get_database_backend().build(&statement))
        .await?
        .rows_affected()
        == 1)
}

pub(super) async fn observe_output(
    db: &impl ConnectionTrait,
    key: &Key<'_>,
    execution: &ExecutionId,
    observed: DateTime<Utc>,
) -> Result<bool, DbErr> {
    let update = Query::update()
        .table(Alias::new(TABLE))
        .value(Alias::new("first_output_at"), observed.to_rfc3339())
        .cond_where(key.condition())
        .and_where(Expr::col(Alias::new("internal_id")).eq(execution.as_str()))
        .and_where(Expr::col(Alias::new("first_output_at")).is_null())
        .to_owned();
    Ok(db
        .execute(db.get_database_backend().build(&update))
        .await?
        .rows_affected()
        == 1)
}

fn decode(row: QueryResult) -> Result<Claim, DbErr> {
    let invalid = || DbErr::Custom("invalid named execution claim".into());
    let time = |value: &str| {
        DateTime::parse_from_rfc3339(value)
            .map(|value| value.with_timezone(&Utc))
            .map_err(|_| invalid())
    };
    let fingerprint: Option<String> = row.try_get("", "fingerprint")?;
    let execution: Option<String> = row.try_get("", "internal_id")?;
    let at: Option<String> = row.try_get("", "observed_at")?;
    let first: Option<String> = row.try_get("", "first_output_at")?;
    match (row.try_get::<i32>("", "state")?, fingerprint, execution, at) {
        (0, Some(fingerprint), Some(execution), Some(at)) => {
            let mut hash = [0; 32];
            hex::decode_to_slice(fingerprint, &mut hash).map_err(|_| invalid())?;
            Ok(Claim::Admitted {
                fingerprint: hash,
                execution: execution.try_into().map_err(|_| invalid())?,
                accepted_at: time(&at)?,
                first_output_at: first.as_deref().map(time).transpose()?,
            })
        }
        (1, None, None, Some(at)) if first.is_none() => Ok(Claim::Fenced {
            fenced_at: time(&at)?,
        }),
        (2, None, None, None) if first.is_none() => Ok(Claim::Retired),
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use sea_orm::{DatabaseBackend, Statement};

    #[tokio::test]
    async fn admission_and_fence_compete_in_a_case_sensitive_owner_namespace() -> Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        let installation = InstallationId::try_from("installation")?;
        let tenant = TenantId::try_from("tenant")?;
        let principal = PrincipalId::try_from("principal")?;
        let other = PrincipalId::try_from("other")?;
        let key = Key {
            installation: &installation,
            tenant: &tenant,
            principal: &principal,
            id: "Example",
        };
        let at = Utc::now();
        let admitted = Claim::Admitted {
            fingerprint: [42; 32],
            execution: ExecutionId::try_from("internal")?,
            accepted_at: at,
            first_output_at: None,
        };
        let fenced = Claim::Fenced { fenced_at: at };
        let (inserted, fence_won) =
            tokio::join!(insert(&db, &key, &admitted), insert(&db, &key, &fenced));
        let inserted = inserted?;
        let fence_won = fence_won?;
        assert_ne!(inserted, fence_won);
        assert_eq!(
            get(&db, &key).await?,
            Some(if inserted { admitted } else { fenced })
        );
        let sibling = Key {
            principal: &other,
            ..key
        };
        let different_case = Key {
            id: "example",
            ..key
        };
        assert!(insert(&db, &sibling, &Claim::Retired).await?);
        assert_eq!(get(&db, &sibling).await?, Some(Claim::Retired));
        assert!(!insert(&db, &sibling, &Claim::Fenced { fenced_at: at }).await?);
        assert_eq!(get(&db, &different_case).await?, None);
        Ok(())
    }

    #[tokio::test]
    async fn upgrades_capacity_database_and_never_amends_a_broken_current_catalog() -> Result<()> {
        use crate::db::store_format::{self, State};

        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        let backend = DatabaseBackend::Sqlite;
        db.execute_unprepared("DROP TABLE tenancy_named_executions")
            .await?;
        assert!(store_format::inspect(&db).await.is_err());

        db.execute(Statement::from_sql_and_values(
            backend,
            "UPDATE seaql_migrations SET version = ?",
            [store_format::PRE_EXECUTIONS_SQLITE.into()],
        ))
        .await?;
        assert_eq!(store_format::inspect(&db).await?, State::PreExecutions);
        crate::db::run_migrations(&db).await?;
        assert_eq!(store_format::inspect(&db).await?, State::Current);
        crate::db::run_migrations(&db).await?;
        assert_eq!(store_format::inspect(&db).await?, State::Current);
        Ok(())
    }
}

#[cfg(all(test, feature = "db-postgres"))]
#[tokio::test]
#[ignore = "requires a dedicated local PostgreSQL administrative connection"]
async fn postgres_upgrade_and_concurrent_claims_use_the_same_catalog() -> anyhow::Result<()> {
    use crate::db::{migration::server_fixture::OwnedServer, store_format};
    use sea_orm::{DatabaseBackend, Statement};

    let backend = DatabaseBackend::Postgres;
    let fixture = OwnedServer::new(backend, "BITROUTER_TEST_MIGRATION_DATABASE_URL").await?;
    let db = &fixture.database;
    let result = async {
        crate::db::run_migrations(db).await?;
        db.execute_unprepared("DROP TABLE tenancy_named_executions")
            .await?;
        let old_marker = store_format::pre_executions_marker(backend)
            .ok_or_else(|| anyhow::anyhow!("missing previous marker"))?;
        db.execute(Statement::from_sql_and_values(
            backend,
            "UPDATE seaql_migrations SET version = $1",
            [old_marker.into()],
        ))
        .await?;
        crate::db::run_migrations(db).await?;
        assert_eq!(
            store_format::inspect(db).await?,
            store_format::State::Current
        );
        let installation = InstallationId::try_from("installation")?;
        let tenant = TenantId::try_from("tenant")?;
        let principal = PrincipalId::try_from("principal")?;
        let key = Key {
            installation: &installation,
            tenant: &tenant,
            principal: &principal,
            id: "one",
        };
        let at = Utc::now();
        let admitted = Claim::Admitted {
            fingerprint: [42; 32],
            execution: ExecutionId::try_from("internal")?,
            accepted_at: at,
            first_output_at: None,
        };
        let fenced = Claim::Fenced { fenced_at: at };
        let (inserted, fence_won) =
            tokio::join!(insert(db, &key, &admitted), insert(db, &key, &fenced));
        let inserted = inserted?;
        assert_ne!(inserted, fence_won?);
        assert_eq!(
            get(db, &key).await?,
            Some(if inserted { admitted } else { fenced })
        );
        Ok::<(), anyhow::Error>(())
    }
    .await;
    fixture.finish(result).await
}
