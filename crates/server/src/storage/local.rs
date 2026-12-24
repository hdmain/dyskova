//! Storage in a folder on the server.

use super::{Space, Store, check_key};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use bytes::Bytes;
use dyskova_common::ids::Id;
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

pub const TMP: &str = ".tmp";

pub struct LocalStore {
    root: PathBuf,
}

impl LocalStore {
    pub fn open(root: &Path) -> Result<Self> {
        if !root.is_absolute() {
            bail!("the storage folder must be an absolute path");
        }
        // The folder itself must exist when it is on a separate mount;
        // creating only the last level avoids filling the system disk when
        // that mount is missing.
        if !root.exists() {
            fs::create_dir(root)
                .with_context(|| format!("cannot create storage folder {}", root.display()))?;
        }
        let tmp = root.join(TMP);
        fs::create_dir_all(&tmp)
            .with_context(|| format!("cannot write to storage folder {}", root.display()))?;
        for entry in fs::read_dir(&tmp)?.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age.as_secs() > 86_400));
            if old {
                let _ = fs::remove_file(entry.path());
            }
        }
        Ok(Self { root: root.to_owned() })
    }

    fn put_sync(&self, path: &Path, data: &[u8]) -> Result<()> {
        let dir = path.parent().context("object without folder")?;
        let created = !dir.exists();
        fs::create_dir_all(dir)?;
        let tmp = self.root.join(TMP).join(Id::random().to_string());
        let write = || -> Result<()> {
            let mut file = File::create_new(&tmp)?;
            file.write_all(data)?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            File::open(dir)?.sync_all()?;
            if created {
                for parent in dir.ancestors().skip(1).take_while(|p| p.starts_with(&self.root)) {
                    File::open(parent)?.sync_all()?;
                }
            }
            Ok(())
        };
        write().inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

#[async_trait]
impl Store for LocalStore {
    async fn put(&self, key: &str, data: Bytes) -> Result<()> {
        check_key(key)?;
        let (path, store) = (self.root.join(key), Self { root: self.root.clone() });
        blocking(move || store.put_sync(&path, &data)).await
    }

    async fn get(&self, key: &str) -> Result<Option<Bytes>> {
        check_key(key)?;
        let path = self.root.join(key);
        blocking(move || match fs::read(&path) {
            Ok(data) => Ok(Some(data.into())),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        })
        .await
    }

    async fn delete(&self, key: &str) -> Result<()> {
        check_key(key)?;
        let path = self.root.join(key);
        blocking(move || match fs::remove_file(&path) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(e.into()),
            _ => {
                if let Some(dir) = path.parent() {
                    let _ = fs::remove_dir(dir);
                }
                Ok(())
            }
        })
        .await
    }

    async fn list(&self, prefix: &str) -> Result<Vec<String>> {
        let start = if prefix.is_empty() {
            self.root.clone()
        } else {
            check_key(prefix)?;
            self.root.join(prefix)
        };
        let root = self.root.clone();
        blocking(move || {
            let (mut out, mut stack) = (Vec::new(), vec![start]);
            while let Some(dir) = stack.pop() {
                let entries = match fs::read_dir(&dir) {
                    Ok(e) => e,
                    Err(e) if e.kind() == ErrorKind::NotFound => continue,
                    Err(e) => return Err(e.into()),
                };
                for entry in entries {
                    let entry = entry?;
                    if entry.file_type()?.is_dir() {
                        if !(dir == root && entry.file_name() == TMP) {
                            stack.push(entry.path());
                        }
                    } else if let Some(key) =
                        entry.path().strip_prefix(&root).ok().and_then(|p| p.to_str())
                    {
                        out.push(key.to_owned());
                    }
                }
            }
            out.sort();
            Ok(out)
        })
        .await
    }

    async fn space(&self) -> Result<Option<Space>> {
        let path = std::ffi::CString::new(self.root.as_os_str().as_encoded_bytes())?;
        blocking(move || {
            let mut st = std::mem::MaybeUninit::<libc::statvfs>::uninit();
            // SAFETY: `path` is a valid C string and `st` is large enough; it is
            // only read after statvfs reported success.
            let st = unsafe {
                if libc::statvfs(path.as_ptr(), st.as_mut_ptr()) != 0 {
                    return Err(std::io::Error::last_os_error().into());
                }
                st.assume_init()
            };
            let unit = st.f_frsize as u64;
            Ok(Some(Space {
                total: st.f_blocks * unit,
                free: st.f_bavail * unit,
                device: Some(st.f_fsid),
            }))
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stores_lists_and_deletes() {
        let dir = tempfile::tempdir().unwrap();
        let s = LocalStore::open(&dir.path().join("store")).unwrap();
        assert!(s.get("a/b").await.unwrap().is_none());
        s.put("a/b", Bytes::from_static(b"one")).await.unwrap();
        s.put("a/b", Bytes::from_static(b"two")).await.unwrap();
        s.put("c/d/e", Bytes::from_static(b"x")).await.unwrap();
        assert_eq!(s.get("a/b").await.unwrap().unwrap(), "two");
        assert_eq!(s.list("").await.unwrap(), ["a/b", "c/d/e"]);
        assert_eq!(s.list("c").await.unwrap(), ["c/d/e"]);
        s.delete("a/b").await.unwrap();
        s.delete("a/b").await.unwrap();
        assert_eq!(s.list("").await.unwrap(), ["c/d/e"]);
        assert!(s.space().await.unwrap().unwrap().total > 0);
        assert!(s.put("../x", Bytes::new()).await.is_err());
        super::super::probe(&s).await.unwrap();
    }

    #[test]
    fn a_missing_mount_point_is_not_created_recursively() {
        let dir = tempfile::tempdir().unwrap();
        assert!(LocalStore::open(&dir.path().join("missing/deep")).is_err());
        assert!(LocalStore::open(Path::new("relative")).is_err());
    }
}
