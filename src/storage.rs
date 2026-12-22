//! Storage keys are generated from internal IDs, never from email filenames.
use anyhow::{Result, bail, ensure};
use s3::{Bucket, Region, creds::Credentials};
use std::{env, io::Write, path::PathBuf};
use tokio::fs;
use uuid::Uuid;

pub enum Store {
    Local(PathBuf),
    S3(Box<Bucket>),
}

pub struct Object {
    pub tenant: Uuid,
    pub mailbox: Uuid,
    pub id: Uuid,
}
/// Anything stored: a message, or a piece of an uploaded export file.
pub trait Key {
    fn key(&self) -> String;
    fn content_type(&self) -> &'static str {
        "message/rfc822"
    }
}
impl Key for Object {
    fn key(&self) -> String {
        format!("mail/{}/{}/{}.eml", self.tenant, self.mailbox, self.id)
    }
}

/// One piece of an uploaded export file, numbered from 0.
pub struct Piece {
    pub tenant: Uuid,
    pub import: Uuid,
    pub n: i32,
}
impl Key for Piece {
    fn key(&self) -> String {
        format!("imports/{}/{}/{}", self.tenant, self.import, self.n)
    }
    fn content_type(&self) -> &'static str {
        "application/octet-stream"
    }
}

/// A message from an upload that could not be imported, kept for Download.
pub struct Failed {
    pub tenant: Uuid,
    pub import: Uuid,
    pub failure: Uuid,
}
impl Key for Failed {
    fn key(&self) -> String {
        format!(
            "imports/{}/{}/failed/{}.eml",
            self.tenant, self.import, self.failure
        )
    }
}

fn region() -> Result<Region> {
    let region = env::var("S3_REGION")?;
    match env::var("S3_ENDPOINT") {
        Ok(endpoint) => {
            let u = url::Url::parse(&endpoint)?;
            ensure!(
                u.host().is_some()
                    && u.path() == "/"
                    && u.query().is_none()
                    && u.fragment().is_none()
                    && u.username().is_empty()
                    && u.password().is_none(),
                "invalid S3 endpoint"
            );
            ensure!(
                u.scheme() == "https"
                    || (u.scheme() == "http"
                        && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))),
                "S3 requires HTTPS outside loopback"
            );
            Ok(Region::Custom {
                region,
                endpoint: endpoint.trim_end_matches('/').into(),
            })
        }
        Err(env::VarError::NotPresent) => {
            let parsed = region.parse()?;
            ensure!(
                !matches!(parsed, Region::Custom { .. }),
                "set S3_ENDPOINT for custom regions"
            );
            Ok(parsed)
        }
        Err(e) => Err(e.into()),
    }
}

impl Store {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Local(_) => "local",
            Self::S3(_) => "s3",
        }
    }
    pub fn configured() -> Result<Self> {
        match env::var("FAY_STORAGE").as_deref() {
            Ok("local") | Err(env::VarError::NotPresent) => Ok(Self::Local(
                env::var_os("FAY_STORAGE_DIR")
                    .unwrap_or_else(|| ".local/objects".into())
                    .into(),
            )),
            Ok("s3") => {
                let credentials = Credentials::new(
                    Some(&env::var("S3_ACCESS_KEY")?),
                    Some(&env::var("S3_SECRET_KEY")?),
                    None,
                    env::var("S3_SESSION_TOKEN").ok().as_deref(),
                    None,
                )?;
                let bucket = Bucket::new(&env::var("S3_BUCKET")?, region()?, credentials)?;
                Ok(Self::S3(
                    if env::var("S3_PATH_STYLE").as_deref() == Ok("true") {
                        bucket.with_path_style()
                    } else {
                        bucket
                    },
                ))
            }
            _ => bail!("FAY_STORAGE must be local or s3"),
        }
    }
    pub async fn put(&self, obj: &impl Key, raw: Vec<u8>) -> Result<()> {
        match self {
            Self::Local(root) => {
                let path = root.join(obj.key());
                tokio::task::spawn_blocking(move || -> Result<()> {
                    let dir = path.parent().unwrap();
                    std::fs::create_dir_all(dir)?;
                    let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
                    tmp.write_all(&raw)?;
                    tmp.as_file().sync_all()?;
                    tmp.persist_noclobber(&path)?;
                    std::fs::File::open(dir)?.sync_all()?;
                    Ok(())
                })
                .await??;
            }
            Self::S3(bucket) => {
                bucket
                    .put_object_with_content_type(obj.key(), &raw, obj.content_type())
                    .await?;
            }
        }
        Ok(())
    }
    pub async fn get(&self, obj: &impl Key) -> Result<Vec<u8>> {
        Ok(match self {
            Self::Local(root) => fs::read(root.join(obj.key())).await?,
            Self::S3(bucket) => bucket.get_object(obj.key()).await?.to_vec(),
        })
    }
    pub async fn delete(&self, obj: &impl Key) -> Result<()> {
        match self {
            Self::Local(root) => match fs::remove_file(root.join(obj.key())).await {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => (),
            },
            Self::S3(bucket) => {
                bucket.delete_object(obj.key()).await?;
            }
        }
        Ok(())
    }
}

pub async fn check() -> Result<()> {
    let store = Store::configured()?;
    let obj = Object {
        tenant: Uuid::new_v4(),
        mailbox: Uuid::new_v4(),
        id: Uuid::new_v4(),
    };
    let raw = b"Subject: storage probe\r\n\r\nFayMail\r\n";
    store.put(&obj, raw.to_vec()).await?;
    let read = store.get(&obj).await;
    store.delete(&obj).await?;
    ensure!(read? == raw, "storage data mismatch");
    println!(
        "{} put, read and delete passed",
        match store {
            Store::Local(_) => "local",
            Store::S3(_) => "s3",
        }
    );
    Ok(())
}
