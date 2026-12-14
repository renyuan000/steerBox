use super::RuntimeConfig;
use crate::audit_store::AuditParent;
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

fn read(parent: &AuditParent) -> io::Result<String> {
    let mut contents = String::new();
    parent
        .open_read()?
        .ok_or(io::ErrorKind::NotFound)?
        .read_to_string(&mut contents)?;
    Ok(contents)
}

fn existing(path: &Path) -> io::Result<AuditParent> {
    AuditParent::open(path, false)?.ok_or_else(|| io::ErrorKind::NotFound.into())
}

impl RuntimeConfig {
    /// Add one validated profile to an initialized project. Cooperating importers
    /// share a sibling lock across the read, merge and atomic publication.
    pub fn import_profile(path: &Path, template: &Path, id: &str) -> Result<bool, &'static str> {
        let source = existing(template)
            .and_then(|p| read(&p))
            .map_err(|_| "cannot read profile template")?;
        let template = Self::from_json_str(&source).map_err(|_| "invalid profile template")?;
        let profile = template
            .model_profiles
            .into_iter()
            .find(|p| p.model_id == id)
            .ok_or("model not found in template")?;
        let parent = existing(path).map_err(|_| "cannot open configuration")?;
        let load = |text: &str| {
            let config = Self::from_json_str(text).map_err(|_| "invalid project configuration")?;
            if config.config_path() != path {
                return Err("expected the initialized project config.json");
            }
            Ok(config)
        };
        let original = read(&parent).map_err(|_| "cannot read configuration")?;
        load(&original)?;
        let lock = parent
            .sibling("config.json.lock".as_ref())
            .and_then(|p| p.open_lock())
            .map_err(|_| "configuration lock unavailable")?;
        lock.try_lock().map_err(|_| "configuration busy")?;
        let current = read(&parent).map_err(|_| "cannot read configuration")?;
        let mut config = load(&current)?;
        if let Some(existing) = config.model_profiles.iter().find(|p| p.model_id == id) {
            return if existing == &profile {
                Ok(false)
            } else {
                Err("model profile conflict")
            };
        }
        config.model_profiles.push(profile);
        config
            .validate()
            .map_err(|_| "invalid merged configuration")?;
        let bytes =
            serde_json::to_vec_pretty(&config).map_err(|_| "cannot encode configuration")?;
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let name = format!(
            ".profile-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        );
        let staged = parent
            .sibling(name.as_ref())
            .map_err(|_| "cannot stage configuration")?;
        let mut file = staged
            .open_create_new()
            .map_err(|_| "cannot stage configuration")?;
        let mut publish = || -> io::Result<()> {
            file.write_all(&bytes)?;
            file.sync_all()?;
            if read(&parent)? != current {
                return Err(io::ErrorKind::InvalidData.into());
            }
            parent.rename_from(name.as_ref())
        };
        if publish().is_err() {
            let _ = staged.remove_file();
            return Err("configuration changed or publication failed");
        }
        parent
            .sync_directory()
            .map_err(|_| "configuration published but directory sync failed")?;
        Ok(true)
    }
}
