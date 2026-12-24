//! The folder as Explorer shows it: an entry in the sidebar, and symbols and menu entries
//! for the state of every file.

use anyhow::{Context, Result};
use dyskova_common::ids::{ChunkHash, Id};
use std::path::Path;
use windows::Storage::Provider::{
    StorageProviderHardlinkPolicy, StorageProviderHydrationPolicy,
    StorageProviderHydrationPolicyModifier, StorageProviderInSyncPolicy,
    StorageProviderPopulationPolicy, StorageProviderSyncRootInfo, StorageProviderSyncRootManager,
};
use windows::Storage::StorageFolder;
use windows::Storage::Streams::DataWriter;
use windows::core::HSTRING;

/// Name of a registration: program, account and folder. Windows allows only one for each
/// folder and remembers it when the folder is deleted, so the disk is not a part of it.
fn id(user: &str, root: &Path) -> HSTRING {
    let root = ChunkHash::of(root.to_string_lossy().to_lowercase().as_bytes()).to_string();
    format!("Dyskova!{user}!{}", &root[..32]).into()
}

/// Makes `root` a folder whose files can stay on the server. Needs no administrator.
/// Registering it again updates the entry and keeps the files.
pub fn register(user: &str, disk: Id, name: &str, root: &Path) -> Result<()> {
    let run = || -> windows::core::Result<()> {
        let folder = StorageFolder::GetFolderFromPathAsync(&HSTRING::from(root))?.join()?;
        let info = StorageProviderSyncRootInfo::new()?;
        info.SetId(&id(user, root))?;
        info.SetPath(&folder)?;
        info.SetDisplayNameResource(&HSTRING::from(name))?;
        let program = std::env::current_exe().unwrap_or_default();
        info.SetIconResource(&format!("{},0", program.display()).into())?;
        info.SetVersion(&HSTRING::from(env!("CARGO_PKG_VERSION")))?;
        // Windows opens a file only after all of it is here, whatever is asked for. This
        // policy says so, and unlike the others it never lets a program hang.
        info.SetHydrationPolicy(StorageProviderHydrationPolicy::Full)?;
        // Windows must not remove content on its own: its mark for unsaved changes is
        // not reliable enough, see DECISIONS.md.
        info.SetHydrationPolicyModifier(StorageProviderHydrationPolicyModifier::None)?;
        info.SetPopulationPolicy(StorageProviderPopulationPolicy::AlwaysFull)?;
        info.SetInSyncPolicy(StorageProviderInSyncPolicy::FileLastWriteTime)?;
        info.SetHardlinkPolicy(StorageProviderHardlinkPolicy::None)?;
        info.SetAllowPinning(true)?;
        info.SetShowSiblingsAsGroup(false)?;
        let context = DataWriter::new()?;
        context.WriteBytes(&disk.0)?;
        info.SetContext(&context.DetachBuffer()?)?;
        let _one = crate::cfapi::REGISTRATION.lock();
        StorageProviderSyncRootManager::Register(&info)
    };
    run().with_context(|| format!("Windows cannot use {} as a cloud folder", root.display()))
}

/// Removes the entry. Windows turns the placeholders of the folder into normal files, and
/// removes those without content.
pub fn unregister(user: &str, root: &Path) -> Result<()> {
    StorageProviderSyncRootManager::Unregister(&id(user, root))
        .context("cannot remove the folder from Explorer")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cfapi::{self, Identity, Meta};

    #[test]
    fn a_normal_user_can_register_a_folder() {
        let user = crate::windows::current_user().unwrap();
        let dir = tempfile::tempdir().unwrap();
        // Windows returns the long form of the path.
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let root = Path::new(root.to_str().unwrap().trim_start_matches(r"\\?\"));
        let disk = Id::random();
        let identity = Identity { disk, ino: 1, version: [0; 32] };
        let meta = Meta { size: 1, mtime: 1 << 56 };
        assert!(cfapi::create(root, "a", identity, meta, false).is_err());
        register(&user, disk, "Dyskova test", root).unwrap();
        register(&user, disk, "Dyskova test", root).unwrap();
        let created = cfapi::create(root, "a", identity, meta, false);
        let context = cfapi::sync_root(root);
        unregister(&user, root).unwrap();
        created.unwrap();
        assert_eq!(context, Some(disk.0.to_vec()));
        assert_eq!(cfapi::sync_root(root), None);
    }
}
