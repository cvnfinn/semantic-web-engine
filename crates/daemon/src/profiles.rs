use action_policy::SafetyPolicy;
use semantic_ir::LoadingMode;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredCookie {
    pub name: String,
    pub value: String,
    pub domain: String,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProfileData {
    pub name: String,
    #[serde(default)]
    pub cookies: HashMap<String, Vec<StoredCookie>>,
    #[serde(default)]
    pub site_loading_modes: HashMap<String, LoadingMode>,
    #[serde(default)]
    pub safety_policy: SafetyPolicy,
}

#[derive(Debug, Error)]
pub enum ProfileError {
    #[error("invalid profile name `{0}`: must be 1..=64 lowercase ASCII alphanumeric, `-`, or `_` chars and not a reserved device name")]
    InvalidName(String),
    #[error("profile I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("profile JSON error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Manages named persistent login/preference profiles on disk (while ephemeral tabs stay in RAM).
#[derive(Debug, Clone)]
pub struct ProfileStore {
    root_dir: PathBuf,
    io_lock: Arc<Mutex<()>>,
}

impl ProfileStore {
    pub fn new(root_dir: impl Into<PathBuf>) -> Self {
        Self {
            root_dir: root_dir.into(),
            io_lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn validate_name(name: &str) -> Result<(), ProfileError> {
        if name.is_empty()
            || name.len() > 64
            || !name
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
        {
            return Err(ProfileError::InvalidName(name.to_string()));
        }
        // Reject Windows reserved device names so cross-platform profile/flow paths stay safe.
        if matches!(
            name,
            "con"
                | "prn"
                | "aux"
                | "nul"
                | "com1"
                | "com2"
                | "com3"
                | "com4"
                | "com5"
                | "com6"
                | "com7"
                | "com8"
                | "com9"
                | "lpt1"
                | "lpt2"
                | "lpt3"
                | "lpt4"
                | "lpt5"
                | "lpt6"
                | "lpt7"
                | "lpt8"
                | "lpt9"
        ) {
            return Err(ProfileError::InvalidName(name.to_string()));
        }
        Ok(())
    }

    fn reject_symlink(path: &Path) -> Result<(), ProfileError> {
        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("refusing to follow symlink at `{}`", path.display()),
            )
            .into()),
            Ok(_) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn path_for(&self, name: &str) -> Result<PathBuf, ProfileError> {
        Self::validate_name(name)?;
        Ok(self.root_dir.join("profiles").join(format!("{name}.json")))
    }

    fn load_or_create_unlocked(&self, name: &str) -> Result<ProfileData, ProfileError> {
        let path = self.path_for(name)?;
        let parent = path.parent().unwrap_or(Path::new("."));
        Self::reject_symlink(&self.root_dir)?;
        Self::reject_symlink(parent)?;
        match std::fs::symlink_metadata(&path) {
            Ok(meta) => {
                if meta.file_type().is_symlink() || !meta.file_type().is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("profile path `{}` must be a regular file", path.display()),
                    )
                    .into());
                }
                let text = std::fs::read_to_string(&path)?;
                let mut data: ProfileData = serde_json::from_str(&text)?;
                data.name = name.to_string();
                Ok(data)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(ProfileData {
                name: name.to_string(),
                ..Default::default()
            }),
            Err(e) => Err(e.into()),
        }
    }

    pub fn load_or_create(&self, name: &str) -> Result<ProfileData, ProfileError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.load_or_create_unlocked(name)
    }

    fn save_unlocked(&self, data: &ProfileData) -> Result<(), ProfileError> {
        let path = self.path_for(&data.name)?;
        let parent = path.parent().unwrap_or(Path::new("."));
        Self::reject_symlink(&self.root_dir)?;
        Self::reject_symlink(parent)?;
        Self::reject_symlink(&path)?;
        std::fs::create_dir_all(parent)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&self.root_dir, std::fs::Permissions::from_mode(0o700));
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
        let json = serde_json::to_string_pretty(data)?;
        let stem = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("profile");
        let tmp = parent.join(format!(".{stem}.{}.tmp", uuid::Uuid::new_v4().simple()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        if let Err(e) =
            std::io::Write::write_all(&mut file, json.as_bytes()).and_then(|_| file.sync_all())
        {
            drop(file);
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        drop(file);
        if let Err(e) = std::fs::rename(&tmp, &path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        #[cfg(unix)]
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
        Ok(())
    }

    pub fn save(&self, data: &ProfileData) -> Result<(), ProfileError> {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        self.save_unlocked(data)
    }

    /// Atomically reads, mutates, and persists a profile under `io_lock` so concurrent
    /// updates to `site_loading_modes` and `safety_policy` never clobber each other.
    pub fn update<F, R>(&self, name: &str, f: F) -> Result<R, ProfileError>
    where
        F: FnOnce(&mut ProfileData) -> R,
    {
        let _guard = self.io_lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut data = self.load_or_create_unlocked(name)?;
        let res = f(&mut data);
        self.save_unlocked(&data)?;
        Ok(res)
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_path_traversal_and_persists_valid_profile() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(tmp.path());

        assert!(matches!(
            store.load_or_create("../escape"),
            Err(ProfileError::InvalidName(_))
        ));
        assert!(matches!(
            store.load_or_create(""),
            Err(ProfileError::InvalidName(_))
        ));

        let mut p = store.load_or_create("work-profile").unwrap();
        p.site_loading_modes
            .insert("bank.example".into(), LoadingMode::Full);
        p.cookies.insert(
            "bank.example".into(),
            vec![StoredCookie {
                name: "sid".into(),
                value: "opaque-session".into(),
                domain: "bank.example".into(),
                path: "/".into(),
                secure: true,
                http_only: true,
            }],
        );
        store.save(&p).unwrap();

        let loaded = store.load_or_create("work-profile").unwrap();
        assert_eq!(
            loaded.site_loading_modes.get("bank.example"),
            Some(&LoadingMode::Full)
        );
        assert_eq!(loaded.cookies.get("bank.example").unwrap().len(), 1);
    }

    #[test]
    fn rejects_uppercase_reserved_names_and_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ProfileStore::new(tmp.path());

        assert!(matches!(
            ProfileStore::validate_name("Work"),
            Err(ProfileError::InvalidName(_))
        ));
        for bad in ["con", "prn", "aux", "nul", "com1", "lpt9"] {
            assert!(
                matches!(
                    ProfileStore::validate_name(bad),
                    Err(ProfileError::InvalidName(_))
                ),
                "expected reserved name `{bad}` to be rejected"
            );
        }

        #[cfg(unix)]
        {
            let profiles_dir = tmp.path().join("profiles");
            std::fs::create_dir_all(&profiles_dir).unwrap();
            let outside = tmp.path().join("outside.json");
            std::fs::write(&outside, "{}").unwrap();
            std::os::unix::fs::symlink(&outside, profiles_dir.join("sym.json")).unwrap();
            assert!(matches!(
                store.load_or_create("sym"),
                Err(ProfileError::Io(_))
            ));
            let p = ProfileData {
                name: "sym".into(),
                ..Default::default()
            };
            assert!(matches!(store.save(&p), Err(ProfileError::Io(_))));
        }
    }
}
