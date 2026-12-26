//! Permanent claims for caller-addressed execution identities.
use bitrouter_ai::{
    executions::{Attempt, Protocol},
    tenancy::identity::{
        ExecutionId, InstallationId, InstanceId, PrincipalId, RevisionId, TenantId,
    },
};
use chrono::{DateTime, Utc};
use sea_orm::{
    ConnectionTrait, DbErr, QueryResult,
    sea_query::{Alias, Condition, Expr, OnConflict, Query, SimpleExpr},
};

use super::identity::Fingerprint;

use crate::db::migration::named_executions::TABLE;
use crate::tenancy::receipts::owner::{Identity, NamedLifecycle};

const KEY: [&str; 4] = ["installation_id", "tenant_id", "principal_id", "caller_id"];
const MAX_POSSIBLE_ATTEMPTS_BYTES: usize = 256 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
enum StoredVersion {
    #[serde(rename = "executions/1.0.0-beta.4")]
    Beta4,
    #[serde(rename = "executions/1.0.0-beta.5")]
    Beta5,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Possible<T> {
    spec_version: StoredVersion,
    input_protocol: Protocol,
    attempts: T,
}

fn encode_possible(input: Option<Protocol>, facts: &[Attempt]) -> Result<String, DbErr> {
    match input {
        Some(protocol) => serde_json::to_string(&Possible {
            spec_version: StoredVersion::Beta5,
            input_protocol: protocol,
            attempts: facts,
        }),
        None => serde_json::to_string(facts),
    }
    .map_err(|error| DbErr::Custom(error.to_string()))
}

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
        terminal_at: Option<DateTime<Utc>>,
        admitted_instance: InstanceId,
        configuration_revision: RevisionId,
        uncertainty_observed_at: Option<DateTime<Utc>>,
        possible_attempts: Vec<Attempt>,
        input_protocol: Option<Protocol>,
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
                "terminal_at",
                "admitted_instance",
                "configuration_revision",
                "uncertainty_observed_at",
                "possible_attempts",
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
    let (state, fingerprint, execution, at, instance, revision) = match value {
        Claim::Admitted {
            fingerprint,
            execution,
            accepted_at,
            admitted_instance,
            configuration_revision,
            ..
        } => (
            0,
            Some(hex::encode(fingerprint)),
            Some(execution.as_str()),
            Some(*accepted_at),
            Some(admitted_instance.as_str()),
            Some(configuration_revision.as_str()),
        ),
        Claim::Fenced { fenced_at } => (1, None, None, Some(*fenced_at), None, None),
        Claim::Retired => (2, None, None, None, None, None),
    };
    let possible = if let Claim::Admitted {
        input_protocol: Some(input),
        possible_attempts,
        ..
    } = value
    {
        Some(encode_possible(Some(*input), possible_attempts)?)
    } else {
        None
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
            instance.into(),
            revision.into(),
            possible.into(),
        ]);
    let statement = Query::insert()
        .into_table(Alias::new(TABLE))
        .columns(
            KEY.into_iter()
                .chain([
                    "state",
                    "fingerprint",
                    "internal_id",
                    "observed_at",
                    "admitted_instance",
                    "configuration_revision",
                    "possible_attempts",
                ])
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

pub(in crate::tenancy) async fn record_lifecycle(
    db: &impl ConnectionTrait,
    identity: &Identity,
    lifecycle: &NamedLifecycle,
) -> anyhow::Result<()> {
    let key = Key {
        installation: &identity.installation,
        tenant: &identity.tenant,
        principal: &identity.principal,
        id: identity.correlation.as_str(),
    };
    let binding = || {
        key.condition()
            .add(Expr::col(Alias::new("internal_id")).eq(identity.execution.as_str()))
    };
    let backend = db.get_database_backend();
    let query = Query::select()
        .from(Alias::new(TABLE))
        .column(Alias::new("observed_at"))
        .cond_where(binding())
        .to_owned();
    let first = lifecycle.first_output_at.get().copied();
    let Some(row) = db.query_one(backend.build(&query)).await? else {
        // The underlying execution may finish without winning admission.
        anyhow::ensure!(first.is_none(), "named output without an admission");
        return Ok(());
    };
    let accepted: String = row.try_get("", "observed_at")?;
    let accepted = DateTime::parse_from_rfc3339(&accepted)?.with_timezone(&Utc);
    let first = first.map(|at| at.max(accepted));
    let terminal = lifecycle
        .terminal_at
        .get()
        .copied()
        .ok_or_else(|| anyhow::anyhow!("named terminal observation missing"))?
        .max(first.unwrap_or(accepted))
        .to_rfc3339();
    let update = Query::update()
        .table(Alias::new(TABLE))
        .value(
            Alias::new("first_output_at"),
            first.map(|at| at.to_rfc3339()),
        )
        .value(Alias::new("terminal_at"), terminal.clone())
        .cond_where(binding())
        .cond_where(
            Condition::any()
                .add(Expr::col(Alias::new("terminal_at")).is_null())
                .add(Expr::col(Alias::new("terminal_at")).eq(terminal)),
        )
        .to_owned();
    anyhow::ensure!(
        db.execute(backend.build(&update)).await?.rows_affected() == 1,
        "original named lifecycle missing or changed"
    );
    Ok(())
}

/// Reserve receipt revision one for the recorded uncertainty when the original
/// serving instance is gone. Later receipt evidence remains independently readable.
pub(super) async fn record_uncertainty(
    db: &impl ConnectionTrait,
    key: &Key<'_>,
    execution: &ExecutionId,
    current: &InstanceId,
) -> Result<bool, DbErr> {
    let update = Query::update()
        .table(Alias::new(TABLE))
        .value(
            Alias::new("uncertainty_observed_at"),
            Utc::now().to_rfc3339(),
        )
        .cond_where(key.condition())
        .and_where(Expr::col(Alias::new("internal_id")).eq(execution.as_str()))
        .and_where(Expr::col(Alias::new("admitted_instance")).ne(current.as_str()))
        .and_where(Expr::col(Alias::new("uncertainty_observed_at")).is_null())
        .to_owned();
    Ok(db
        .execute(db.get_database_backend().build(&update))
        .await?
        .rows_affected()
        == 1)
}

pub(super) async fn record_possible_attempts(
    db: &impl ConnectionTrait,
    key: &Key<'_>,
    execution: &ExecutionId,
    facts: &[Attempt],
    input: Option<Protocol>,
) -> Result<bool, DbErr> {
    let body = encode_possible(input, facts)?;
    if body.len() > MAX_POSSIBLE_ATTEMPTS_BYTES {
        return Err(DbErr::Custom(
            "named execution attempts exceed bound".into(),
        ));
    }
    let update = Query::update()
        .table(Alias::new(TABLE))
        .value(Alias::new("possible_attempts"), body)
        .cond_where(key.condition())
        .and_where(Expr::col(Alias::new("internal_id")).eq(execution.as_str()))
        .and_where(Expr::col(Alias::new("uncertainty_observed_at")).is_null())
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
    let terminal: Option<String> = row.try_get("", "terminal_at")?;
    let instance: Option<String> = row.try_get("", "admitted_instance")?;
    let revision: Option<String> = row.try_get("", "configuration_revision")?;
    let uncertain: Option<String> = row.try_get("", "uncertainty_observed_at")?;
    let attempts: Option<String> = row.try_get("", "possible_attempts")?;
    match (
        row.try_get::<i32>("", "state")?,
        fingerprint,
        execution,
        at,
        instance,
        revision,
    ) {
        (0, Some(fingerprint), Some(execution), Some(at), Some(instance), Some(revision)) => {
            let mut hash = [0; 32];
            hex::decode_to_slice(fingerprint, &mut hash).map_err(|_| invalid())?;
            let (input_protocol, possible_attempts) = attempts
                .as_deref()
                .map(|json| {
                    if json.len() > MAX_POSSIBLE_ATTEMPTS_BYTES {
                        return Err(invalid());
                    }
                    if json.starts_with('{') {
                        let facts: Possible<Vec<Attempt>> =
                            serde_json::from_str(json).map_err(|_| invalid())?;
                        Ok((Some(facts.input_protocol), facts.attempts))
                    } else {
                        // The beta.3 record stores only the array of attempts.
                        serde_json::from_str(json)
                            .map(|facts| (None, facts))
                            .map_err(|_| invalid())
                    }
                })
                .transpose()?
                .unwrap_or_default();
            Ok(Claim::Admitted {
                fingerprint: hash,
                execution: execution.try_into().map_err(|_| invalid())?,
                accepted_at: time(&at)?,
                first_output_at: first.as_deref().map(time).transpose()?,
                terminal_at: terminal.as_deref().map(time).transpose()?,
                admitted_instance: instance.try_into().map_err(|_| invalid())?,
                configuration_revision: revision.try_into().map_err(|_| invalid())?,
                uncertainty_observed_at: uncertain.as_deref().map(time).transpose()?,
                input_protocol,
                possible_attempts,
            })
        }
        (1, None, None, Some(at), None, None)
            if first.is_none()
                && terminal.is_none()
                && uncertain.is_none()
                && attempts.is_none() =>
        {
            Ok(Claim::Fenced {
                fenced_at: time(&at)?,
            })
        }
        (2, None, None, None, None, None)
            if first.is_none()
                && terminal.is_none()
                && uncertain.is_none()
                && attempts.is_none() =>
        {
            Ok(Claim::Retired)
        }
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
            terminal_at: None,
            admitted_instance: "instance".try_into()?,
            configuration_revision: "configuration".try_into()?,
            uncertainty_observed_at: None,
            input_protocol: Some(Protocol::ChatCompletions),
            possible_attempts: Vec::new(),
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
    async fn beta_four_durable_attempts_remain_readable() -> Result<()> {
        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        let key = Key {
            installation: &"installation".try_into()?,
            tenant: &"tenant".try_into()?,
            principal: &"principal".try_into()?,
            id: "old",
        };
        let claim = Claim::Admitted {
            fingerprint: [42; 32],
            execution: "internal".try_into()?,
            accepted_at: Utc::now(),
            first_output_at: None,
            terminal_at: None,
            admitted_instance: "instance".try_into()?,
            configuration_revision: "config".try_into()?,
            uncertainty_observed_at: None,
            possible_attempts: vec![],
            input_protocol: Some(Protocol::Responses),
        };
        assert!(insert(&db, &key, &claim).await?);
        db.execute(Statement::from_sql_and_values(DatabaseBackend::Sqlite,
            "UPDATE tenancy_named_executions SET possible_attempts=?",
            [r#"{"spec_version":"executions/1.0.0-beta.4","input_protocol":"responses","attempts":[]}"#.into()])).await?;
        assert_eq!(get(&db, &key).await?, Some(claim));
        Ok(())
    }
    #[tokio::test]
    async fn upgrades_capacity_database_and_never_amends_a_broken_current_catalog() -> Result<()> {
        use crate::db::store_format::{self, State};

        let db = crate::db::connect("sqlite::memory:").await?;
        crate::db::run_migrations(&db).await?;
        let backend = DatabaseBackend::Sqlite;
        db.execute_unprepared(
            "DROP TABLE managed_file_execution_inputs; DROP TABLE managed_file_chunks; DROP TABLE managed_file_operations; DROP TABLE managed_file_usage; DROP TABLE managed_files; DROP TABLE tenancy_execution_outputs; DROP TABLE tenancy_named_executions; DROP TABLE tenancy_reasoning_provenance; DROP TABLE sandbox_containers",
        )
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
        db.execute_unprepared(
            "DROP TABLE managed_file_execution_inputs; DROP TABLE managed_file_chunks; DROP TABLE managed_file_operations; DROP TABLE managed_file_usage; DROP TABLE managed_files; DROP TABLE tenancy_execution_outputs; DROP TABLE tenancy_named_executions; DROP TABLE tenancy_reasoning_provenance; DROP TABLE sandbox_containers",
        )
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
            terminal_at: None,
            admitted_instance: "instance".try_into()?,
            configuration_revision: "configuration".try_into()?,
            uncertainty_observed_at: None,
            input_protocol: Some(Protocol::ChatCompletions),
            possible_attempts: Vec::new(),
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
