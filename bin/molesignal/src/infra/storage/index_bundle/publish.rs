// SPDX-License-Identifier: Apache-2.0
// Copyright (c) 2026 MoleSignal Authors

//! Uploading a segment's index bundle and recording it as the segment's index artifact.

use std::{future::Future, path::Path, sync::Arc};

use bytes::Bytes;
use domain::storage::{
    Artifact, ArtifactId, ArtifactRole, ArtifactSection, ArtifactState, ArtifactTypeId, ObjectKey,
    Partition, PhysicalDatasetId, SegmentId, StoredObject, StreamTypeId, type_id,
};
use kernel::{Error, Result, ids::Id};
use object_store::ObjectStore;

use super::{FORMAT_VERSION, Written, failure_reason};
use crate::infra::storage::{
    layout::StorageLayout,
    parquet::writer::{checksum, pending_object, put_immutable, upload::ArtifactUpload},
};

/// The segment a bundle belongs to, and the primary file it was built from.
pub(crate) struct BundleTarget<'a> {
    pub(crate) organization_id: &'a Id,
    pub(crate) stream_type: StreamTypeId,
    pub(crate) dataset_id: &'a PhysicalDatasetId,
    pub(crate) partition: &'a Partition,
    pub(crate) segment_id: &'a SegmentId,
    pub(crate) primary: &'a Artifact,
}

impl BundleTarget<'_> {
    /// The artifact of the bundle `written`, uploaded from `bytes`; see [`Self::publish_with`].
    pub(crate) async fn publish_bytes(
        &self,
        store: &dyn ObjectStore,
        written: Written,
        bytes: Bytes,
    ) -> Option<Artifact> {
        self.publish_with(written, |key| async move {
            let size_bytes = bytes.len() as u64;
            let object_checksum = checksum(&bytes);
            let put = put_immutable(store, &key, bytes).await?;

            Ok(StoredObject {
                key,
                size_bytes,
                checksum: object_checksum,
                etag: put.e_tag,
            })
        })
        .await
    }

    /// The artifact of the bundle `written`, uploaded in parts from the local file at `path`; see
    /// [`Self::publish_with`].
    pub(crate) async fn publish_file(
        &self,
        store: Arc<dyn ObjectStore>,
        written: Written,
        path: &Path,
    ) -> Option<Artifact> {
        self.publish_with(written, |key| ArtifactUpload::file(store, key, path))
            .await
    }

    /// Uploads the bundle `written` from the local file at `path` under a new artifact; `None`
    /// when the segment has no index. Unlike [`Self::publish_file`], a bundle that could not be
    /// built or uploaded is an error: the rebuild that asked for it tries again.
    pub(crate) async fn upload_file(
        &self,
        store: Arc<dyn ObjectStore>,
        written: Written,
        path: &Path,
    ) -> Result<Option<Artifact>> {
        let sections = match written {
            Written::Nothing => return Ok(None),
            Written::Failed(reason) => return Err(Error::internal(reason)),
            Written::Bundle { sections, .. } => sections,
        };

        let id = ArtifactId::generate();
        let object = ArtifactUpload::file(store, self.key(&id), path).await?;

        Ok(Some(self.artifact(
            id,
            object,
            ArtifactState::Ready,
            None,
            sections,
        )))
    }

    /// The artifact of the bundle `written`, its bytes put under a key by `upload`; a failed one,
    /// rebuilt later, when the bundle could not be built or uploaded; `None` when the segment has
    /// no index.
    async fn publish_with<Upload, Uploading>(
        &self,
        written: Written,
        upload: Upload,
    ) -> Option<Artifact>
    where
        Upload: FnOnce(ObjectKey) -> Uploading,
        Uploading: Future<Output = Result<StoredObject>>,
    {
        let sections = match written {
            Written::Nothing => return None,
            Written::Failed(reason) => return Some(self.failed(reason)),
            Written::Bundle { sections, .. } => sections,
        };

        let id = ArtifactId::generate();

        match upload(self.key(&id)).await {
            Ok(object) => Some(self.artifact(id, object, ArtifactState::Ready, None, sections)),
            Err(error) => {
                tracing::warn!(segment_id = %self.segment_id, %error, "index bundle not uploaded");
                Some(self.failed(failure_reason(&error.to_string())))
            }
        }
    }

    /// A bundle that could not be built for `reason`, for the rebuild worker to build again.
    pub(crate) fn failed(&self, reason: String) -> Artifact {
        let id = ArtifactId::generate();
        let object = pending_object(self.key(&id));

        self.artifact(id, object, ArtifactState::Failed, Some(reason), Vec::new())
    }

    fn key(&self, id: &ArtifactId) -> ObjectKey {
        StorageLayout::artifact_key(
            self.organization_id,
            self.stream_type,
            self.dataset_id,
            self.partition,
            self.segment_id,
            id,
            &ArtifactTypeId::builtin(type_id::builtin::ARTIFACT_INDEX),
        )
    }

    fn artifact(
        &self,
        id: ArtifactId,
        object: StoredObject,
        state: ArtifactState,
        failure_reason: Option<String>,
        sections: Vec<ArtifactSection>,
    ) -> Artifact {
        Artifact {
            id,
            role: ArtifactRole::Index,
            artifact_type: ArtifactTypeId::builtin(type_id::builtin::ARTIFACT_INDEX),
            format_version: FORMAT_VERSION,
            object,
            source_artifact_id: Some(self.primary.id.clone()),
            source_checksum: Some(self.primary.object.checksum.clone()),
            schema_fingerprint: self.primary.schema_fingerprint,
            state,
            failure_reason,
            sections,
        }
    }
}
