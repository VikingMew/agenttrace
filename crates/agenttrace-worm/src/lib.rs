use anyhow::{Context, Result, ensure};
use async_trait::async_trait;
use aws_sdk_s3::{Client, primitives::ByteStream};
use chrono::{DateTime, Utc};

#[derive(Clone, Debug, PartialEq)]
pub struct Version {
    pub key: String,
    pub id: String,
    pub deleted: bool,
}
#[derive(Clone, Debug)]
pub struct Retention {
    pub mode: String,
    pub until: DateTime<Utc>,
}
pub enum PutOutcome {
    Created {
        version_id: String,
        etag: Option<String>,
        content_length: usize,
    },
    AlreadyExists,
}

#[async_trait]
pub trait WormStore: Send + Sync {
    fn bucket(&self) -> &str;
    async fn put_if_absent(
        &self,
        key: &str,
        bytes: Vec<u8>,
        policy: Retention,
    ) -> Result<PutOutcome>;
    async fn list_versions(&self, prefix: &str) -> Result<Vec<Version>>;
    async fn get_version(&self, key: &str, id: &str) -> Result<Vec<u8>>;
    async fn get_retention(&self, key: &str, id: &str) -> Result<Option<Retention>>;
}

pub struct S3 {
    client: Client,
    bucket: String,
}
impl S3 {
    pub async fn new(bucket: String) -> Self {
        let config = aws_config::defaults(aws_config::BehaviorVersion::latest())
            .load()
            .await;
        let conf = aws_sdk_s3::config::Builder::from(&config)
            .force_path_style(true)
            .build();
        Self {
            client: Client::from_conf(conf),
            bucket,
        }
    }
}
#[async_trait]
impl WormStore for S3 {
    fn bucket(&self) -> &str {
        &self.bucket
    }
    async fn put_if_absent(
        &self,
        key: &str,
        bytes: Vec<u8>,
        policy: Retention,
    ) -> Result<PutOutcome> {
        let content_length = bytes.len();
        let response = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .if_none_match("*")
            .object_lock_mode(aws_sdk_s3::types::ObjectLockMode::from(
                policy.mode.as_str(),
            ))
            .object_lock_retain_until_date(aws_sdk_s3::primitives::DateTime::from_secs(
                policy.until.timestamp(),
            ))
            .checksum_algorithm(aws_sdk_s3::types::ChecksumAlgorithm::Crc32)
            .body(ByteStream::from(bytes))
            .send()
            .await;
        match response {
            Ok(x) => Ok(PutOutcome::Created {
                version_id: x.version_id.context("no version")?,
                etag: x.e_tag,
                content_length,
            }),
            Err(e) if e.raw_response().is_some_and(|r| r.status().as_u16() == 412) => {
                Ok(PutOutcome::AlreadyExists)
            }
            Err(e) => Err(e.into()),
        }
    }
    async fn list_versions(&self, prefix: &str) -> Result<Vec<Version>> {
        let mut cursor = (None, None);
        let mut all = Vec::new();
        loop {
            let page = self
                .client
                .list_object_versions()
                .bucket(&self.bucket)
                .prefix(prefix)
                .set_key_marker(cursor.0.clone())
                .set_version_id_marker(cursor.1.clone())
                .send()
                .await?;
            for v in page.versions() {
                all.push(Version {
                    key: v.key().context("missing key")?.into(),
                    id: v.version_id().context("missing version")?.into(),
                    deleted: false,
                });
            }
            for v in page.delete_markers() {
                all.push(Version {
                    key: v.key().context("missing key")?.into(),
                    id: v.version_id().context("missing version")?.into(),
                    deleted: true,
                });
            }
            if page.is_truncated() != Some(true) {
                break;
            }
            let next = (page.next_key_marker, page.next_version_id_marker);
            ensure!(next.0.is_some() && next != cursor, "invalid pagination");
            cursor = next;
        }
        Ok(all)
    }
    async fn get_version(&self, key: &str, id: &str) -> Result<Vec<u8>> {
        let resp = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .version_id(id)
            .send()
            .await?;
        ensure!(resp.version_id() == Some(id), "version mismatch");
        Ok(resp.body.collect().await?.into_bytes().to_vec())
    }
    async fn get_retention(&self, key: &str, id: &str) -> Result<Option<Retention>> {
        let r = self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .version_id(id)
            .send()
            .await?;
        ensure!(r.version_id() == Some(id), "retention version mismatch");
        let (Some(mode), Some(time)) = (r.object_lock_mode, r.object_lock_retain_until_date) else {
            return Ok(None);
        };
        Ok(Some(Retention {
            mode: mode.as_str().to_owned(),
            until: DateTime::from_timestamp(time.secs(), time.subsec_nanos())
                .context("retention date")?,
        }))
    }
}
#[cfg(feature = "test-store")]
pub mod memory {
    use super::*;
    use std::sync::Mutex;
    #[derive(Default)]
    pub struct Memory(pub Mutex<Vec<(Version, Vec<u8>, Retention)>>);
    #[async_trait]
    impl WormStore for Memory {
        fn bucket(&self) -> &str {
            "test"
        }
        async fn put_if_absent(
            &self,
            key: &str,
            bytes: Vec<u8>,
            policy: Retention,
        ) -> Result<PutOutcome> {
            let content_length = bytes.len();
            let mut rows = self.0.lock().unwrap();
            if rows.iter().any(|v| v.0.key == key) {
                return Ok(PutOutcome::AlreadyExists);
            }
            let id = uuid::Uuid::new_v4().to_string();
            rows.push((
                Version {
                    key: key.into(),
                    id: id.clone(),
                    deleted: false,
                },
                bytes,
                policy,
            ));
            Ok(PutOutcome::Created {
                version_id: id,
                etag: None,
                content_length,
            })
        }
        async fn list_versions(&self, prefix: &str) -> Result<Vec<Version>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .filter(|v| v.0.key.starts_with(prefix))
                .map(|v| v.0.clone())
                .collect())
        }
        async fn get_version(&self, key: &str, id: &str) -> Result<Vec<u8>> {
            self.0
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.0.key == key && v.0.id == id)
                .map(|v| v.1.clone())
                .context("unknown version")
        }
        async fn get_retention(&self, key: &str, id: &str) -> Result<Option<Retention>> {
            Ok(self
                .0
                .lock()
                .unwrap()
                .iter()
                .find(|v| v.0.key == key && v.0.id == id)
                .map(|v| v.2.clone()))
        }
    }
}
