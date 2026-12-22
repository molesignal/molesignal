// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

use std::sync::Arc;

use async_trait::async_trait;
use domain::stream::{
    MOLESIGNAL_SYSTEM_STREAM, Retention, Schema, StreamDefinition, StreamMutationObserver,
    StreamRepository, StreamSettings, StreamType,
};
use kernel::{Error, Result, ids::Id, time::TimestampMicros};
use sqlx::{PgPool, Row, postgres::PgRow, types::Json};

use super::sqlx_err;

pub struct PgStreamRepository {
    pool: PgPool,
    /// Optional projection hook notified after committed stream mutations.
    mutation_observer: Option<Arc<dyn StreamMutationObserver>>,
}

impl PgStreamRepository {
    pub fn new(pool: PgPool) -> Self {
        Self {
            pool,
            mutation_observer: None,
        }
    }

    /// Injects the runtime projection observer; tests can continue using [`Self::new`].
    pub fn with_mutation_observer(mut self, observer: Arc<dyn StreamMutationObserver>) -> Self {
        self.mutation_observer = Some(observer);
        self
    }

    /// `columns` of the stream's row. The error names the stream that does not exist: callers
    /// cannot act on a bare `row not found`.
    async fn find(
        &self,
        columns: &str,
        org_id: &Id,
        name: &str,
        stream_type: StreamType,
    ) -> Result<PgRow> {
        sqlx::query(&format!(
            "SELECT {columns} FROM logical_streams WHERE org_id = $1 AND name = $2 AND stream_type = $3"
        ))
        .bind(&org_id.0)
        .bind(name)
        .bind(stream_type_to_str(stream_type))
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?
        .ok_or_else(|| {
            Error::not_found(format!(
                "stream `{name}` of type `{}` does not exist",
                stream_type.as_str()
            ))
        })
    }
}

pub(crate) fn stream_type_to_str(stream_type: StreamType) -> String {
    stream_type.as_str().to_owned()
}

pub(crate) fn stream_type_from_str(s: &str) -> Result<StreamType> {
    StreamType::new(s).map_err(|error| Error::internal(format!("invalid stream_type: {error}")))
}

fn row_settings(row: &PgRow) -> Result<StreamSettings> {
    let settings: Option<Json<StreamSettings>> = row.try_get("settings").map_err(sqlx_err)?;
    Ok(settings.map(|value| value.0).unwrap_or_default())
}

fn row_to_stream(row: PgRow) -> Result<StreamDefinition> {
    let schema: Json<Schema> = row.try_get("schema").map_err(sqlx_err)?;
    let retention: Option<Json<Retention>> = row.try_get("retention").map_err(sqlx_err)?;
    let stream_type: String = row.try_get("stream_type").map_err(sqlx_err)?;

    Ok(StreamDefinition {
        id: Id::from_string(row.try_get::<String, _>("id").map_err(sqlx_err)?),
        org_id: Id::from_string(row.try_get::<String, _>("org_id").map_err(sqlx_err)?),
        name: row.try_get("name").map_err(sqlx_err)?,
        stream_type: stream_type_from_str(&stream_type)?,
        schema: schema.0,
        retention: retention.map(|value| value.0),
        created_at: row
            .try_get::<TimestampMicros, _>("created_at")
            .map_err(sqlx_err)?,
        updated_at: row
            .try_get::<TimestampMicros, _>("updated_at")
            .map_err(sqlx_err)?,
    })
}

fn invalidate_stream_cache(
    observer: &Option<Arc<dyn StreamMutationObserver>>,
    org_id: &str,
    name: &str,
    stream_type: &str,
) {
    if let Some(observer) = observer
        && let Ok(stream_type) = stream_type_from_str(stream_type)
    {
        observer.stream_changed(&Id(org_id.to_string()), name, stream_type);
    }
}

const COLS: &str = "id, org_id, name, stream_type, schema, retention, created_at, updated_at";

fn system_schema_settings_only(current: &Schema, proposed: &Schema) -> bool {
    current.fields.len() == proposed.fields.len()
        && current
            .fields
            .iter()
            .zip(&proposed.fields)
            .all(|(left, right)| {
                left.name == right.name
                    && left.data_type == right.data_type
                    && left.nullable == right.nullable
                    && left.encrypted == right.encrypted
            })
}

#[async_trait]
impl StreamRepository for PgStreamRepository {
    async fn create(&self, def: StreamDefinition) -> Result<StreamDefinition> {
        let org_row = sqlx::query("SELECT system FROM organizations WHERE id = $1")
            .bind(&def.org_id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(sqlx_err)?
            .ok_or_else(|| Error::not_found("organization"))?;

        let org_is_system: bool = org_row.try_get("system").map_err(sqlx_err)?;
        let system = org_is_system && def.name == MOLESIGNAL_SYSTEM_STREAM;

        if (org_is_system || def.name == MOLESIGNAL_SYSTEM_STREAM) && !system {
            return Err(Error::forbidden("invalid system stream identity"));
        }

        let insert = sqlx::query(
            "INSERT INTO logical_streams (id, org_id, name, stream_type, schema, retention, system,
                                          created_at, updated_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
        )
        .bind(&def.id.0)
        .bind(&def.org_id.0)
        .bind(&def.name)
        .bind(stream_type_to_str(def.stream_type))
        .bind(Json(&def.schema))
        .bind(def.retention.map(Json))
        .bind(system)
        .bind(def.created_at)
        .bind(def.updated_at)
        .execute(&self.pool)
        .await;

        if let Err(error) = insert {
            if let sqlx::Error::Database(database_error) = &error
                && database_error.code().as_deref() == Some("23505")
                && database_error.constraint() == Some("uniq_logical_streams_org_type_name")
            {
                return Err(Error::conflict(format!(
                    "stream `{}` with type `{}` already exists",
                    def.name,
                    def.stream_type.as_str()
                )));
            }

            return Err(sqlx_err(error));
        }

        Ok(def)
    }

    async fn update_schema(&self, id: &Id, schema: Schema) -> Result<()> {
        let now = TimestampMicros::now().0;

        // 先读出 (org, name, stream_type) 供 cache invalidate（在 UPDATE 之前以拿当前 schema）
        let row = sqlx::query(
            "SELECT org_id, name, stream_type, schema, system FROM logical_streams WHERE id = $1",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?
        .ok_or_else(|| Error::not_found(format!("stream {}", id.0)))?;

        let system = row.try_get::<bool, _>("system").map_err(sqlx_err)?;

        if system {
            let current: Json<Schema> = row.try_get("schema").map_err(sqlx_err)?;

            if !system_schema_settings_only(&current.0, &schema) {
                return Err(Error::forbidden(
                    "system stream field names, types, nullability and encryption are immutable",
                ));
            }
        }

        if system {
            let mut tx = sqlx::begin(&self.pool).await.map_err(sqlx_err)?;

            sqlx::query("SELECT set_config('molesignal.internal_system_mutation', 'true', true)")
                .execute(&mut *tx)
                .await
                .map_err(sqlx_err)?;

            sqlx::query("UPDATE logical_streams SET schema = $2, updated_at = $3 WHERE id = $1")
                .bind(&id.0)
                .bind(Json(&schema))
                .bind(TimestampMicros(now))
                .execute(&mut *tx)
                .await
                .map_err(sqlx_err)?;

            tx.commit().await.map_err(sqlx_err)?;
        } else {
            sqlx::query("UPDATE logical_streams SET schema = $2, updated_at = $3 WHERE id = $1")
                .bind(&id.0)
                .bind(Json(&schema))
                .bind(TimestampMicros(now))
                .execute(&self.pool)
                .await
                .map_err(sqlx_err)?;
        }

        let org_id: String = row.try_get("org_id").unwrap_or_default();
        let name: String = row.try_get("name").unwrap_or_default();
        let st: String = row.try_get("stream_type").unwrap_or_default();
        invalidate_stream_cache(&self.mutation_observer, &org_id, &name, &st);
        Ok(())
    }

    #[tracing::instrument(
        name = "db.transaction",
        skip_all,
        fields(db.system.name = "postgresql", db.operation.name = "TRANSACTION", db.collection.name = "logical_streams")
    )]
    async fn update_schema_internal(&self, id: &Id, schema: Schema) -> Result<()> {
        let now = TimestampMicros::now().0;
        let mut tx = sqlx::begin(&self.pool).await.map_err(sqlx_err)?;

        let row = sqlx::query(
            "SELECT org_id, name, stream_type FROM logical_streams WHERE id = $1 FOR UPDATE",
        )
        .bind(&id.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(sqlx_err)?
        .ok_or_else(|| Error::not_found(format!("stream {}", id.0)))?;

        sqlx::query("SELECT set_config('molesignal.internal_system_mutation', 'true', true)")
            .execute(&mut *tx)
            .await
            .map_err(sqlx_err)?;

        sqlx::query("UPDATE logical_streams SET schema = $2, updated_at = $3 WHERE id = $1")
            .bind(&id.0)
            .bind(Json(&schema))
            .bind(TimestampMicros(now))
            .execute(&mut *tx)
            .await
            .map_err(sqlx_err)?;

        tx.commit().await.map_err(sqlx_err)?;

        let org_id: String = row.try_get("org_id").unwrap_or_default();
        let name: String = row.try_get("name").unwrap_or_default();
        let stream_type: String = row.try_get("stream_type").unwrap_or_default();
        invalidate_stream_cache(&self.mutation_observer, &org_id, &name, &stream_type);
        Ok(())
    }

    async fn update_retention(&self, id: &Id, retention: Option<Retention>) -> Result<()> {
        let now = TimestampMicros::now().0;

        let row =
            sqlx::query("SELECT org_id, name, stream_type FROM logical_streams WHERE id = $1")
                .bind(&id.0)
                .fetch_optional(&self.pool)
                .await
                .map_err(sqlx_err)?
                .ok_or_else(|| Error::not_found(format!("stream {}", id.0)))?;

        sqlx::query("UPDATE logical_streams SET retention = $2, updated_at = $3 WHERE id = $1")
            .bind(&id.0)
            .bind(retention.map(Json))
            .bind(TimestampMicros(now))
            .execute(&self.pool)
            .await
            .map_err(sqlx_err)?;

        let org_id: String = row.try_get("org_id").unwrap_or_default();
        let name: String = row.try_get("name").unwrap_or_default();
        let st: String = row.try_get("stream_type").unwrap_or_default();
        invalidate_stream_cache(&self.mutation_observer, &org_id, &name, &st);
        Ok(())
    }

    async fn get(
        &self,
        org_id: &Id,
        name: &str,
        stream_type: StreamType,
    ) -> Result<StreamDefinition> {
        let row = self.find(COLS, org_id, name, stream_type).await?;
        row_to_stream(row)
    }

    async fn get_with_settings(
        &self,
        org_id: &Id,
        name: &str,
        stream_type: StreamType,
    ) -> Result<(StreamDefinition, StreamSettings)> {
        let row = self
            .find(&format!("{COLS}, settings"), org_id, name, stream_type)
            .await?;

        let settings = row_settings(&row)?;
        Ok((row_to_stream(row)?, settings))
    }

    async fn get_by_id(&self, id: &Id) -> Result<StreamDefinition> {
        let row = sqlx::query(&format!("SELECT {COLS} FROM logical_streams WHERE id = $1"))
            .bind(&id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(sqlx_err)?
            .ok_or_else(|| Error::not_found(format!("stream {}", id.0)))?;

        row_to_stream(row)
    }

    async fn list(&self, org_id: &Id) -> Result<Vec<StreamDefinition>> {
        let rows = sqlx::query(&format!(
            "SELECT {COLS} FROM logical_streams WHERE org_id = $1"
        ))
        .bind(&org_id.0)
        .fetch_all(&self.pool)
        .await
        .map_err(sqlx_err)?;

        rows.into_iter().map(row_to_stream).collect()
    }

    async fn get_settings(&self, id: &Id) -> Result<StreamSettings> {
        let row = sqlx::query("SELECT settings FROM logical_streams WHERE id = $1")
            .bind(&id.0)
            .fetch_optional(&self.pool)
            .await
            .map_err(sqlx_err)?
            .ok_or_else(|| Error::not_found(format!("stream {}", id.0)))?;

        row_settings(&row)
    }

    async fn update_settings(&self, id: &Id, settings: StreamSettings) -> Result<StreamSettings> {
        let now = TimestampMicros::now().0;

        let row =
            sqlx::query("SELECT org_id, name, stream_type FROM logical_streams WHERE id = $1")
                .bind(&id.0)
                .fetch_optional(&self.pool)
                .await
                .map_err(sqlx_err)?
                .ok_or_else(|| Error::not_found(format!("stream {}", id.0)))?;

        sqlx::query("UPDATE logical_streams SET settings = $2, updated_at = $3 WHERE id = $1")
            .bind(&id.0)
            .bind(Json(&settings))
            .bind(TimestampMicros(now))
            .execute(&self.pool)
            .await
            .map_err(sqlx_err)?;

        let org_id: String = row.try_get("org_id").unwrap_or_default();
        let name: String = row.try_get("name").unwrap_or_default();
        let st: String = row.try_get("stream_type").unwrap_or_default();
        invalidate_stream_cache(&self.mutation_observer, &org_id, &name, &st);
        Ok(settings)
    }

    async fn delete(&self, id: &Id) -> Result<()> {
        let row = sqlx::query(
            "SELECT org_id, name, stream_type, system FROM logical_streams WHERE id = $1",
        )
        .bind(&id.0)
        .fetch_optional(&self.pool)
        .await
        .map_err(sqlx_err)?;

        if row
            .as_ref()
            .and_then(|value| value.try_get::<bool, _>("system").ok())
            .unwrap_or(false)
        {
            return Err(Error::forbidden("system stream cannot be deleted"));
        }

        // The stream goes at once; its datasets stay in state 'deleting' until the purge has
        // removed their catalog rows.
        let mut tx = sqlx::begin(&self.pool).await.map_err(sqlx_err)?;

        sqlx::query(
            "UPDATE physical_datasets
                SET state = 'deleting', updated_at = $2
              WHERE (org_id, logical_stream_id) =
                    (SELECT org_id, id FROM logical_streams WHERE id = $1)",
        )
        .bind(&id.0)
        .bind(TimestampMicros::now())
        .execute(&mut *tx)
        .await
        .map_err(sqlx_err)?;

        sqlx::query("DELETE FROM logical_streams WHERE id = $1")
            .bind(&id.0)
            .execute(&mut *tx)
            .await
            .map_err(sqlx_err)?;

        tx.commit().await.map_err(sqlx_err)?;

        if let Some(r) = row {
            let org_id: String = r.try_get("org_id").unwrap_or_default();
            let name: String = r.try_get("name").unwrap_or_default();
            let st: String = r.try_get("stream_type").unwrap_or_default();
            invalidate_stream_cache(&self.mutation_observer, &org_id, &name, &st);
        }

        Ok(())
    }
}
